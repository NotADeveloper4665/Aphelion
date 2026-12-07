//! Moonlight H.264 video datagram layout with bounded Reed-Solomon FEC blocks.
//!
//! The packet fields mirror the packed RTP + NV_VIDEO_PACKET layout used by the
//! Syzygy/Moonlight compatibility path. Frames larger than one 255-data-shard FEC block
//! are split across the protocol's four-block limit. Parity is generated over complete
//! plaintext data shards, then each shard receives final sequence/FEC metadata and is
//! optionally encrypted. Differential vectors and a real-client pass are still required
//! before claiming Moonlight interoperability.

use std::{io, net::{IpAddr, SocketAddr, UdpSocket}, thread, time::{Duration, Instant}};

use crate::crypto::{CryptoError, MoonlightVideoCipher, MOONLIGHT_VIDEO_PREFIX_BYTES};
use crate::fec::{FecBlock, FecError};
use crate::moonlight_sdp::{MoonlightStreamProfile, VideoCodec};
use crate::moonlight_session::MediaPortPair;

const RTP_HEADER_BYTES: usize = 12;
const MAX_RTP_HEADER_BYTES: usize = RTP_HEADER_BYTES + 4;
const MOONLIGHT_PACKET_HEADER_BYTES: usize = 32;
const FRAME_HEADER_BYTES: usize = 8;
const MAX_DATA_SHARDS_PER_BLOCK: usize = 255;
const MAX_FEC_BLOCKS: usize = 4;
const MAX_DATAGRAM_BYTES: usize = 65_507;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoonlightPacketError {
    PacketSizeOutOfRange(usize),
    TooManyBlocks(usize),
    MultiBlockUnsupported,
    InvalidFecPercentage(u8),
    FecBlockTooLarge,
    UnsupportedCodec,
    EncryptionRequired,
    EmptyAccessUnit,
    EmptyNalUnit,
    InvalidNalHeader,
    EncryptedDatagramTooLarge,
    Crypto(CryptoError),
}

impl std::fmt::Display for MoonlightPacketError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PacketSizeOutOfRange(value) => write!(f, "Moonlight shard size {value} is outside the supported range"),
            Self::TooManyBlocks(value) => write!(f, "Moonlight frame requires {value} FEC blocks; maximum is {MAX_FEC_BLOCKS}"),
            Self::MultiBlockUnsupported => f.write_str("the negotiated Moonlight client does not support multi-block video frames"),
            Self::InvalidFecPercentage(value) => write!(f, "Moonlight FEC percentage {value} exceeds 100"),
            Self::FecBlockTooLarge => f.write_str("Moonlight FEC parameters cannot fit within the 255-shard block limit"),
            Self::UnsupportedCodec => f.write_str("Moonlight video packetizer currently supports H.264 only"),
            Self::EncryptionRequired => f.write_str("the negotiated Moonlight session requires an established video cipher"),
            Self::EmptyAccessUnit => f.write_str("H.264 access unit contains no NAL units"),
            Self::EmptyNalUnit => f.write_str("H.264 NAL unit is empty"),
            Self::InvalidNalHeader => f.write_str("H.264 NAL unit has an invalid forbidden_zero_bit or type"),
            Self::EncryptedDatagramTooLarge => f.write_str("encrypted Moonlight datagram exceeds the UDP size limit"),
            Self::Crypto(error) => write!(f, "cannot encrypt Moonlight video shard: {error}"),
        }
    }
}

impl std::error::Error for MoonlightPacketError {}

impl From<CryptoError> for MoonlightPacketError {
    fn from(error: CryptoError) -> Self { Self::Crypto(error) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MoonlightVideoConfig {
    /// Size of the plaintext media datagram, including RTP and NV_VIDEO_PACKET headers.
    pub shard_size: usize,
    pub initial_sequence: u16,
    pub ssrc: u32,
    /// Set only when the negotiated client advertises multi-FEC block support.
    pub multi_fec_supported: bool,
    /// Requested parity percentage from the authenticated client profile.
    pub fec_percentage: u8,
    /// Minimum parity shards per block from the client profile.
    pub minimum_fec_packets: u8,
    /// Set from validated session negotiation; plaintext sending is refused when true.
    pub encryption_required: bool,
}

impl Default for MoonlightVideoConfig {
    fn default() -> Self { Self { shard_size: 1200, initial_sequence: 0, ssrc: 0, multi_fec_supported: false, fec_percentage: 0, minimum_fec_packets: 0, encryption_required: false } }
}

impl MoonlightVideoConfig {
    /// Apply the validated RTSP profile after the caller has chosen a packet size and
    /// confirmed multi-FEC support from the negotiated client capabilities.
    pub fn apply_session_profile(mut self, profile: &MoonlightStreamProfile, multi_fec_supported: bool) -> Result<Self, MoonlightPacketError> {
        if profile.codec != VideoCodec::H264 { return Err(MoonlightPacketError::UnsupportedCodec); }
        // SDP packetSize excludes the fixed RTP header and Moonlight extension.
        self.shard_size = profile.packet_size as usize + MAX_RTP_HEADER_BYTES;
        self.minimum_fec_packets = u8::try_from(profile.minimum_fec_packets).map_err(|_| MoonlightPacketError::FecBlockTooLarge)?;
        self.encryption_required = profile.video_encryption_enabled();
        self.multi_fec_supported = multi_fec_supported;
        Ok(self)
    }
}

/// Packetizes one encoded H.264 access unit into Moonlight video datagrams.
///
/// It accepts an optional already-negotiated per-session cipher; passing no cipher emits plaintext.
/// Do not enable the plaintext mode on a real authenticated Moonlight network session.
pub struct MoonlightVideoPacketizer {
    config: MoonlightVideoConfig,
    next_packet_index: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MoonlightSendStats {
    pub packets: usize,
    pub bytes: usize,
}

/// Holds an even RTP port and its consecutive RTCP port so RTSP can advertise ports
/// that are already reserved by the OS.
pub struct ReservedUdpPortPair {
    ports: MediaPortPair,
    rtp: UdpSocket,
    rtcp: UdpSocket,
}

impl ReservedUdpPortPair {
    pub fn bind(local_ip: IpAddr) -> io::Result<Self> {
        let mut last_bind_error = None;
        for _ in 0..128 {
            let rtp = UdpSocket::bind(SocketAddr::new(local_ip, 0))?;
            let rtp_port = rtp.local_addr()?.port();
            let Some(ports) = rtp_port.checked_add(1).and_then(|rtcp| MediaPortPair::new(rtp_port, rtcp)) else { continue; };
            match UdpSocket::bind(SocketAddr::new(local_ip, ports.rtcp())) {
                Ok(rtcp) => return Ok(Self { ports, rtp, rtcp }),
                Err(error) => last_bind_error = Some(error),
            }
        }
        Err(last_bind_error.unwrap_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "could not reserve an even RTP/RTCP port pair")))
    }

    pub fn ports(&self) -> MediaPortPair { self.ports }

    pub(crate) fn rtp_socket(&self) -> &UdpSocket { &self.rtp }

    pub(crate) fn into_sockets(self) -> (MediaPortPair, UdpSocket, UdpSocket) { (self.ports, self.rtp, self.rtcp) }
}

#[derive(Debug)]
pub enum MoonlightSendError {
    Packetize(MoonlightPacketError),
    Io(io::Error),
    PartialDatagram { expected: usize, sent: usize },
}

impl std::fmt::Display for MoonlightSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Packetize(error) => write!(f, "cannot packetize Moonlight video frame: {error}"),
            Self::Io(error) => write!(f, "cannot send Moonlight video datagram: {error}"),
            Self::PartialDatagram { expected, sent } => write!(f, "UDP send accepted {sent} of {expected} datagram bytes"),
        }
    }
}

impl std::error::Error for MoonlightSendError {}

// This smooths a frame's initial burst. It is not a congestion controller
// or an enforced link bit rate: large IDRs keep the same delay budget.
#[derive(Clone, Copy)]
struct VideoPacing {
    bitrate_kbps: u32,
    fps: u32,
    ip_udp_header_bytes: usize,
}

struct FramePacing {
    window_us: u64,
    wire_bytes: usize,
    ip_udp_header_bytes: usize,
}

impl VideoPacing {
    fn frame(self, packets: &[Vec<u8>]) -> FramePacing {
        // Account for all packetized payload, including FEC and any encryption,
        // plus minimum IP/UDP headers. Do not guess link-layer overhead.
        let wire_bytes: usize = packets.iter().map(|packet| packet.len() + self.ip_udp_header_bytes).sum();
        let frame_budget_us = (500_000 / u64::from(self.fps)).min(6_000);
        let wire_time_us = (wire_bytes as u64 * 8_000).div_ceil(u64::from(self.bitrate_kbps));
        let window_us = if packets.len() > 1 { frame_budget_us.min(wire_time_us) } else { 0 };
        FramePacing { window_us, wire_bytes, ip_udp_header_bytes: self.ip_udp_header_bytes }
    }
}

impl FramePacing {
    fn due(&self, sent_wire_bytes: usize) -> Duration {
        const QUANTUM_US: u64 = 250;
        if self.window_us == 0 || self.wire_bytes == 0 { return Duration::ZERO; }
        let ideal_us = self.window_us * sent_wire_bytes as u64 / self.wire_bytes as u64;
        Duration::from_micros(ideal_us / QUANTUM_US * QUANTUM_US)
    }
}

fn wait_for_packet(now: Duration, due: Duration) {
    let delay = due.saturating_sub(now);
    if !delay.is_zero() { thread::sleep(delay); }
}

pub(crate) const TIMING_SAMPLE_LIMIT: usize = 600;

struct SenderTimingTrace {
    base: Instant,
    ready: Option<Instant>,
    rows: Vec<(u32, bool, u64, u64, u64, u64, usize)>,
    handoff: Option<crate::gst_encoded_video::EncodedHandoff>,
    handoffs: Vec<(u32, crate::gst_encoded_video::EncodedHandoff)>,
    first_packet: Vec<(u32, u64, u64, u64)>,
    packet_cpu: Vec<(u32, u64)>,
}
impl SenderTimingTrace {
    fn from_env() -> Option<Self> {
        (std::env::var("APHELION_FRAME_TIMING").as_deref() == Ok("1")).then(|| Self {
            base: Instant::now(), ready: None, rows: Vec::with_capacity(TIMING_SAMPLE_LIMIT),
            handoff: None, handoffs: Vec::new(), first_packet: Vec::new(), packet_cpu: Vec::new(),
        })
    }
    fn us(&self, instant: Instant) -> u64 {
        instant.saturating_duration_since(self.base).as_micros() as u64
    }
}
impl Drop for SenderTimingTrace {
    fn drop(&mut self) {
        if self.rows.is_empty() { return; }
        let mut line = String::new();
        use std::fmt::Write;
        for &(frame, idr, ready, first, last, pack, packets) in &self.rows {
            let _ = writeln!(line, "APHELION_FRAME_TIMING {frame} {} {ready} {first} {last} {pack} {packets}", u8::from(idr));
        }
        for (frame, handoff) in &self.handoffs {
            let dequeue = self.us(handoff.dequeued_at);
            let returned = handoff.returned_at.get().map(|at| self.us(*at) as i64).unwrap_or(-1);
            let _ = writeln!(line, "APHELION_ENCODED_HANDOFF {frame} {dequeue} {returned}");
        }
        for &(frame, pack_start, pack_end, first_call) in &self.first_packet {
            let _ = writeln!(line, "APHELION_FIRST_PACKET {frame} {pack_start} {pack_end} {first_call}");
        }
        for &(frame, cpu_us) in &self.packet_cpu {
            let _ = writeln!(line, "APHELION_PACKET_CPU {frame} {cpu_us}");
        }
        eprint!("{line}");
    }
}

/// CPU time of this sender thread, not elapsed time or whole-process CPU use.
#[cfg(target_os = "linux")]
fn sender_thread_cpu_micros() -> Option<u64> {
    let mut ts = nix::libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime receives a valid writable timespec that lives through the call.
    if unsafe { nix::libc::clock_gettime(nix::libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } != 0 {
        return None;
    }
    u64::try_from(ts.tv_sec).ok()?.checked_mul(1_000_000)?
        .checked_add(u64::try_from(ts.tv_nsec).ok()? / 1_000)
}

#[cfg(not(target_os = "linux"))]
fn sender_thread_cpu_micros() -> Option<u64> { None }

/// UDP delivery for already-negotiated video peer details. RTSP/UDP port negotiation
/// remains the caller's responsibility; no media is sent over control IPC.
pub struct MoonlightUdpSender {
    socket: UdpSocket,
    _rtcp_socket: Option<UdpSocket>,
    destination: SocketAddr,
    packetizer: MoonlightVideoPacketizer,
    cipher: Option<MoonlightVideoCipher>,
    pacing: Option<VideoPacing>,
    timing: Option<SenderTimingTrace>,
}

impl MoonlightUdpSender {
    pub fn bind(
        local: SocketAddr,
        destination: SocketAddr,
        config: MoonlightVideoConfig,
        cipher: Option<MoonlightVideoCipher>,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Self { socket: UdpSocket::bind(local)?, _rtcp_socket: None, destination, packetizer: MoonlightVideoPacketizer::new(config)?, cipher, pacing: None, timing: SenderTimingTrace::from_env() })
    }

    /// Build a sender using the exact reserved RTP port that the RTSP layer can
    /// advertise. The paired RTCP socket remains owned for the sender's lifetime.
    pub fn bind_reserved(
        pair: ReservedUdpPortPair,
        destination: SocketAddr,
        config: MoonlightVideoConfig,
        cipher: Option<MoonlightVideoCipher>,
    ) -> Result<(Self, MediaPortPair), Box<dyn std::error::Error + Send + Sync>> {
        let (ports, socket, rtcp_socket) = pair.into_sockets();
        let sender = Self { socket, _rtcp_socket: Some(rtcp_socket), destination, packetizer: MoonlightVideoPacketizer::new(config)?, cipher, pacing: None, timing: SenderTimingTrace::from_env() };
        Ok((sender, ports))
    }

    /// Bind the reserved host RTP/RTCP pair to a validated Moonlight session profile.
    /// The peer IP comes from the accepted RTSP connection; only the negotiated RTP port
    /// is used, so an SDP-provided address cannot redirect media.
    pub fn bind_for_session(
        pair: ReservedUdpPortPair,
        peer_ip: IpAddr,
        client_ports: MediaPortPair,
        config: MoonlightVideoConfig,
        profile: &MoonlightStreamProfile,
        multi_fec_supported: bool,
        cipher: Option<MoonlightVideoCipher>,
    ) -> Result<(Self, MediaPortPair), Box<dyn std::error::Error + Send + Sync>> {
        let config = config.apply_session_profile(profile, multi_fec_supported)?;
        if config.encryption_required && cipher.is_none() {
            return Err(Box::new(MoonlightPacketError::EncryptionRequired));
        }
        Self::bind_reserved(
            pair,
            SocketAddr::new(peer_ip, client_ports.rtp()),
            config,
            cipher,
        )
    }

    /// Stock Moonlight sends an authenticated ping from the actual UDP port.
    /// It can be odd or ephemeral and is not the placeholder RTSP port pair.
    pub(crate) fn bind_for_observed_peer(
        pair: ReservedUdpPortPair,
        destination: SocketAddr,
        config: MoonlightVideoConfig,
        bitrate_kbps: u32,
        fps: u32,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        if destination.port() == 0 || destination.ip().is_unspecified() || destination.ip().is_multicast() {
            return Err(Box::new(io::Error::new(io::ErrorKind::InvalidInput, "invalid observed video peer")));
        }
        if config.encryption_required {
            return Err(Box::new(MoonlightPacketError::EncryptionRequired));
        }
        if bitrate_kbps == 0 || fps == 0 {
            return Err(Box::new(io::Error::new(io::ErrorKind::InvalidInput, "video pacing requires a validated profile")));
        }
        let (mut sender, _) = Self::bind_reserved(pair, destination, config, None)?;
        sender.pacing = Some(VideoPacing {
            bitrate_kbps, fps, ip_udp_header_bytes: if destination.is_ipv4() { 28 } else { 48 },
        });
        Ok(sender)
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> { self.socket.local_addr() }

    pub(crate) fn note_encoded_handoff(&mut self, handoff: Option<crate::gst_encoded_video::EncodedHandoff>) {
        if let Some(trace) = &mut self.timing {
            if trace.rows.len() < TIMING_SAMPLE_LIMIT { trace.handoff = handoff; }
        }
    }

    pub(crate) fn note_frame_ready(&mut self, received_at: Instant) {
        if let Some(trace) = &mut self.timing { trace.ready = Some(received_at); }
    }

    pub fn send_access_unit(
        &mut self,
        frame_index: u32,
        timestamp_90khz: u32,
        idr: bool,
        processing_latency_tenths_ms: u16,
        nals: &[&[u8]],
    ) -> Result<MoonlightSendStats, MoonlightSendError> {
        let tracing = self.timing.as_ref().is_some_and(|trace| trace.rows.len() < TIMING_SAMPLE_LIMIT);
        let pack_start = tracing.then(Instant::now);
        let cpu_start = if tracing { sender_thread_cpu_micros() } else { None };
        let packets = self.packetizer.packetize(
            frame_index, timestamp_90khz, idr, processing_latency_tenths_ms, nals, self.cipher.as_mut(),
        ).map_err(MoonlightSendError::Packetize)?;
        let cpu_us = cpu_start.and_then(|start| sender_thread_cpu_micros()?.checked_sub(start));
        let pack_end = tracing.then(Instant::now);
        let packetize_us = pack_start.zip(pack_end)
            .map(|(start, end)| end.duration_since(start).as_micros() as u64).unwrap_or(0);
        let mut first_call_at = None;
        let mut first_sent = None;
        let pacing = self.pacing.map(|pacing| pacing.frame(&packets));
        #[cfg(test)]
        let stagger = std::env::var_os("APHELION_TEST_STAGGER_SLICES").is_some() && idr;
        let start = Instant::now();
        let mut stats = MoonlightSendStats::default();
        #[cfg(test)]
        if stagger && packets.len() < 2 {
            panic!("staggered multi-slice fixture needs at least two datagrams");
        }
        for packet in packets {
            #[cfg(test)]
            if stagger && stats.packets == 1 {
                std::thread::sleep(Duration::from_millis(4));
                eprintln!("Fixture withheld remaining data and parity for frame {frame_index} after the first datagram");
            }
            if let Some(pacing) = &pacing {
                // Absolute offsets avoid one oversleep compounding on each
                // packet. Never bank time or queue packets across frames.
                let sent_wire = stats.bytes + stats.packets * pacing.ip_udp_header_bytes;
                wait_for_packet(start.elapsed(), pacing.due(sent_wire));
            }
            if tracing && stats.packets == 0 { first_call_at = Some(Instant::now()); }
            let sent = self.socket.send_to(&packet, self.destination).map_err(MoonlightSendError::Io)?;
            if sent != packet.len() { return Err(MoonlightSendError::PartialDatagram { expected: packet.len(), sent }); }
            if tracing && stats.packets == 0 { first_sent = Some(Instant::now()); }
            stats.packets += 1;
            stats.bytes += sent;
        }
        if let (Some(trace), Some(first)) = (&mut self.timing, first_sent) {
            let ready = trace.ready.take().map(|at| trace.us(at)).unwrap_or(0);
            let first = trace.us(first);
            let last = trace.us(Instant::now());
            trace.rows.push((frame_index, idr, ready, first, last, packetize_us, stats.packets));
            if let (Some(begin), Some(end), Some(call)) = (pack_start, pack_end, first_call_at) {
                let first_packet = (frame_index, trace.us(begin), trace.us(end), trace.us(call));
                trace.first_packet.push(first_packet);
            }
            if let Some(cpu_us) = cpu_us { trace.packet_cpu.push((frame_index, cpu_us)); }
            if let Some(handoff) = trace.handoff.take() { trace.handoffs.push((frame_index, handoff)); }
        }
        Ok(stats)
    }
}

impl MoonlightVideoPacketizer {
    pub fn new(config: MoonlightVideoConfig) -> Result<Self, MoonlightPacketError> {
        if !(MOONLIGHT_PACKET_HEADER_BYTES + FRAME_HEADER_BYTES..=MAX_DATAGRAM_BYTES).contains(&config.shard_size) {
            return Err(MoonlightPacketError::PacketSizeOutOfRange(config.shard_size));
        }
        if config.fec_percentage > 100 { return Err(MoonlightPacketError::InvalidFecPercentage(config.fec_percentage)); }
        Ok(Self { next_packet_index: u32::from(config.initial_sequence), config })
    }

    pub fn packetize(
        &mut self,
        frame_index: u32,
        timestamp_90khz: u32,
        idr: bool,
        processing_latency_tenths_ms: u16,
        nals: &[&[u8]],
        mut cipher: Option<&mut MoonlightVideoCipher>,
    ) -> Result<Vec<Vec<u8>>, MoonlightPacketError> {
        if nals.is_empty() { return Err(MoonlightPacketError::EmptyAccessUnit); }
        if cipher.is_some() && self.config.shard_size + MOONLIGHT_VIDEO_PREFIX_BYTES > MAX_DATAGRAM_BYTES {
            return Err(MoonlightPacketError::EncryptedDatagramTooLarge);
        }
        if self.config.encryption_required && cipher.is_none() { return Err(MoonlightPacketError::EncryptionRequired); }
        let mut frame_data_size = FRAME_HEADER_BYTES;
        for nal in nals {
            if nal.is_empty() { return Err(MoonlightPacketError::EmptyNalUnit); }
            let nal_type = nal[0] & 0x1f;
            if nal[0] & 0x80 != 0 || nal_type == 0 || nal_type >= 24 { return Err(MoonlightPacketError::InvalidNalHeader); }
            frame_data_size = frame_data_size.checked_add(4).and_then(|size| size.checked_add(nal.len()))
                .ok_or(MoonlightPacketError::TooManyBlocks(usize::MAX))?;
        }

        let shard_payload_size = self.config.shard_size - MOONLIGHT_PACKET_HEADER_BYTES;
        let total_data_shards = frame_data_size.div_ceil(shard_payload_size);
        let max_data_shards = max_data_shards_per_block(self.config.fec_percentage, self.config.minimum_fec_packets as usize)
            .ok_or(MoonlightPacketError::FecBlockTooLarge)?;
        let block_count = total_data_shards.div_ceil(max_data_shards);
        if block_count > MAX_FEC_BLOCKS { return Err(MoonlightPacketError::TooManyBlocks(block_count)); }
        if block_count > 1 && !self.config.multi_fec_supported { return Err(MoonlightPacketError::MultiBlockUnsupported); }
        let last_payload_len = frame_data_size % shard_payload_size;
        let last_payload_len = if last_payload_len == 0 { shard_payload_size } else { last_payload_len };

        let mut frame_data = Vec::with_capacity(frame_data_size);
        frame_data.push(0x01); // short frame header type
        frame_data.extend_from_slice(&processing_latency_tenths_ms.to_le_bytes());
        frame_data.push(if idr { 2 } else { 1 });
        frame_data.extend_from_slice(&(last_payload_len as u16).to_le_bytes());
        frame_data.extend_from_slice(&[0, 0]);
        // The protocol-size check above runs before allocating the frame copy.
        for nal in nals {
            frame_data.extend_from_slice(&[0, 0, 0, 1]);
            frame_data.extend_from_slice(nal);
        }

        let last_block_index = if self.config.multi_fec_supported { (block_count - 1) as u8 } else { 0 };
        let mut packets = Vec::with_capacity(total_data_shards + block_count * self.config.minimum_fec_packets as usize + total_data_shards * self.config.fec_percentage as usize / 100 + 1);
        let mut frame_offset = 0;
        let mut low_index = self.next_packet_index;
        for block_index in 0..block_count {
            let blocks_remaining = block_count - block_index;
            let remaining_data_shards = (frame_data.len() - frame_offset).div_ceil(shard_payload_size);
            // Balance the frame payload across blocks on complete shard boundaries.
            let block_shards = remaining_data_shards.div_ceil(blocks_remaining).min(max_data_shards);
            let mut block_payload = Vec::with_capacity(block_shards * self.config.shard_size);
            for shard_index in 0..block_shards {
                let mut plaintext = vec![0; self.config.shard_size];
                // RTP and fecInfo stay zero during parity encoding, as in
                // the reference host. The receiver rebuilds those fields.
                let nv = MAX_RTP_HEADER_BYTES;
                let stream_packet_index = low_index.wrapping_add(shard_index as u32) << 8;
                plaintext[nv..nv + 4].copy_from_slice(&stream_packet_index.to_le_bytes());
                plaintext[nv + 4..nv + 8].copy_from_slice(&frame_index.to_le_bytes());
                let mut flags = 0x01; // FLAG_CONTAINS_PIC_DATA
                if shard_index == 0 { flags |= 0x04; } // FLAG_SOF (per FEC block)
                if shard_index + 1 == block_shards { flags |= 0x02; } // FLAG_EOF (per FEC block)
                plaintext[nv + 8] = flags;
                plaintext[nv + 9] = 0;
                plaintext[nv + 10] = 0x10; // multiFecFlags marker
                plaintext[nv + 11] = ((block_index as u8) << 4) | (last_block_index << 6);
                let length = (frame_data.len() - frame_offset).min(shard_payload_size);
                let payload_start = MOONLIGHT_PACKET_HEADER_BYTES;
                plaintext[payload_start..payload_start + length]
                    .copy_from_slice(&frame_data[frame_offset..frame_offset + length]);
                frame_offset += length;
                block_payload.extend_from_slice(&plaintext);
            }

            let (parity_count, wire_percentage) = fec_plan(
                block_shards, self.config.fec_percentage, self.config.minimum_fec_packets as usize,
            ).ok_or(MoonlightPacketError::FecBlockTooLarge)?;
            let fec = FecBlock::encode_moonlight(&block_payload, self.config.shard_size, parity_count)
                .map_err(map_fec_error)?;
            if fec.data_shards > max_data_shards { return Err(MoonlightPacketError::FecBlockTooLarge); }
            for (shard_index, mut shard) in fec.shards.into_iter().enumerate() {
                let sequence = low_index.wrapping_add(shard_index as u32) as u16;
                shard[0] = 0x90;
                shard[1] = 96;
                shard[2..4].copy_from_slice(&sequence.to_be_bytes());
                shard[4..8].copy_from_slice(&timestamp_90khz.to_be_bytes());
                shard[8..12].copy_from_slice(&self.config.ssrc.to_be_bytes());

                let nv = MAX_RTP_HEADER_BYTES;
                shard[nv + 4..nv + 8].copy_from_slice(&frame_index.to_le_bytes());
                shard[nv + 11] = ((block_index as u8) << 4) | (last_block_index << 6);
                let fec_info = ((shard_index as u32) << 12)
                    | ((fec.data_shards as u32) << 22)
                    | ((wire_percentage as u32) << 4);
                shard[nv + 12..nv + 16].copy_from_slice(&fec_info.to_le_bytes());

                let datagram = if let Some(video_cipher) = cipher.as_deref_mut() {
                    let encrypted = video_cipher.seal_shard(frame_index, &shard)?;
                    if encrypted.len() > MAX_DATAGRAM_BYTES { return Err(MoonlightPacketError::EncryptedDatagramTooLarge); }
                    encrypted
                } else { shard };
                packets.push(datagram);
            }
            low_index = low_index.wrapping_add((fec.data_shards + fec.parity_shards) as u32);
        }
        self.next_packet_index = low_index;
        debug_assert_eq!(frame_offset, frame_data.len());
        Ok(packets)
    }
}

fn max_data_shards_per_block(fec_percentage: u8, minimum_parity_shards: usize) -> Option<usize> {
    (1..=MAX_DATA_SHARDS_PER_BLOCK).rev().find(|data| {
        fec_plan(*data, fec_percentage, minimum_parity_shards).is_some()
    })
}

// Moonlight derives parity from the advertised percentage with ceil(D * F / 100).
// If a minimum raises FEC, choose a representable wire percentage and encode
// exactly what the client will infer, instead of emitting invisible parity.
fn fec_plan(data: usize, percent: u8, minimum: usize) -> Option<(usize, u8)> {
    if data == 0 || data > MAX_DATA_SHARDS_PER_BLOCK || minimum >= MAX_DATA_SHARDS_PER_BLOCK {
        return None;
    }
    let requested_parity = (data * percent as usize).div_ceil(100);
    let wire = if requested_parity >= minimum {
        percent as usize
    } else {
        let floor_percentage = minimum * 100 / data;
        if (data * floor_percentage).div_ceil(100) >= minimum { floor_percentage } else { floor_percentage + 1 }
    };
    let wire = u8::try_from(wire).ok()?;
    let parity = (data * wire as usize).div_ceil(100);
    (data + parity <= MAX_DATA_SHARDS_PER_BLOCK).then_some((parity, wire))
}

fn map_fec_error(_error: FecError) -> MoonlightPacketError { MoonlightPacketError::FecBlockTooLarge }

#[cfg(test)]
mod tests {
    use super::*;

    fn nv_header(packet: &[u8]) -> &[u8] { &packet[RTP_HEADER_BYTES + 4..MOONLIGHT_PACKET_HEADER_BYTES] }

    #[test]
    fn video_pacing_is_wire_byte_weighted_quantized_and_bounded_per_frame() {
        let profile = VideoPacing { bitrate_kbps: 40_000, fps: 60, ip_udp_header_bytes: 28 };
        let tiny = profile.frame(&[vec![0; 100], vec![0; 150]]);
        assert_eq!(tiny.due(128), Duration::ZERO, "do not delay a tiny frame");
        let packets = vec![vec![0; 1172]; 30];
        let frame = profile.frame(&packets);
        assert_eq!(frame.wire_bytes, 36_000);
        assert_eq!(frame.window_us, 6_000);
        let offsets: Vec<_> = (0..packets.len()).map(|i| frame.due(i * 1200)).collect();
        assert_eq!(offsets[0], Duration::ZERO);
        assert_eq!(offsets[15], Duration::from_millis(3));
        assert!(offsets.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(offsets.iter().all(|offset| *offset < Duration::from_millis(6)));
        assert!(offsets.iter().copied().collect::<std::collections::BTreeSet<_>>().len() <= 24);

        let high_fps = VideoPacing { fps: 240, ..profile }.frame(&packets);
        assert_eq!(high_fps.window_us, 2083);
        let higher_bitrate = VideoPacing { bitrate_kbps: 100_000, ..profile }.frame(&packets);
        assert_eq!(higher_bitrate.window_us, 2880);
        assert_eq!(profile.frame(&packets).due(0), Duration::ZERO, "no pacing debt passes between frames");

        let mixed = profile.frame(&[vec![0; 1000], vec![0; 4000], vec![0; 15_000]]);
        assert_eq!(mixed.due(1028), Duration::ZERO);
        assert!(mixed.due(5056) > mixed.due(1028));
    }

    #[test]
    fn paced_stock_sender_delivers_unchanged_datagrams_from_the_reserved_port() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let pair = ReservedUdpPortPair::bind("127.0.0.1".parse().unwrap()).unwrap();
        let port = pair.ports().rtp();
        let config = MoonlightVideoConfig {
            multi_fec_supported: true, fec_percentage: 20, initial_sequence: 65530,
            ..MoonlightVideoConfig::default()
        };
        let mut sender = MoonlightUdpSender::bind_for_observed_peer(
            pair, receiver.local_addr().unwrap(), config, 35_000, 60,
        ).unwrap();
        let mut idr = vec![0x5a; 48_000];
        idr[0] = 0x65;
        let mut reference = MoonlightVideoPacketizer::new(config).unwrap();
        let expected = reference.packetize(1, 900, true, 3, &[&idr], None).unwrap();
        assert!(expected.len() > 40);
        assert!(sender.pacing.unwrap().frame(&expected).due(expected[0].len() * 10) > Duration::ZERO);
        let stats = sender.send_access_unit(1, 900, true, 3, &[&idr]).unwrap();
        assert_eq!(stats.packets, expected.len());
        assert_eq!(stats.bytes, expected.iter().map(Vec::len).sum::<usize>());
        let mut buf = [0u8; 2048];
        for packet in expected {
            let (received, source) = receiver.recv_from(&mut buf).unwrap();
            assert_eq!(source.port(), port);
            assert_eq!(&buf[..received], packet.as_slice());
        }
    }

    #[test]
    fn emits_moonlight_rtp_extension_frame_metadata_and_short_header() {
        let mut packetizer = MoonlightVideoPacketizer::new(MoonlightVideoConfig { shard_size: 64, initial_sequence: 9, ssrc: 0x11223344, multi_fec_supported: false, fec_percentage: 0, minimum_fec_packets: 0, encryption_required: false }).unwrap();
        let packets = packetizer.packetize(7, 0x01020304, true, 42, &[&[0x65, 0xaa, 0xbb]], None).unwrap();
        assert_eq!(packets.len(), 1);
        let packet = &packets[0];
        assert_eq!(&packet[..2], &[0x90, 96]);
        assert_eq!(&packet[2..4], &9_u16.to_be_bytes());
        assert_eq!(&packet[4..8], &0x01020304_u32.to_be_bytes());
        assert_eq!(&packet[8..12], &0x11223344_u32.to_be_bytes());
        assert_eq!(&nv_header(packet)[..8], &[0, 9, 0, 0, 7, 0, 0, 0]); // stream index and frame index, LE.
        assert_eq!(nv_header(packet)[8], 0x07); // picture data, SOF, EOF.
        assert_eq!(&nv_header(packet)[12..16], &(1_u32 << 22).to_le_bytes()); // one data shard, no FEC.
        assert_eq!(&packet[MOONLIGHT_PACKET_HEADER_BYTES..MOONLIGHT_PACKET_HEADER_BYTES + 8], &[1, 42, 0, 2, 15, 0, 0, 0]);
        let encoded_payload = &packet[MOONLIGHT_PACKET_HEADER_BYTES + 8..];
        assert_eq!(&encoded_payload[..7], &[0, 0, 0, 1, 0x65, 0xaa, 0xbb]);
        assert!(encoded_payload[7..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn splits_large_frames_into_bounded_multi_fec_blocks() {
        let mut packetizer = MoonlightVideoPacketizer::new(MoonlightVideoConfig { shard_size: 64, initial_sequence: u16::MAX - 1, ssrc: 0, multi_fec_supported: true, fec_percentage: 0, minimum_fec_packets: 0, encryption_required: false }).unwrap();
        let nal = vec![0x41; 32 * 260];
        let packets = packetizer.packetize(4, 0, false, 0, &[&nal], None).unwrap();
        assert!(packets.len() > MAX_DATA_SHARDS_PER_BLOCK);
        let first = nv_header(&packets[0]);
        let second_block = nv_header(packets.iter().find(|packet| (nv_header(packet)[11] >> 4 & 0x3) == 1).unwrap());
        assert_eq!(first[11] >> 4 & 0x3, 0);
        assert_eq!(second_block[11] >> 4 & 0x3, 1);
        assert_eq!(second_block[11] >> 6 & 0x3, 1);
        assert_eq!(&packets[1][2..4], &u16::MAX.to_be_bytes());
    }

    #[test]
    fn bounds_data_and_parity_shards_across_negotiated_multi_fec_blocks() {
        let config = MoonlightVideoConfig { shard_size: 64, fec_percentage: 20, multi_fec_supported: true, ..MoonlightVideoConfig::default() };
        let mut packetizer = MoonlightVideoPacketizer::new(config).unwrap();
        let nal = vec![0x41; 32 * 260];
        let packets = packetizer.packetize(5, 1800, false, 0, &[&nal], None).unwrap();
        let mut blocks: Vec<Vec<(usize, usize)>> = vec![Vec::new(); MAX_FEC_BLOCKS];
        for packet in &packets {
            let header = nv_header(packet);
            let block = ((header[11] >> 4) & 0x3) as usize;
            let info = u32::from_le_bytes(header[12..16].try_into().unwrap());
            let shard_index = ((info >> 12) & 0x3ff) as usize;
            let data_shards = ((info >> 22) & 0x3ff) as usize;
            assert_eq!((info >> 4) & 0xff, 20);
            assert!(shard_index < 255);
            blocks[block].push((shard_index, data_shards));
        }
        let used_blocks: Vec<_> = blocks.into_iter().filter(|block| !block.is_empty()).collect();
        assert_eq!(used_blocks.len(), 2);
        for block in used_blocks {
            let data_shards = block[0].1;
            assert!(data_shards + (data_shards * 20).div_ceil(100) <= MAX_DATA_SHARDS_PER_BLOCK);
            assert!(block.iter().all(|(_, count)| *count == data_shards));
            assert_eq!(block.len(), data_shards + (data_shards * 20).div_ceil(100));
            assert!(block.iter().enumerate().all(|(expected, (actual, _))| expected == *actual));
        }
    }

    #[test]
    fn applies_the_moonlight_video_cipher_after_framing() {
        let mut packetizer = MoonlightVideoPacketizer::new(MoonlightVideoConfig { shard_size: 64, fec_percentage: 50, ..MoonlightVideoConfig::default() }).unwrap();
        let mut cipher = MoonlightVideoCipher::new(&[1; 16], 2).unwrap();
        let packets = packetizer.packetize(3, 0, true, 0, &[&[0x65, 1]], Some(&mut cipher)).unwrap();
        assert_eq!(packets.len(), 2);
        assert!(packets.iter().all(|packet| packet.len() == MOONLIGHT_VIDEO_PREFIX_BYTES + 64));
        assert!(packets.iter().all(|packet| &packet[12..16] == &3_u32.to_le_bytes()));
    }

    #[test]
    fn adds_parity_shards_and_updates_wire_metadata_before_encryption() {
        let config = MoonlightVideoConfig { shard_size: 64, fec_percentage: 25, ..MoonlightVideoConfig::default() };
        let mut packetizer = MoonlightVideoPacketizer::new(config).unwrap();
        let nal = vec![0x41; 64];
        let packets = packetizer.packetize(9, 900, false, 4, &[&nal], None).unwrap();
        assert_eq!(packets.len(), 4); // three data shards plus one parity shard
        assert!(packets.iter().all(|packet| packet[0] == 0x90 && packet[1] == 96));
        for (index, packet) in packets.iter().enumerate() {
            assert_eq!(u16::from_be_bytes([packet[2], packet[3]]), index as u16);
            let info = u32::from_le_bytes(nv_header(packet)[12..16].try_into().unwrap());
            assert_eq!((info >> 22) & 0x3ff, 3);
            assert_eq!((info >> 4) & 0xff, 25);
            assert_eq!((info >> 12) & 0x3ff, index as u32);
        }
    }

    #[test]
    fn minimum_parity_and_percentage_both_fit_the_protocol_block_limit() {
        // Nonzero wire FEC for 252 data shards means at least three parity shards.
        assert_eq!(fec_plan(252, 0, 1), Some((3, 1)));
        assert_eq!(fec_plan(253, 0, 1), None);
        assert_eq!(max_data_shards_per_block(0, 1), Some(252));
        assert_eq!(max_data_shards_per_block(20, 1), Some(212));
        assert_eq!(max_data_shards_per_block(100, 255), None);
        assert!(matches!(MoonlightVideoPacketizer::new(MoonlightVideoConfig { fec_percentage: 101, ..MoonlightVideoConfig::default() }), Err(MoonlightPacketError::InvalidFecPercentage(101))));
    }

    #[test]
    fn emits_negotiated_minimum_parity_when_percentage_is_zero() {
        let config = MoonlightVideoConfig { shard_size: 64, minimum_fec_packets: 1, ..MoonlightVideoConfig::default() };
        let mut packetizer = MoonlightVideoPacketizer::new(config).unwrap();
        let packets = packetizer.packetize(2, 90, false, 0, &[&[0x41, 1]], None).unwrap();
        assert_eq!(packets.len(), 2);
        let data_info = u32::from_le_bytes(nv_header(&packets[0])[12..16].try_into().unwrap());
        let parity_info = u32::from_le_bytes(nv_header(&packets[1])[12..16].try_into().unwrap());
        assert_eq!((data_info >> 22) & 0x3ff, 1);
        assert_eq!((parity_info >> 22) & 0x3ff, 1);
        assert_eq!((parity_info >> 12) & 0x3ff, 1);
        assert_eq!((data_info >> 4) & 0xff, 100);
        assert_eq!((parity_info >> 4) & 0xff, 100);
    }

    #[test]
    fn session_sender_uses_reserved_ports_and_authenticated_peer_ip() {
        use std::net::{IpAddr, Ipv4Addr};
        let receiver = loop {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            let port = socket.local_addr().unwrap().port();
            if port % 2 == 0 && port < u16::MAX { break (socket, port); }
        };
        receiver.0.set_read_timeout(Some(std::time::Duration::from_secs(1))).unwrap();
        let remote_ports = MediaPortPair::new(receiver.1, receiver.1 + 1).unwrap();
        let profile = MoonlightStreamProfile {
            width: 1280, height: 720, frames_per_second: 60, bitrate_kbps: 10_000,
            packet_size: 1200, codec: VideoCodec::H264, minimum_fec_packets: 0,
            moonlight_feature_flags: 0, nvidia_feature_flags: 0,
            encryption_flags: crate::moonlight_sdp::SS_ENC_CONTROL_V2,
        };
        let reserved = ReservedUdpPortPair::bind(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        let expected_server_ports = reserved.ports();
        let (mut sender, advertised) = MoonlightUdpSender::bind_for_session(
            reserved, IpAddr::V4(Ipv4Addr::LOCALHOST), remote_ports,
            MoonlightVideoConfig::default(), &profile, false, None,
        ).unwrap();
        assert_eq!(advertised, expected_server_ports);
        assert_eq!(sender.local_addr().unwrap().port(), advertised.rtp());
        sender.send_access_unit(0, 9000, true, 0, &[&[0x65, 1, 2]]).unwrap();
        let mut packet = [0_u8; 2048];
        let (length, source) = receiver.0.recv_from(&mut packet).unwrap();
        assert_eq!(source.port(), advertised.rtp());
        assert_eq!(length, 1216);
    }

    #[test]
    fn session_sender_rejects_video_encryption_without_a_session_cipher() {
        use std::net::{IpAddr, Ipv4Addr};
        let reserved = ReservedUdpPortPair::bind(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        let profile = MoonlightStreamProfile {
            width: 1280, height: 720, frames_per_second: 60, bitrate_kbps: 10_000,
            packet_size: 1200, codec: VideoCodec::H264, minimum_fec_packets: 0,
            moonlight_feature_flags: 0, nvidia_feature_flags: 0,
            encryption_flags: crate::moonlight_sdp::SS_ENC_VIDEO,
        };
        let result = MoonlightUdpSender::bind_for_session(
            reserved, IpAddr::V4(Ipv4Addr::LOCALHOST), MediaPortPair::new(6000, 6001).unwrap(),
            MoonlightVideoConfig::default(), &profile, false, None,
        );
        assert!(result.is_err());
    }

    #[test]
    fn applies_negotiated_encryption_and_fec_requirements_to_the_sender() {
        let profile = MoonlightStreamProfile {
            width: 1920, height: 1080, frames_per_second: 60, bitrate_kbps: 30_000,
            packet_size: 1200, codec: VideoCodec::H264, minimum_fec_packets: 1,
            moonlight_feature_flags: 0, nvidia_feature_flags: 135, encryption_flags: crate::moonlight_sdp::SS_ENC_VIDEO,
        };
        let config = MoonlightVideoConfig { shard_size: 64, ..MoonlightVideoConfig::default() }
            .apply_session_profile(&profile, false).unwrap();
        assert!(config.encryption_required);
        assert_eq!(config.minimum_fec_packets, 1);

        let control_only = MoonlightStreamProfile {
            encryption_flags: crate::moonlight_sdp::SS_ENC_CONTROL_V2 | crate::moonlight_sdp::SS_ENC_AUDIO,
            ..profile.clone()
        };
        let control_config = MoonlightVideoConfig::default().apply_session_profile(&control_only, false).unwrap();
        assert!(!control_config.encryption_required, "control/audio encryption bits do not select video encryption");

        let mut packetizer = MoonlightVideoPacketizer::new(config).unwrap();
        assert_eq!(packetizer.packetize(1, 0, false, 0, &[&[0x41, 1]], None).unwrap_err(), MoonlightPacketError::EncryptionRequired);
        let mut cipher = MoonlightVideoCipher::new(&[5; 16], 1).unwrap();
        let packets = packetizer.packetize(1, 0, false, 0, &[&[0x41, 1]], Some(&mut cipher)).unwrap();
        assert_eq!(packets.len(), 2);
        assert!(packets.iter().all(|packet| packet.len() == MOONLIGHT_VIDEO_PREFIX_BYTES + 1216));
    }

    #[test]
    fn rejects_invalid_packet_size_and_frame_limits() {
        assert!(MoonlightVideoPacketizer::new(MoonlightVideoConfig { shard_size: 32, ..MoonlightVideoConfig::default() }).is_err());
        let mut packetizer = MoonlightVideoPacketizer::new(MoonlightVideoConfig { shard_size: 40, ..MoonlightVideoConfig::default() }).unwrap();
        let too_large = vec![0x41; 33 * 255 * 4];
        assert!(matches!(packetizer.packetize(0, 0, false, 0, &[&too_large], None), Err(MoonlightPacketError::TooManyBlocks(_))));
    }

    #[test]
    fn refuses_multiblock_frames_when_client_capability_is_unknown_or_absent() {
        let mut packetizer = MoonlightVideoPacketizer::new(MoonlightVideoConfig { shard_size: 64, ..MoonlightVideoConfig::default() }).unwrap();
        let nal = vec![0x41; 32 * 260];
        assert_eq!(packetizer.packetize(0, 0, false, 0, &[&nal], None).unwrap_err(), MoonlightPacketError::MultiBlockUnsupported);
    }

    #[test]
    fn sends_framed_video_datagrams_to_negotiated_udp_peer() {
        let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_read_timeout(Some(std::time::Duration::from_secs(1))).unwrap();
        let mut sender = MoonlightUdpSender::bind(
            "127.0.0.1:0".parse().unwrap(), receiver.local_addr().unwrap(),
            MoonlightVideoConfig { shard_size: 64, ..MoonlightVideoConfig::default() }, None,
        ).unwrap();
        let stats = sender.send_access_unit(1, 900, true, 0, &[&[0x65, 1, 2]]).unwrap();
        assert_eq!(stats.packets, 1);
        let mut packet = [0; 128];
        let (bytes, _) = receiver.recv_from(&mut packet).unwrap();
        assert_eq!(bytes, 64);
        assert_eq!(&packet[..2], &[0x90, 96]);
        assert_eq!(&packet[20..24], &[1, 0, 0, 0]);
    }

    #[test]
    fn reserves_and_uses_the_exact_even_rtp_and_consecutive_rtcp_ports() {
        let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_read_timeout(Some(std::time::Duration::from_secs(1))).unwrap();
        let pair = ReservedUdpPortPair::bind(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)).unwrap();
        let expected_ports = pair.ports();
        assert_eq!(expected_ports.rtp() % 2, 0);
        assert_eq!(expected_ports.rtcp(), expected_ports.rtp() + 1);
        let (mut sender, advertised_ports) = MoonlightUdpSender::bind_reserved(
            pair, receiver.local_addr().unwrap(), MoonlightVideoConfig::default(), None,
        ).unwrap();
        assert_eq!(advertised_ports, expected_ports);
        assert_eq!(sender.local_addr().unwrap().port(), advertised_ports.rtp());
        assert!(UdpSocket::bind(SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), advertised_ports.rtcp())).is_err());
        sender.send_access_unit(3, 90, true, 0, &[&[0x65, 1]]).unwrap();
        let mut packet = [0; 1400];
        assert_eq!(receiver.recv_from(&mut packet).unwrap().0, 1200);
    }
}
