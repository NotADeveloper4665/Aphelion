//! Stock Moonlight stereo audio: libopus CBR at 48 kHz, GameStream RTP
//! timestamps, and the fixed Nvidia/OpenFEC 4+2 audio parity matrix.

use std::{io, net::{SocketAddr, UdpSocket}};
#[cfg(target_os = "linux")]
use std::{io::Read, process::{Child, ChildStdout, Command, Stdio}, time::{Duration, Instant}};

use opus::{Application, Bitrate, Channels, Encoder};
use reed_solomon_erasure::galois_8::mul_slice_xor;
use crate::moonlight_video::ReservedUdpPortPair;

const SAMPLE_RATE: usize = 48_000;
const BITRATE: i32 = 96_000;
const DATA_PT: u8 = 97;
const FEC_PT: u8 = 127;
// Wire coefficients published by Moonlight common C RtpAudioQueue.c. Video
// NanoRS uses a different matrix; substituting the video matrix breaks audio.
const AUDIO_MATRIX: [[u8; 4]; 2] = [[0x77, 0x40, 0x38, 0x0e], [0xc7, 0xa7, 0x0d, 0x6c]];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StereoProfile { duration_ms: u8 }

impl StereoProfile {
    /// Moonlight's SDP duration is milliseconds, while the PCM rate is 48 kHz.
    /// Missing legacy attributes use the protocol's default stereo/5 ms.
    pub(crate) fn parse(sdp: &[u8]) -> Result<Self, &'static str> {
        let sdp = std::str::from_utf8(sdp).map_err(|_| "audio profile SDP is not UTF-8")?;
        let mut duration = None;
        let mut channels = None;
        let mut mask = None;
        let mut surround = None;
        for line in sdp.lines() {
            let Some((name, value)) = line.trim().strip_prefix("a=").and_then(|line| line.split_once(':')) else { continue; };
            let field = match name {
                "x-nv-aqos.packetDuration" => &mut duration,
                "x-nv-audio.surround.numChannels" => &mut channels,
                "x-nv-audio.surround.channelMask" => &mut mask,
                "x-nv-audio.surround.enable" => &mut surround,
                _ => continue,
            };
            if field.is_some() { return Err("duplicate stock audio SDP field"); }
            *field = Some(value.trim().parse::<u16>().map_err(|_| "invalid stock audio SDP value")?);
        }
        if channels.unwrap_or(2) != 2 || mask.unwrap_or(3) != 3 || surround.unwrap_or(0) != 0 {
            return Err("only stock two-channel stereo is supported");
        }
        let duration = duration.unwrap_or(5);
        if !matches!(duration, 5 | 10 | 20) { return Err("unsupported Opus packet duration"); }
        Ok(Self { duration_ms: duration as u8 })
    }

    pub(crate) fn samples(self) -> usize { SAMPLE_RATE * usize::from(self.duration_ms) * 2 / 1000 }

    pub(crate) fn duration_ms(self) -> u64 { u64::from(self.duration_ms) }

    fn payload_bytes(self) -> usize { BITRATE as usize * usize::from(self.duration_ms) / 8000 }
}

pub(crate) struct StockAudioEncoder {
    opus: Encoder,
    profile: StereoProfile,
    sequence: u16,
    timestamp_ms: u32,
    parity: [Vec<u8>; 2],
}

impl StockAudioEncoder {
    pub(crate) fn new(profile: StereoProfile) -> Result<Self, opus::Error> {
        let mut opus = Encoder::new(SAMPLE_RATE as u32, Channels::Stereo, Application::LowDelay)?;
        opus.set_bitrate(Bitrate::Bits(BITRATE))?;
        opus.set_vbr(false)?;
        opus.set_dtx(false)?;
        Ok(Self {
            opus, profile, sequence: 0, timestamp_ms: 0,
            parity: std::array::from_fn(|_| vec![0; profile.payload_bytes()]),
        })
    }

    pub(crate) fn encode(&mut self, interleaved_pcm: &[i16]) -> io::Result<Vec<Vec<u8>>> {
        if interleaved_pcm.len() != self.profile.samples() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "incorrect stereo PCM frame length"));
        }
        let mut payload = vec![0; self.profile.payload_bytes()];
        let count = self.opus.encode(interleaved_pcm, &mut payload).map_err(io::Error::other)?;
        if count != payload.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "Opus did not produce the negotiated CBR shard size"));
        }
        let col = usize::from(self.sequence % 4);
        for (row, shard) in self.parity.iter_mut().enumerate() {
            if col == 0 { shard.fill(0); }
            mul_slice_xor(AUDIO_MATRIX[row][col], &payload, shard);
        }

        let mut packet = rtp(DATA_PT, self.sequence, self.timestamp_ms);
        packet.extend_from_slice(&payload);
        let mut datagrams = vec![packet];
        if col == 3 {
            let base_seq = self.sequence.wrapping_sub(3);
            let base_time = self.timestamp_ms.wrapping_sub(u32::from(self.profile.duration_ms) * 3);
            for (row, shard) in self.parity.iter().enumerate() {
                let mut fec = rtp(FEC_PT, self.sequence.wrapping_add(row as u16 + 1), 0);
                fec.extend_from_slice(&[row as u8, DATA_PT]);
                fec.extend_from_slice(&base_seq.to_be_bytes());
                fec.extend_from_slice(&base_time.to_be_bytes());
                fec.extend_from_slice(&0_u32.to_be_bytes()); // data SSRC
                fec.extend_from_slice(shard);
                datagrams.push(fec);
            }
        }
        self.sequence = self.sequence.wrapping_add(1);
        self.timestamp_ms = self.timestamp_ms.wrapping_add(u32::from(self.profile.duration_ms));
        Ok(datagrams)
    }
}

fn rtp(payload_type: u8, sequence: u16, timestamp: u32) -> Vec<u8> {
    let mut bytes = vec![0x80, payload_type];
    bytes.extend_from_slice(&sequence.to_be_bytes());
    bytes.extend_from_slice(&timestamp.to_be_bytes());
    bytes.extend_from_slice(&0_u32.to_be_bytes());
    bytes
}

/// Created from the already advertised audio RTP socket and validated UDP
/// source observed by the stock launch broker. Never binds a replacement port.
pub(crate) struct StockAudioSender {
    encoder: StockAudioEncoder,
    rtp: UdpSocket,
    _rtcp: UdpSocket,
    destination: SocketAddr,
}

impl StockAudioSender {
    pub(crate) fn from_reserved(
        encoder: StockAudioEncoder, reserved: ReservedUdpPortPair, endpoint: SocketAddr,
    ) -> io::Result<Self> {
        if endpoint.port() == 0 || endpoint.ip().is_unspecified() || endpoint.ip().is_multicast() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid verified audio endpoint"));
        }
        let (_, rtp, rtcp) = reserved.into_sockets();
        Ok(Self { encoder, rtp, _rtcp: rtcp, destination: endpoint })
    }

    pub(crate) fn send_pcm(&mut self, pcm: &[i16]) -> io::Result<usize> {
        let packets = self.encoder.encode(pcm)?;
        for packet in &packets {
            if self.rtp.send_to(packet, self.destination)? != packet.len() {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "partial Moonlight audio datagram"));
            }
        }
        Ok(packets.len())
    }
}

/// Capture an explicitly named PipeWire/Pulse source. Do not pick a default or
/// infer an audio grant from the user's separate desktop video selection.
#[cfg(target_os = "linux")]
pub(crate) struct PulsePcm {
    child: Child,
    stdout: ChildStdout,
    frame_bytes: Vec<u8>,
}

#[cfg(target_os = "linux")]
impl PulsePcm {
    pub(crate) fn open(source: &str, profile: StereoProfile) -> io::Result<Self> {
        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-nostdin",
                   "-f", "pulse", "-i", source, "-vn", "-ac", "2", "-ar", "48000",
                   "-c:a", "pcm_s16le", "-f", "s16le", "pipe:1"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("FFmpeg did not expose its stereo PCM pipe"));
        };
        Ok(Self { child, stdout, frame_bytes: vec![0; profile.samples() * 2] })
    }

    pub(crate) fn next_pcm(&mut self) -> io::Result<Vec<i16>> {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut pos = 0;
        while pos < self.frame_bytes.len() {
            crate::capture::wait_for_capture_pipe(&self.stdout, deadline)?;
            match self.stdout.read(&mut self.frame_bytes[pos..]) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "named audio source closed")),
                Ok(n) => pos += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(self.frame_bytes.chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]])).collect())
    }
}

#[cfg(target_os = "linux")]
impl Drop for PulsePcm {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() { let _ = self.child.kill(); }
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_audio_has_stock_timestamps_parity_and_real_decodable_stereo_opus() {
        let profile = StereoProfile::parse(b"a=x-nv-aqos.packetDuration:5\r\na=x-nv-audio.surround.numChannels:2\r\n").unwrap();
        assert!(StereoProfile::parse(b"a=x-nv-audio.surround.numChannels:6").is_err());
        let receive = UdpSocket::bind("127.0.0.1:0").unwrap();
        receive.set_read_timeout(Some(std::time::Duration::from_secs(2))).unwrap();
        let reserve = ReservedUdpPortPair::bind("127.0.0.1".parse().unwrap()).unwrap();
        let expected_source = reserve.ports().rtp();
        let mut sender = StockAudioSender::from_reserved(StockAudioEncoder::new(profile).unwrap(), reserve, receive.local_addr().unwrap()).unwrap();
        let mut packets = Vec::new();
        for frame in 0..4 {
            let pcm: Vec<i16> = (0..profile.samples())
                .map(|i| (((i + frame * 97) as f32 * 0.027).sin() * 4000.0) as i16).collect();
            for _ in 0..sender.send_pcm(&pcm).unwrap() {
                let mut packet = [0; 512];
                let (len, from) = receive.recv_from(&mut packet).unwrap();
                assert_eq!(from.port(), expected_source);
                packets.push(packet[..len].to_vec());
            }
        }
        assert_eq!(packets.len(), 6);
        let mut decoder = opus::Decoder::new(48_000, Channels::Stereo).unwrap();
        let mut heard_signal = false;
        for (seq, packet) in packets[..4].iter().enumerate() {
            assert_eq!(&packet[..2], &[0x80, 97]);
            assert_eq!(&packet[2..4], &(seq as u16).to_be_bytes());
            assert_eq!(&packet[4..8], &(seq as u32 * 5).to_be_bytes());
            let mut pcm = [0; 480];
            assert_eq!(decoder.decode(&packet[12..], &mut pcm, false).unwrap(), 240);
            heard_signal |= pcm.iter().any(|x| *x != 0);
        }
        assert!(heard_signal);
        for (row, packet) in packets[4..].iter().enumerate() {
            assert_eq!(&packet[..2], &[0x80, 127]);
            assert_eq!(&packet[2..4], &(4 + row as u16).to_be_bytes());
            assert_eq!(&packet[12..16], &[row as u8, 97, 0, 0]);
            assert_eq!(&packet[16..24], &[0; 8]);
            // Reference coefficients and bitwise field arithmetic, independent
            // from the library's optimized mul_slice_xor production path.
            let coefficients = [[119, 64, 56, 14], [199, 167, 13, 108]];
            for i in 0..60 {
                let expected = (0..4).fold(0, |sum, col| sum ^ gf_reference(coefficients[row][col], packets[col][12+i]));
                assert_eq!(packet[24+i], expected);
            }
        }
    }

    fn gf_reference(mut left: u8, mut right: u8) -> u8 {
        let mut result = 0;
        while right != 0 {
            if right & 1 != 0 { result ^= left; }
            let carry = left & 0x80 != 0;
            left <<= 1;
            if carry { left ^= 0x1d; }
            right >>= 1;
        }
        result
    }
}
