//! Joins a capture source, H.264 encoder, Moonlight video packetizer, and UDP
//! sender. The caller must complete client authentication/session negotiation first and
//! supply the negotiated peer, cipher, and client capabilities.

use std::{net::{IpAddr, SocketAddr}, time::{Duration, Instant}};

use crate::{
    capture::{CaptureError, CapturedFrame, FrameSource},
    encoder::{EncodedAccessUnit, EncoderError, FfmpegH264Encoder, H264Backend},
    moonlight_video::{
        MoonlightSendError, MoonlightSendStats, MoonlightUdpSender, MoonlightVideoConfig,
        ReservedUdpPortPair,
    },
    moonlight_sdp::{MoonlightStreamProfile, VideoCodec},
    moonlight_session::{MediaPortPair, MediaTrack, MoonlightRtspSession},
    moonlight_launch::NegotiatedMoonlightCiphers,
    encoder::EncoderConfig,
    gst_encoded_video::{GstEncodedVideo, GstEncoder, GstInput},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineStep {
    Buffered,
    Sent { frame_index: u32, stats: MoonlightSendStats },
}

/// Measured counters from the video path. Timestamps currently begin when Rust receives a complete raw frame. These values describe only this
/// worker-local pipeline and do not imply end-to-end client latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PipelineHealth {
    pub captured_frames: u64,
    pub sent_frames: u64,
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub capture_failures: u64,
    pub encoder_failures: u64,
    pub send_failures: u64,
    pub last_frame_index: Option<u32>,
    pub last_frame_age_micros: Option<u64>,
    pub last_frame_received_to_send_micros: Option<u64>,
    pub max_frame_received_to_send_micros: Option<u64>,
}

#[derive(Debug)]
pub enum PipelineError {
    Capture(CaptureError),
    Encoder(EncoderError),
    EncodedSource(std::io::Error),
    Sender(MoonlightSendError),
    MissingCaptureTimestamp,
    ConfigurationMismatch,
    SessionNotReady(&'static str),
}

impl std::fmt::Display for PipelineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capture(error) => write!(f, "capture failed: {error}"),
            Self::Encoder(error) => write!(f, "encoding failed: {error}"),
            Self::EncodedSource(error) => write!(f, "encoded capture failed: {error}"),
            Self::Sender(error) => write!(f, "video send failed: {error}"),
            Self::MissingCaptureTimestamp => f.write_str("encoder output has no capture timestamp"),
            Self::ConfigurationMismatch => f.write_str("capture and encoder dimensions do not match"),
            Self::SessionNotReady(reason) => write!(f, "RTSP session is not ready for video: {reason}"),
        }
    }
}

impl std::error::Error for PipelineError {}

/// Preflight the real encoder and capture source without presenting frames or
/// assuming the client UDP endpoint. The stock client pings after PLAY.
pub(crate) struct PreparedStockVideo<S: FrameSource> {
    source: S,
    encoder: FfmpegH264Encoder,
    config: MoonlightVideoConfig,
    initial_idr: EncodedAccessUnit,
    latest_captured: Instant,
    bitrate_kbps: u32,
    fps: u32,
    width: u32,
    height: u32,
}

impl<S: FrameSource> PreparedStockVideo<S> {
    pub(crate) fn prepare(
        mut source: S, profile: &MoonlightStreamProfile, backend: H264Backend,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        if profile.codec != VideoCodec::H264 || profile.video_encryption_enabled() {
            return Err(Box::new(PipelineError::SessionNotReady("stock runtime supports unencrypted H.264 video only")));
        }
        // Our advertised 7.1.431 profile selects multi-block FEC in stock Moonlight.
        let video_config = MoonlightVideoConfig {
            fec_percentage: 20,
            ..MoonlightVideoConfig::default()
        }.apply_session_profile(profile, true)?;
        let mut encoder = FfmpegH264Encoder::spawn_backend(EncoderConfig {
            width: profile.width, height: profile.height,
            frames_per_second: profile.frames_per_second, bitrate_kbps: profile.bitrate_kbps,
        }, backend)?;
        let first = source.next_frame().map_err(PipelineError::Capture)?;
        let second = source.next_frame().map_err(PipelineError::Capture)?;
        let latest_captured = second.received_at;
        let initial_idr = encoder.prime(first, second)?;
        Ok(Self { source, encoder, config: video_config, initial_idr, latest_captured,
            width: profile.width, height: profile.height,
            bitrate_kbps: profile.bitrate_kbps, fps: profile.frames_per_second })
    }

    pub(crate) fn attach(
        self, reserved: ReservedUdpPortPair, peer: SocketAddr,
    ) -> Result<SoftwareVideoPipeline<S>, Box<dyn std::error::Error + Send + Sync>> {
        let sender = MoonlightUdpSender::bind_for_observed_peer(reserved, peer, self.config, self.bitrate_kbps, self.fps)?;
        let mut pipeline = SoftwareVideoPipeline::new(
            self.source, self.encoder, sender, self.width, self.height, self.width, self.height,
        )?;
        pipeline.stream_epoch = self.initial_idr.received_at.expect("preflight validated the capture timestamp");
        pipeline.initial_idr = Some(self.initial_idr);
        pipeline.submitted_frames = 2;
        pipeline.health.captured_frames = 2;
        pipeline.latest_frame_received_at = Some(self.latest_captured);
        Ok(pipeline)
    }
}

/// Preflights an already encoded PipeWire source before the existing PLAY path.
pub(crate) struct PreparedEncodedStockVideo {
    source: GstEncodedVideo,
    initial_idr: EncodedAccessUnit,
    config: MoonlightVideoConfig,
    bitrate_kbps: u32,
    fps: u32,
}

impl PreparedEncodedStockVideo {
    pub(crate) fn prepare(input: &GstInput, profile: &MoonlightStreamProfile, backend: GstEncoder)
        -> Result<Self, Box<dyn std::error::Error + Send + Sync>>
    {
        if profile.codec != VideoCodec::H264 || profile.video_encryption_enabled() {
            return Err(Box::new(PipelineError::SessionNotReady("stock runtime supports unencrypted H.264 video only")));
        }
        let config = MoonlightVideoConfig { fec_percentage: 20, ..MoonlightVideoConfig::default() }
            .apply_session_profile(profile, true)?;
        let mut source = GstEncodedVideo::spawn(input, EncoderConfig {
            width: profile.width, height: profile.height, frames_per_second: profile.frames_per_second,
            bitrate_kbps: profile.bitrate_kbps,
        }, backend).map_err(PipelineError::EncodedSource)?;
        let initial_idr = source.next().map_err(PipelineError::EncodedSource)?;
        let kind = |kind| initial_idr.nals.iter().any(|nal| nal.first().is_some_and(|header| header & 31 == kind));
        if ![9, 7, 8, 5].into_iter().all(kind) {
            return Err(Box::new(PipelineError::EncodedSource(std::io::Error::new(
                std::io::ErrorKind::InvalidData, "first encoded unit needs AUD, SPS, PPS and IDR",
            ))));
        }
        Ok(Self { source, initial_idr, config, fps: profile.frames_per_second, bitrate_kbps: profile.bitrate_kbps })
    }

    pub(crate) fn attach(self, reserved: ReservedUdpPortPair, peer: SocketAddr)
        -> Result<EncodedStockVideo, Box<dyn std::error::Error + Send + Sync>>
    {
        let sender = MoonlightUdpSender::bind_for_observed_peer(reserved, peer, self.config, self.bitrate_kbps, self.fps)?;
        Ok(EncodedStockVideo {
            source: self.source, stream_epoch: self.initial_idr.received_at.ok_or(PipelineError::MissingCaptureTimestamp)?,
            initial_idr: Some(self.initial_idr), sender, next_frame_index: 1, health: PipelineHealth::default(),
        })
    }
}

pub(crate) struct EncodedStockVideo {
    source: GstEncodedVideo,
    initial_idr: Option<EncodedAccessUnit>,
    sender: MoonlightUdpSender,
    stream_epoch: Instant,
    next_frame_index: u32,
    health: PipelineHealth,
}

impl EncodedStockVideo {
    pub(crate) fn health(&self) -> PipelineHealth { self.health }

    pub(crate) fn pump_once(&mut self) -> Result<PipelineStep, PipelineError> {
        let (unit, handoff) = match self.initial_idr.take() {
            Some(unit) => (unit, None),
            None => self.source.next_with_handoff().map_err(|error| {
                self.health.encoder_failures = self.health.encoder_failures.saturating_add(1);
                PipelineError::EncodedSource(error)
            })?,
        };
        let frame_index = self.next_frame_index;
        self.sender.note_encoded_handoff(handoff);
        let stats = send_unit_with_timing(&mut self.sender, self.stream_epoch, frame_index, unit, false)
            .map_err(|error| {
                if matches!(&error, PipelineError::Sender(_)) {
                    self.health.send_failures = self.health.send_failures.saturating_add(1);
                }
                error
            })?;
        self.health.sent_frames = self.health.sent_frames.saturating_add(1);
        self.health.packets_sent = self.health.packets_sent.saturating_add(stats.packets as u64);
        self.health.bytes_sent = self.health.bytes_sent.saturating_add(stats.bytes as u64);
        self.health.last_frame_index = Some(frame_index);
        self.next_frame_index = self.next_frame_index.wrapping_add(1);
        Ok(PipelineStep::Sent { frame_index, stats })
    }
}

/// Synchronous producer path. Keep `pump_once` on a dedicated media thread.
pub struct SoftwareVideoPipeline<S: FrameSource> {
    source: S,
    initial_idr: Option<EncodedAccessUnit>,
    encoder: FfmpegH264Encoder,
    sender: MoonlightUdpSender,
    stream_epoch: Instant,
    submitted_frames: u64,
    next_frame_index: u32,
    health: PipelineHealth,
    latest_frame_received_at: Option<Instant>,
}

impl<S: FrameSource> SoftwareVideoPipeline<S> {
    /// Reserve video transport before RTSP SETUP and build its negotiated media pipeline later.
    /// The caller must derive ciphers from the authenticated launch key and retain the
    /// returned reservation until the client RTP/RTCP ports are known.
    pub fn reserve_video_ports(server_bind_ip: IpAddr) -> Result<ReservedUdpPortPair, std::io::Error> {
        ReservedUdpPortPair::bind(server_bind_ip)
    }

    /// Build the Rust H.264 sender from the profile and client ports negotiated by RTSP.
    /// Call this from the session-aware PLAY callback after verifying playback has started.
    pub fn from_rtsp_session(
        source: S,
        session: &MoonlightRtspSession,
        ciphers: NegotiatedMoonlightCiphers,
        reserved_ports: ReservedUdpPortPair,
        peer_ip: IpAddr,
        multi_fec_supported: bool,
    ) -> Result<(Self, MediaPortPair), Box<dyn std::error::Error + Send + Sync>> {
        let profile = session.stream_profile()
            .ok_or(PipelineError::SessionNotReady("ANNOUNCE profile is missing"))?;
        let video_ports = session.negotiated_track_ports(MediaTrack::Video)
            .ok_or(PipelineError::SessionNotReady("video SETUP has not completed"))?;
        if session.state() != crate::moonlight_session::SessionState::Playing {
            return Err(Box::new(PipelineError::SessionNotReady("PLAY has not been acknowledged")));
        }
        Self::from_reserved_session(
            source, profile, ciphers, reserved_ports, peer_ip, video_ports.client, multi_fec_supported,
        )
    }

    /// Build the H.264 media path after ANNOUNCE/SETUP using the exact server ports already
    /// advertised by the RTSP session. The caller must authenticate the launch and keep
    /// audio/control reservations alive separately.
    pub fn from_reserved_session(
        source: S,
        profile: &MoonlightStreamProfile,
        ciphers: NegotiatedMoonlightCiphers,
        reserved_ports: ReservedUdpPortPair,
        peer_ip: IpAddr,
        client_video_ports: MediaPortPair,
        multi_fec_supported: bool,
    ) -> Result<(Self, MediaPortPair), Box<dyn std::error::Error + Send + Sync>> {
        if profile.codec != VideoCodec::H264 {
            return Err(Box::new(crate::moonlight_video::MoonlightPacketError::UnsupportedCodec));
        }
        let video_config = MoonlightVideoConfig {
            ..MoonlightVideoConfig::default()
        };
        // Validate negotiated encryption, FEC, and port ownership before spawning FFmpeg.
        let (sender, advertised_ports) = MoonlightUdpSender::bind_for_session(
            reserved_ports,
            peer_ip,
            client_video_ports,
            video_config,
            profile,
            multi_fec_supported,
            ciphers.video,
        )?;
        let encoder = FfmpegH264Encoder::spawn(EncoderConfig {
            width: profile.width,
            height: profile.height,
            frames_per_second: profile.frames_per_second,
            bitrate_kbps: profile.bitrate_kbps,
        })?;
        let pipeline = Self::new(
            source, encoder, sender,
            profile.width, profile.height, profile.width, profile.height,
        )?;
        Ok((pipeline, advertised_ports))
    }

    /// Convenience constructor for callers that already know the negotiated client ports.
    /// Streaming servers should reserve and advertise the returned pair before SETUP.
    pub fn from_negotiated_session(
        source: S,
        profile: &MoonlightStreamProfile,
        ciphers: NegotiatedMoonlightCiphers,
        server_bind_ip: IpAddr,
        peer_ip: IpAddr,
        client_video_ports: MediaPortPair,
        multi_fec_supported: bool,
    ) -> Result<(Self, MediaPortPair), Box<dyn std::error::Error + Send + Sync>> {
        let reserved_ports = Self::reserve_video_ports(server_bind_ip)?;
        Self::from_reserved_session(
            source, profile, ciphers, reserved_ports, peer_ip, client_video_ports, multi_fec_supported,
        )
    }

    pub fn new(
        source: S,
        encoder: FfmpegH264Encoder,
        sender: MoonlightUdpSender,
        capture_width: u32,
        capture_height: u32,
        encoder_width: u32,
        encoder_height: u32,
    ) -> Result<Self, PipelineError> {
        if capture_width != encoder_width || capture_height != encoder_height {
            return Err(PipelineError::ConfigurationMismatch);
        }
        Ok(Self {
            source, initial_idr: None, encoder, sender, stream_epoch: Instant::now(),
            submitted_frames: 0, next_frame_index: 1,
            health: PipelineHealth::default(), latest_frame_received_at: None,
        })
    }

    fn capture(&mut self) -> Result<CapturedFrame, PipelineError> {
        match self.source.next_frame() {
            Ok(frame) => {
                self.health.captured_frames = self.health.captured_frames.saturating_add(1);
                self.latest_frame_received_at = Some(frame.received_at);
                Ok(frame)
            }
            Err(error) => {
                self.health.capture_failures = self.health.capture_failures.saturating_add(1);
                Err(PipelineError::Capture(error))
            }
        }
    }

    pub(crate) fn refresh_keyframe(&mut self) -> Result<(), PipelineError> {
        let first = self.capture()?;
        let second = self.capture()?;
        let idr = match self.encoder.restart().and_then(|_| self.encoder.prime(first, second)) {
            Ok(idr) => idr,
            Err(error) => {
                self.health.encoder_failures = self.health.encoder_failures.saturating_add(1);
                return Err(PipelineError::Encoder(error));
            }
        };
        // Keep the sender, packet sequence, frame index and original clock.
        self.submitted_frames = 2;
        self.initial_idr = Some(idr);
        Ok(())
    }

    /// Captures and submits one frame, then sends an access unit if FFmpeg has completed
    /// one. AUD framing means the first output commonly becomes available after frame 2.
    pub fn pump_once(&mut self) -> Result<PipelineStep, PipelineError> {
        if let Some(unit) = self.initial_idr.take() { return self.send(unit); }
        let frame = self.capture()?;
        if let Err(error) = self.encoder.submit(&frame) {
            self.health.encoder_failures = self.health.encoder_failures.saturating_add(1);
            return Err(PipelineError::Encoder(error));
        }
        self.submitted_frames = self.submitted_frames.saturating_add(1);
        if self.submitted_frames < 2 { return Ok(PipelineStep::Buffered); }
        match self.encoder.receive_timeout(Duration::from_millis(250)) {
            Ok(Some(unit)) => self.send(unit),
            Ok(None) => Ok(PipelineStep::Buffered),
            Err(error) => {
                self.health.encoder_failures = self.health.encoder_failures.saturating_add(1);
                Err(PipelineError::Encoder(error))
            }
        }
    }

    /// Return a measured snapshot. Latest frame age is recalculated when this is called.
    pub fn health(&self) -> PipelineHealth {
        let mut snapshot = self.health;
        snapshot.last_frame_age_micros = self.latest_frame_received_at.map(|frame_received_at| {
            duration_micros(Instant::now().saturating_duration_since(frame_received_at))
        });
        snapshot
    }

    /// Closes encoder input, sends any final buffered access units, and returns send stats.
    pub fn finish(self) -> Result<Vec<(u32, MoonlightSendStats)>, PipelineError> {
        let SoftwareVideoPipeline { encoder, sender, stream_epoch, next_frame_index, initial_idr, .. } = self;
        let mut sender = sender;
        let mut next_frame_index = next_frame_index;
        let mut sent = Vec::new();
        for unit in initial_idr.into_iter().chain(encoder.finish().map_err(PipelineError::Encoder)?) {
            let frame_index = next_frame_index;
            let stats = send_unit(&mut sender, stream_epoch, frame_index, unit)?;
            sent.push((frame_index, stats));
            next_frame_index = next_frame_index.wrapping_add(1);
        }
        Ok(sent)
    }

    fn send(&mut self, unit: EncodedAccessUnit) -> Result<PipelineStep, PipelineError> {
        let frame_received_at = unit.received_at.ok_or(PipelineError::MissingCaptureTimestamp)?;
        let frame_index = self.next_frame_index;
        let stats = match send_unit(&mut self.sender, self.stream_epoch, frame_index, unit) {
            Ok(stats) => stats,
            Err(PipelineError::Sender(error)) => {
                self.health.send_failures = self.health.send_failures.saturating_add(1);
                return Err(PipelineError::Sender(error));
            }
            Err(error) => return Err(error),
        };
        let age = duration_micros(Instant::now().saturating_duration_since(frame_received_at));
        self.health.sent_frames = self.health.sent_frames.saturating_add(1);
        self.health.packets_sent = self.health.packets_sent.saturating_add(stats.packets as u64);
        self.health.bytes_sent = self.health.bytes_sent.saturating_add(stats.bytes as u64);
        self.health.last_frame_index = Some(frame_index);
        self.health.last_frame_received_to_send_micros = Some(age);
        self.health.max_frame_received_to_send_micros = Some(
            self.health.max_frame_received_to_send_micros.unwrap_or(0).max(age)
        );
        self.next_frame_index = self.next_frame_index.wrapping_add(1);
        Ok(PipelineStep::Sent { frame_index, stats })
    }
}

fn duration_micros(duration: Duration) -> u64 {
    duration.as_micros().min(u64::MAX as u128) as u64
}

fn send_unit(
    sender: &mut MoonlightUdpSender,
    stream_epoch: Instant,
    frame_index: u32,
    unit: EncodedAccessUnit,
) -> Result<MoonlightSendStats, PipelineError> {
    send_unit_with_timing(sender, stream_epoch, frame_index, unit, true)
}

fn send_unit_with_timing(
    sender: &mut MoonlightUdpSender, stream_epoch: Instant, frame_index: u32,
    unit: EncodedAccessUnit, has_raw_capture_timing: bool,
) -> Result<MoonlightSendStats, PipelineError> {
    let frame_received_at = unit.received_at.ok_or(PipelineError::MissingCaptureTimestamp)?;
    let elapsed = frame_received_at.saturating_duration_since(stream_epoch);
    let timestamp_90khz = (elapsed.as_nanos().saturating_mul(90_000) / 1_000_000_000) as u32;
    let processing_latency = Instant::now().saturating_duration_since(frame_received_at);
    let latency_tenths_ms = if has_raw_capture_timing {
        (processing_latency.as_micros() / 100).min(u16::MAX as u128) as u16
    } else { 0 };
    let is_idr = unit.nals.iter().any(|nal| nal.first().is_some_and(|header| *header & 0x1f == 5));
    let nals: Vec<&[u8]> = unit.nals.iter().map(Vec::as_slice).collect();
    sender.note_frame_ready(frame_received_at);
    sender.send_access_unit(frame_index, timestamp_90khz, is_idr, latency_tenths_ms, &nals)
        .map_err(PipelineError::Sender)
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, net::UdpSocket};
    use aes_gcm::{aead::Aead, Aes128Gcm, KeyInit, Nonce};

    use crate::{
        capture::CapturedFrame,
        encoder::EncoderConfig,
        moonlight_video::MoonlightVideoConfig,
        moonlight_sdp::{MoonlightStreamProfile, VideoCodec},
        moonlight_session::MediaPortPair,
        moonlight_launch::MoonlightLaunchCrypto,
    };

    use super::*;

    struct Frames(VecDeque<CapturedFrame>);

    impl FrameSource for Frames {
        fn next_frame(&mut self) -> Result<CapturedFrame, CaptureError> {
            self.0.pop_front().ok_or(CaptureError::ProcessExited(Some(0)))
        }
    }

    #[test]
    fn rtsp_setup_ports_feed_the_reserved_encrypted_video_pipeline() {
        use std::net::{IpAddr, Ipv4Addr};
        use crate::moonlight_session::{MediaTrack, MoonlightMediaPorts, MoonlightRtspSession};

        let profile = MoonlightStreamProfile {
            width: 16, height: 16, frames_per_second: 30, bitrate_kbps: 500,
            packet_size: 1200, codec: VideoCodec::H264, minimum_fec_packets: 0,
            moonlight_feature_flags: 0, nvidia_feature_flags: 0,
            encryption_flags: crate::moonlight_sdp::SS_ENC_VIDEO,
        };
        let video_reservation = SoftwareVideoPipeline::<Frames>::reserve_video_ports(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        let advertised_video_ports = video_reservation.ports();
        let audio_reservation = ReservedUdpPortPair::bind(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        let control_reservation = ReservedUdpPortPair::bind(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        let mut rtsp = MoonlightRtspSession::with_media_ports("stream-1", MoonlightMediaPorts {
            video: advertised_video_ports,
            audio: audio_reservation.ports(),
            control: control_reservation.ports(),
        });

        let sdp = format!(
            "v=0\r\na=x-nv-video[0].clientViewportWd:16\r\na=x-nv-video[0].clientViewportHt:16\r\na=x-nv-video[0].maxFPS:30\r\na=x-nv-video[0].packetSize:1200\r\na=x-nv-vqos[0].bw.maximumBitrateKbps:500\r\na=x-nv-vqos[0].bitStreamFormat:0\r\n"
        );
        let announce_wire = format!(
            "ANNOUNCE rtsp://host RTSP/1.0\r\nCSeq: 1\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{}",
            sdp.len(), sdp,
        );
        let announce = crate::rtsp::RtspDecoder::default().push(announce_wire.as_bytes()).unwrap().into_iter().next().expect("ANNOUNCE should decode");
        assert_eq!(rtsp.handle(announce).response.status, 200);
        let (receiver, client_rtp) = loop {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            let port = socket.local_addr().unwrap().port();
            if port % 2 == 0 && port < u16::MAX { break (socket, port); }
        };
        receiver.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let client_ports = MediaPortPair::new(client_rtp, client_rtp + 1).unwrap();
        let setup_wire = format!(
            "SETUP rtsp://host/streamid=video RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/UDP;unicast;client_port={}-{}\r\nContent-Length: 0\r\n\r\n",
            client_ports.rtp(), client_ports.rtcp(),
        );
        let setup = crate::rtsp::RtspDecoder::default().push(setup_wire.as_bytes()).unwrap().into_iter().next().expect("SETUP should decode");
        let setup_result = rtsp.handle(setup);
        assert_eq!(setup_result.response.status, 200);
        let transport = &setup_result.response.headers.iter().find(|(name, _)| name == "Transport").unwrap().1;
        assert!(transport.contains(&format!(
            "server_port={}-{}", advertised_video_ports.rtp(), advertised_video_ports.rtcp(),
        )));
        assert_eq!(rtsp.negotiated_track_ports(MediaTrack::Video).unwrap().client, client_ports);
        let premature_ports = SoftwareVideoPipeline::<Frames>::reserve_video_ports(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        let premature_ciphers = MoonlightLaunchCrypto::from_rikey_hex(&"66".repeat(16)).unwrap()
            .establish_for_profile(false, &profile).unwrap();
        let premature = SoftwareVideoPipeline::from_rtsp_session(
            Frames(VecDeque::new()), &rtsp, premature_ciphers, premature_ports,
            IpAddr::V4(Ipv4Addr::LOCALHOST), false,
        ).err().expect("media must not start before PLAY");
        assert!(premature.to_string().contains("PLAY"));

        let source = Frames(VecDeque::from([0x24, 0x8c].map(|fill| CapturedFrame {
            width: 16, height: 16, received_at: Instant::now(), bgra: vec![fill; 16 * 16 * 4].into(),
        })));
        let ciphers = MoonlightLaunchCrypto::from_rikey_hex(&"66".repeat(16)).unwrap()
            .establish_for_profile(false, &profile).unwrap();
        let play = format!("PLAY rtsp://host/streamid=video RTSP/1.0\r\nCSeq: 3\r\nSession: stream-1\r\nContent-Length: 0\r\n\r\n");
        let play = crate::rtsp::RtspDecoder::default().push(play.as_bytes()).unwrap()
            .into_iter().next().expect("PLAY should decode");
        assert_eq!(rtsp.handle(play).response.status, 200);
        let (mut pipeline, server_ports) = SoftwareVideoPipeline::from_rtsp_session(
            source, &rtsp, ciphers, video_reservation,
            IpAddr::V4(Ipv4Addr::LOCALHOST), false,
        ).expect("RTSP-negotiated session should create the Rust video path");
        assert_eq!(server_ports, advertised_video_ports);
        pipeline.pump_once().unwrap();
        pipeline.pump_once().unwrap();
        pipeline.finish().unwrap();

        let mut packet = [0; 1400];
        let (bytes, _) = receiver.recv_from(&mut packet).unwrap();
        assert_eq!(bytes, 1216 + crate::crypto::MOONLIGHT_VIDEO_PREFIX_BYTES);
        assert_eq!(packet[11], b'V', "negotiated video encryption must protect every sent shard");

        // A minimal client-side protocol simulator opens the actual UDP datagram with
        // the launch key, then checks the decrypted RTP/NV framing and FEC metadata.
        let client_cipher = Aes128Gcm::new_from_slice(&[0x66; 16]).unwrap();
        let mut sealed = packet[32..bytes].to_vec();
        sealed.extend_from_slice(&packet[16..32]);
        let plaintext = client_cipher.decrypt(Nonce::from_slice(&packet[..12]), sealed.as_ref()).unwrap();
        assert_eq!(plaintext.len(), 1216);
        assert_eq!(&plaintext[..2], &[0x90, 96]);
        assert_eq!(&plaintext[16..20], &[0, 0, 0, 0]); // Initial stream packet index.
        assert_eq!(&plaintext[20..24], &1_u32.to_le_bytes()); // Stock receiver starts at frame 1.
        let nv_header_start = 16;
        let fec_info = u32::from_le_bytes(
            plaintext[nv_header_start + 12..nv_header_start + 16].try_into().unwrap(),
        );
        assert_eq!((fec_info >> 12) & 0x3ff, 0, "first transmitted shard is data shard zero");
        assert!((fec_info >> 22) & 0x3ff > 0, "frame advertises at least one data shard");
        assert!(
            plaintext[32..]
                .windows(4).any(|bytes| bytes == [0, 0, 0, 1]),
            "decrypted shard must contain Annex-B H.264 payload",
        );
    }

    #[test]
    fn refuses_negotiated_video_encryption_before_encoder_startup_without_a_cipher() {
        use std::net::{IpAddr, Ipv4Addr};

        let profile = MoonlightStreamProfile {
            width: 16, height: 16, frames_per_second: 30, bitrate_kbps: 500,
            packet_size: 1200, codec: VideoCodec::H264, minimum_fec_packets: 0,
            moonlight_feature_flags: 0, nvidia_feature_flags: 0,
            encryption_flags: crate::moonlight_sdp::SS_ENC_VIDEO,
        };
        let source = Frames(VecDeque::new());
        let ciphers = crate::moonlight_launch::NegotiatedMoonlightCiphers {
            rtsp: None,
            video: None,
        };
        let error = SoftwareVideoPipeline::from_negotiated_session(
            source, &profile, ciphers,
            IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V4(Ipv4Addr::LOCALHOST),
            MediaPortPair::new(47998, 47999).unwrap(), false,
        ).err().expect("required video encryption must fail closed");
        assert!(error.to_string().contains("requires an established video cipher"));
    }

    #[test]
    fn sends_launch_encrypted_h264_from_capture_pipeline_over_udp() {
        let config = EncoderConfig { width: 16, height: 16, frames_per_second: 30, bitrate_kbps: 500 };
        let source = Frames(VecDeque::from([0x30, 0xa0].map(|fill| CapturedFrame {
            width: config.width,
            height: config.height,
            received_at: Instant::now(),
            bgra: vec![fill; 16 * 16 * 4].into(),
        })));
        let encoder = FfmpegH264Encoder::spawn(config).expect("CI installs FFmpeg with libx264");
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_read_timeout(Some(Duration::from_millis(250))).unwrap();
        let launch = crate::moonlight_launch::MoonlightLaunchCrypto::from_rikey_hex(&"33".repeat(16)).unwrap();
        let video_cipher = launch.establish(false, true).unwrap().video;
        let sender = MoonlightUdpSender::bind(
            "127.0.0.1:0".parse().unwrap(),
            receiver.local_addr().unwrap(),
            MoonlightVideoConfig { encryption_required: true, ..MoonlightVideoConfig::default() },
            video_cipher,
        ).unwrap();
        let mut pipeline = SoftwareVideoPipeline::new(source, encoder, sender, 16, 16, 16, 16).unwrap();
        pipeline.pump_once().unwrap();
        pipeline.pump_once().unwrap();
        pipeline.finish().unwrap();

        let mut encrypted_packets = Vec::new();
        let mut packet = [0; 2048];
        while let Ok((bytes, _)) = receiver.recv_from(&mut packet) {
            encrypted_packets.push(packet[..bytes].to_vec());
        }
        assert!(!encrypted_packets.is_empty(), "the encoded video pipeline should emit UDP shards");
        for packet in &encrypted_packets {
            assert!(packet.len() > crate::crypto::MOONLIGHT_VIDEO_PREFIX_BYTES);
            assert_eq!(packet[11], b'V');
        }
        assert_eq!(&encrypted_packets[0][..8], &0_u64.to_le_bytes());
    }

    #[test]
    fn sends_captured_encoded_h264_over_moonlight_udp_path() {
        let config = EncoderConfig { width: 16, height: 16, frames_per_second: 30, bitrate_kbps: 500 };
        let source = Frames(VecDeque::from([0x20, 0x90].map(|fill| CapturedFrame {
            width: config.width,
            height: config.height,
            received_at: Instant::now(),
            bgra: vec![fill; 16 * 16 * 4].into(),
        })));
        let encoder = FfmpegH264Encoder::spawn(config).expect("CI installs FFmpeg with libx264");
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let sender = MoonlightUdpSender::bind(
            "127.0.0.1:0".parse().unwrap(), receiver.local_addr().unwrap(),
            MoonlightVideoConfig::default(), None,
        ).unwrap();
        let mut pipeline = SoftwareVideoPipeline::new(source, encoder, sender, 16, 16, 16, 16).unwrap();
        assert_eq!(pipeline.pump_once().unwrap(), PipelineStep::Buffered);
        let second = pipeline.pump_once().unwrap();
        let sent_before_finish = usize::from(matches!(second, PipelineStep::Sent { .. }));
        let health = pipeline.health();
        assert_eq!(health.captured_frames, 2);
        assert_eq!(health.sent_frames, sent_before_finish as u64);
        assert!(health.last_frame_age_micros.is_some());
        assert_eq!(health.send_failures, 0);
        let flushed = pipeline.finish().unwrap();
        assert_eq!(sent_before_finish + flushed.len(), 2);

        let mut packet = [0; 1400];
        let (bytes, _) = receiver.recv_from(&mut packet).unwrap();
        assert_eq!(bytes, 1200);
        assert_eq!(&packet[..2], &[0x90, 96]);
        let (bytes, _) = receiver.recv_from(&mut packet).unwrap();
        assert_eq!(bytes, 1200);
        assert_eq!(&packet[..2], &[0x90, 96]);
    }
}
