//! Authenticated GameStream launch leases and encrypted RTSP/TCP dispatch.
//! A launch reserves a real listener. The worker drives one bounded transaction
//! at a time; the same lease owns its session, key and sequence state throughout.

use std::{
    collections::HashSet,
    io,
    net::{IpAddr, SocketAddr, TcpListener},
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, TryLockError},
    time::{Duration, Instant},
};

use rand::{distributions::Alphanumeric, rngs::OsRng, Rng};
use subtle::ConstantTimeEq;

use crate::{
    capture::{CaptureConfig, FrameSource, PipeWireCapture},
    desktop_input::{ApprovedDesktopInput, InputDispatcher},
    http::HttpRequest,
    encoder::H264Backend,
    moonlight_audio::{StereoProfile, StockAudioEncoder, StockAudioSender},
    moonlight_control::{ControlEndpoint, EndpointEvent},
    moonlight_control_v2::ControlReceiver,
    moonlight_discovery::{AppId, MoonlightDiscovery},
    moonlight_launch::MoonlightLaunchCrypto,
    moonlight_pairing::PairedClient,
    moonlight_rtsp_crypto::MoonlightRtspCipher,
    moonlight_sdp::MoonlightStreamProfile,
    gst_encoded_video::{GstEncoder, GstInput},
    pipeline::{EncodedStockVideo, PipelineError, PipelineHealth, PipelineStep, PreparedEncodedStockVideo, PreparedStockVideo, SoftwareVideoPipeline},
    moonlight_session::{MediaTrack, MoonlightMediaPorts, MoonlightRtspSession, SessionEvent, SessionState},
    moonlight_video::ReservedUdpPortPair,
    rtsp_connection::{serve_encrypted_rtsp_transaction, RtspConnectionError},
    tls_http::{HttpResponse, HttpStatus},
};

const LAUNCH_LIFETIME: Duration = Duration::from_secs(30);
const TRANSACTION_TIMEOUT: Duration = Duration::from_secs(3);
const KEYFRAME_COOLDOWN: Duration = Duration::from_millis(500);
const MAX_LAUNCHES: usize = 8;
const MAX_USED_KEYS: usize = 16_384;

pub struct MoonlightLaunchBroker {
    local_ip: IpAddr,
    state: Mutex<BrokerState>,
    video_source: Option<VideoFactory>,
    headless_encoder: Option<(AppId, GstInput, GstEncoder)>,
    video_encoder: H264Backend,
    audio_source: Option<AudioFactory>,
    input: Option<InputDispatcher>,
    stopping: AtomicBool,
}

type RuntimeError = Box<dyn std::error::Error + Send + Sync>;
type RuntimeSource = Box<dyn FrameSource + Send>;
type VideoFactory = Box<dyn Fn(AppId, &MoonlightStreamProfile) -> Result<RuntimeSource, RuntimeError> + Send + Sync>;
type AudioFactory = Box<dyn Fn(StereoProfile) -> io::Result<PreparedAudio> + Send + Sync>;
type PcmSource = Box<dyn FnMut() -> io::Result<Vec<i16>> + Send>;

struct PreparedAudio {
    source: PcmSource,
    primed: Vec<i16>,
    encoder: StockAudioEncoder,
    period: Duration,
}

pub struct StockAudioSession {
    source: PcmSource,
    primed: Option<Vec<i16>>,
    sender: StockAudioSender,
    period: Duration,
    next_frame: Instant,
    lifecycle: Arc<PlaybackLease>,
}

impl StockAudioSession {
    /// Pump on a dedicated audio worker. No default device is ever acquired by
    /// the broker, and only the validated stock audio peer receives datagrams.
    pub fn pump_once(&mut self) -> io::Result<Option<usize>> {
        if self.lifecycle.stopped.load(Ordering::Acquire) { return Ok(None); }
        let frame = self.primed.take().map_or_else(|| (self.source)(), Ok);
        let step = frame.and_then(|pcm| {
            let wait = self.next_frame.saturating_duration_since(Instant::now());
            if !wait.is_zero() { std::thread::sleep(wait); }
            if self.lifecycle.stopped.load(Ordering::Acquire) { return Ok(None); }
            self.next_frame = Instant::now() + self.period;
            self.sender.send_pcm(&pcm).map(Some)
        });
        if step.is_err() { self.lifecycle.stopped.store(true, Ordering::Release); }
        step
    }
}
impl Drop for StockAudioSession {
    fn drop(&mut self) { self.lifecycle.stopped.store(true, Ordering::Release); }
}

#[derive(Default)]
pub(crate) struct PlaybackLease {
    pub(crate) running: AtomicBool,
    pub(crate) stopped: AtomicBool,
    keyframe_requested: AtomicBool,
}

impl PlaybackLease {
    pub(crate) fn can_dispatch_input(&self) -> bool {
        self.running.load(Ordering::Acquire) && !self.stopped.load(Ordering::Acquire)
    }

    fn live(&self, now: Instant, expires: Instant) -> bool {
        !self.stopped.load(Ordering::Acquire) && (now < expires || self.running.load(Ordering::Acquire))
    }
}

enum PreparedVideoLane {
    Raw(PreparedStockVideo<RuntimeSource>),
    Encoded(PreparedEncodedStockVideo),
}
impl PreparedVideoLane {
    fn attach(self, reserved: ReservedUdpPortPair, peer: SocketAddr) -> Result<VideoLane, RuntimeError> {
        match self {
            Self::Raw(prepared) => prepared.attach(reserved, peer).map(VideoLane::Raw),
            Self::Encoded(prepared) => prepared.attach(reserved, peer).map(VideoLane::Encoded),
        }
    }
}

enum VideoLane {
    Raw(SoftwareVideoPipeline<RuntimeSource>),
    Encoded(EncodedStockVideo),
}
impl VideoLane {
    fn health(&self) -> PipelineHealth {
        match self { Self::Raw(worker) => worker.health(), Self::Encoded(worker) => worker.health() }
    }
    fn pump_once(&mut self) -> Result<PipelineStep, PipelineError> {
        match self { Self::Raw(worker) => worker.pump_once(), Self::Encoded(worker) => worker.pump_once() }
    }
}

/// Move this handle to a dedicated media thread. It owns the prepared encoder,
/// assigned source, and the original server UDP reservation for this launch.
pub struct StockVideoSession {
    pub client_id: String,
    pub app_id: AppId,
    worker: VideoLane,
    lifecycle: Arc<PlaybackLease>,
    next_recovery: Option<Instant>,
}
impl StockVideoSession {
    fn recovery_due(&self, now: Instant) -> bool {
        self.next_recovery.is_none_or(|next| now >= next)
    }

    pub fn pump_once(&mut self) -> Result<Option<PipelineStep>, PipelineError> {
        if self.lifecycle.stopped.load(Ordering::Acquire) { return Ok(None); }
        let recover = self.recovery_due(Instant::now())
            && self.worker.health().sent_frames > 0
            && self.lifecycle.keyframe_requested.swap(false, Ordering::AcqRel);
        let result = match &mut self.worker {
            VideoLane::Raw(worker) if recover => {
                let refreshed = worker.refresh_keyframe();
                self.next_recovery = Some(Instant::now() + KEYFRAME_COOLDOWN);
                refreshed.and_then(|()| {
                    if self.lifecycle.stopped.load(Ordering::Acquire) { return Ok(None); }
                    worker.pump_once().map(Some)
                })
            }
            // The encoded graph keeps its normal one-second GOP. It is never
            // restarted or represented as immediate recovery on a keyframe request.
            worker => worker.pump_once().map(Some),
        };
        match result {
            Ok(step) => Ok(step),
            Err(error) => {
                self.lifecycle.stopped.store(true, Ordering::Release);
                Err(error)
            }
        }
    }

    pub fn health(&self) -> PipelineHealth { self.worker.health() }
}
impl Drop for StockVideoSession {
    fn drop(&mut self) { self.lifecycle.stopped.store(true, Ordering::Release); }
}

#[derive(Default)]
struct BrokerState {
    launches: Vec<Slot>,
    used_keys: HashSet<[u8; 32]>,
}
impl BrokerState {
    fn reap(&mut self, now: Instant) {
        self.launches.retain(|slot| {
            if slot.lifecycle.live(now, slot.expires) { return true; }
            slot.close_listener();
            false
        });
    }
}

struct Slot {
    client_id: String,
    app_id: AppId,
    expires: Instant,
    state: Arc<Mutex<Launch>>,
    lifecycle: Arc<PlaybackLease>,
}
impl Slot {
    fn close_listener(&self) {
        self.lifecycle.stopped.store(true, Ordering::Release);
        if let Ok(mut launch) = self.state.try_lock() {
            launch.listener.take();
        }
    }
}

struct Launch {
    client_id: String,
    app_id: AppId,
    key_id: u32,
    expected_peer: IpAddr,
    listener: Option<TcpListener>,
    cipher: MoonlightRtspCipher,
    session: MoonlightRtspSession,
    media: LaunchMedia,
    prepared_video: Option<PreparedVideoLane>,
    prepared_audio: Option<PreparedAudio>,
    play_acknowledged: bool,
    control_authenticated: bool,
    lifecycle: Arc<PlaybackLease>,
    expires: Instant,
}
impl Drop for Launch {
    fn drop(&mut self) { self.lifecycle.stopped.store(true, Ordering::Release); }
}

struct LaunchMedia {
    video: Option<ReservedUdpPortPair>,
    audio: Option<ReservedUdpPortPair>,
    control: ControlEndpoint,
    ping_token: [u8; 16],
    video_peer: Option<SocketAddr>,
    audio_peer: Option<SocketAddr>,
}

impl LaunchMedia {
    fn bind(ip: IpAddr, receiver: ControlReceiver) -> io::Result<Self> {
        let video = ReservedUdpPortPair::bind(ip)?;
        let audio = ReservedUdpPortPair::bind(ip)?;
        let control = ControlEndpoint::from_reserved(ReservedUdpPortPair::bind(ip)?, receiver)?;
        video.rtp_socket().set_nonblocking(true)?;
        audio.rtp_socket().set_nonblocking(true)?;
        let mut ping_token = [0; 16];
        for (byte, random) in ping_token.iter_mut().zip(OsRng.sample_iter(Alphanumeric)) {
            *byte = random;
        }
        Ok(Self { video: Some(video), audio: Some(audio), control, ping_token, video_peer: None, audio_peer: None })
    }

    fn ports(&self) -> MoonlightMediaPorts {
        MoonlightMediaPorts { video: self.video.as_ref().expect("ports assigned before taking video").ports(), audio: self.audio.as_ref().expect("ports assigned before taking audio").ports(), control: self.control.ports() }
    }

    fn poll_track(&mut self, track: MediaTrack, expected_ip: IpAddr) -> io::Result<Option<SocketAddr>> {
        let (socket, peer) = match track {
            MediaTrack::Video => {
                let Some(video) = &self.video else { return Ok(None); };
                (video.rtp_socket(), &mut self.video_peer)
            },
            MediaTrack::Audio => {
                let Some(audio) = &self.audio else { return Ok(None); };
                (audio.rtp_socket(), &mut self.audio_peer)
            },
            MediaTrack::Control => return Ok(None),
        };
        if peer.is_some() { return Ok(None); }
        // SS_PING is exactly a 16-byte ASCII payload and a 32-bit sequence.
        // One extra byte makes oversized datagrams distinguishable after recv truncation.
        let mut packet = [0_u8; 21];
        for _ in 0..8 {
            match socket.recv_from(&mut packet) {
                Ok((20, from)) if normalize(from.ip()) == expected_ip
                    && bool::from(packet[..16].ct_eq(self.ping_token.as_slice())) => {
                        *peer = Some(from);
                        return Ok(Some(from));
                    }
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }
}

#[derive(Debug)]
pub struct MediaPeer {
    pub client_id: String,
    pub app_id: AppId,
    pub track: MediaTrack,
    pub address: SocketAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlPeerState {
    Connected,
    StartupAuthenticated,
    Disconnected,
}

#[derive(Debug)]
pub struct ControlPeer {
    pub client_id: String,
    pub app_id: AppId,
    pub address: SocketAddr,
    pub state: ControlPeerState,
}

#[derive(Debug)]
pub struct LaunchTransaction {
    pub client_id: String,
    pub app_id: AppId,
    pub key_id: u32,
    pub event: Option<SessionEvent>,
    pub video_prepare_error: Option<String>,
}

impl MoonlightLaunchBroker {
    /// Bind per-launch sockets to this concrete, client-reachable local address.
    /// The advertised URL never trusts request headers or the caller's query.
    pub fn new(local_ip: IpAddr) -> io::Result<Self> {
        if local_ip.is_unspecified() || local_ip.is_multicast() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "RTSP requires a concrete unicast address"));
        }
        Ok(Self { local_ip, state: Mutex::new(BrokerState::default()), video_source: None, headless_encoder: None, video_encoder: H264Backend::default(), audio_source: None, input: None, stopping: AtomicBool::new(false) })
    }

    /// Opt in for one desktop app and a node already authorized by the local UI.
    /// The caller must drive RTSP/ENet/UDP polls and run ready video on a media thread.
    pub fn with_video_encoder(mut self, encoder: H264Backend) -> Self {
        self.video_encoder = encoder;
        self
    }

    pub fn with_authorized_pipewire(mut self, desktop_app: AppId, node_id: u32) -> io::Result<Self> {
        if self.headless_encoder.is_some() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "headless encoded source is already configured"));
        }
        if node_id == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "authorized PipeWire node ID must be nonzero"));
        }
        self.video_source = Some(Box::new(move |app, profile| {
            if app != desktop_app {
                return Err(Box::new(io::Error::new(io::ErrorKind::NotFound, "app has no authorized desktop source")));
            }
            let source = PipeWireCapture::spawn(CaptureConfig {
                node_id, width: profile.width, height: profile.height, frames_per_second: profile.frames_per_second,
            })?;
            Ok(Box::new(source))
        }));
        Ok(self)
    }

    /// Opt into encoded frames from one explicitly authorized headless source.
    /// This does not replace or relax the consent-bound desktop capture path.
    pub fn with_headless_encoder(
        mut self, app: AppId, input: GstInput, encoder: GstEncoder,
    ) -> io::Result<Self> {
        input.validate()?;
        if self.video_source.is_some() || self.headless_encoder.is_some() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "select one headless video source"));
        }
        self.headless_encoder = Some((app, input, encoder));
        Ok(self)
    }

    fn prepare_stock_video(&self, app: AppId, profile: &MoonlightStreamProfile) -> Result<PreparedVideoLane, RuntimeError> {
        if let Some((allowed, input, encoder)) = &self.headless_encoder {
            if app != *allowed {
                return Err(io::Error::new(io::ErrorKind::NotFound, "app has no authorized headless source").into());
            }
            return PreparedEncodedStockVideo::prepare(input, profile, *encoder).map(PreparedVideoLane::Encoded);
        }
        let factory = self.video_source.as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no video source configured"))?;
        PreparedStockVideo::prepare(factory(app, profile)?, profile, self.video_encoder).map(PreparedVideoLane::Raw)
    }

    /// The supplied PipeWire remote is an existing portal grant, not a node ID
    /// lookup. A connected remote is single-use; obtain a new grant to retry.
    #[cfg(target_os = "linux")]
    pub fn with_portal_pipewire_remote(
        self, desktop_app: AppId, node_id: u32, remote: std::os::fd::OwnedFd,
    ) -> io::Result<Self> {
        if node_id == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "portal PipeWire node must be nonzero"));
        }
        let remote = Mutex::new(Some(remote));
        self.with_portal_remote_provider(desktop_app, node_id, move || {
            remote.lock().map_err(|_| io::Error::other("portal grant unavailable"))?.take()
                .ok_or_else(|| io::Error::other("portal remote already used; acquire a fresh grant"))
        })
    }

    /// A local desktop portal session may open a fresh restricted remote for
    /// each launch. This callback must never fall back to the default remote.
    #[cfg(target_os = "linux")]
    pub fn with_portal_remote_provider(
        mut self, desktop_app: AppId, node_id: u32,
        open_remote: impl Fn() -> io::Result<std::os::fd::OwnedFd> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        if self.headless_encoder.is_some() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "headless encoded source is already configured"));
        }
        if node_id == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "portal PipeWire node must be nonzero"));
        }
        self.video_source = Some(Box::new(move |app, profile| {
            if app != desktop_app {
                return Err(Box::new(io::Error::new(io::ErrorKind::NotFound, "app has no portal grant")));
            }
            let remote = open_remote()?;
            let source = PipeWireCapture::spawn_with_portal_remote(CaptureConfig {
                node_id, width: profile.width, height: profile.height, frames_per_second: profile.frames_per_second,
            }, remote)?;
            Ok(Box::new(source))
        }));
        Ok(self)
    }

    /// Audio is independent of screen sharing permission. An owner must name a
    /// concrete Pulse/PipeWire source; default aliases are intentionally rejected.
    #[cfg(target_os = "linux")]
    pub fn with_pulse_audio(mut self, source: String) -> io::Result<Self> {
        if source.is_empty() || source.starts_with('-') || source.eq_ignore_ascii_case("default")
            || source.starts_with('@') || source.chars().any(char::is_control)
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "choose an explicit named Pulse audio source"));
        }
        self.audio_source = Some(Box::new(move |profile| {
            let mut capture = crate::moonlight_audio::PulsePcm::open(&source, profile)?;
            let primed = capture.next_pcm()?;
            let encoder = StockAudioEncoder::new(profile).map_err(io::Error::other)?;
            Ok(PreparedAudio {
                source: Box::new(move || capture.next_pcm()), primed, encoder,
                period: Duration::from_millis(profile.duration_ms()),
            })
        }));
        Ok(self)
    }

    /// Attach only a backend tied to a current locally approved RemoteDesktop grant.
    /// A broker without this capability never forwards desktop input.
    pub fn with_approved_desktop_input(mut self, backend: impl ApprovedDesktopInput) -> io::Result<Self> {
        self.input = Some(InputDispatcher::start(backend)?);
        Ok(self)
    }

    pub fn active_app(&self) -> Option<AppId> {
        let state = self.state.lock().ok()?;
        state.launches.iter().find_map(|slot| {
            (slot.lifecycle.running.load(Ordering::Acquire) && !slot.lifecycle.stopped.load(Ordering::Acquire))
                .then_some(slot.app_id)
        })
    }

    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        if let Ok(mut state) = self.state.lock() {
            for slot in state.launches.drain(..) {
                slot.close_listener();
            }
        }
        if let Some(input) = &self.input { input.shutdown(); }
    }

    pub(crate) fn launch(
        &self, mut request: HttpRequest, client: PairedClient, peer: SocketAddr, discovery: &MoonlightDiscovery,
    ) -> HttpResponse {
        let fields = request.query_parameters();
        let _raw_query = request.query.take().map(zeroize::Zeroizing::new);
        let Ok(mut fields) = fields else {
            return launch_failure(HttpStatus::BadRequest, 400);
        };
        let Some(app_id) = fields.iter().find(|(name, _)| name == "appid")
            .and_then(|(_, value)| value.parse::<i32>().ok()).and_then(AppId::new) else {
            return launch_failure(HttpStatus::BadRequest, 400);
        };
        if !discovery.contains_app(app_id) {
            return launch_failure(HttpStatus::NotFound, 404);
        }
        let Some(key_id) = fields.iter().find(|(name, _)| name == "rikeyid")
            .and_then(|(_, value)| value.parse::<i32>().ok()).map(|id| id as u32) else {
            return launch_failure(HttpStatus::BadRequest, 400);
        };
        let Some(index) = fields.iter().position(|(name, _)| name == "rikey") else {
            return launch_failure(HttpStatus::BadRequest, 400);
        };
        let key = zeroize::Zeroizing::new(std::mem::take(&mut fields[index].1));
        let Ok(crypto) = MoonlightLaunchCrypto::from_rikey_hex(&key) else {
            return launch_failure(HttpStatus::BadRequest, 400);
        };
        let key_hash = crypto.fingerprint();
        let control_receiver = crypto.control_receiver();
        let Ok(Some(cipher)) = crypto.establish(true, false).map(|ciphers| ciphers.rtsp) else {
            return launch_failure(HttpStatus::InternalServerError, 500);
        };

        let Ok(mut state) = self.state.lock() else {
            return launch_failure(HttpStatus::InternalServerError, 500);
        };
        let now = Instant::now();
        if self.stopping.load(Ordering::Acquire) {
            return launch_failure(HttpStatus::ServiceUnavailable, 503);
        }
        state.reap(now);
        if state.used_keys.contains(&key_hash) {
            return launch_failure(HttpStatus::BadRequest, 400);
        }
        if state.launches.len() >= MAX_LAUNCHES || state.launches.iter().any(|slot| slot.client_id == client.client_id()) {
            return launch_failure(HttpStatus::TooManyRequests, 429);
        }
        if state.used_keys.len() >= MAX_USED_KEYS {
            return launch_failure(HttpStatus::ServiceUnavailable, 503);
        }
        let Ok(listener) = TcpListener::bind(SocketAddr::new(self.local_ip, 0)) else {
            return launch_failure(HttpStatus::ServiceUnavailable, 503);
        };
        if listener.set_nonblocking(true).is_err() {
            return launch_failure(HttpStatus::ServiceUnavailable, 503);
        }
        let Ok(address) = listener.local_addr() else {
            return launch_failure(HttpStatus::ServiceUnavailable, 503);
        };

        let Ok(media) = LaunchMedia::bind(self.local_ip, control_receiver) else {
            return launch_failure(HttpStatus::ServiceUnavailable, 503);
        };
        let ping_token = String::from_utf8(media.ping_token.to_vec()).expect("alphanumeric ping token");
        let connect_token = media.control.connect_token();
        let client_id = client.client_id().to_owned();
        let expires = Instant::now() + LAUNCH_LIFETIME;
        let session_id = format!("{:032x}", rand::random::<u128>());
        let lifecycle = Arc::new(PlaybackLease::default());
        state.used_keys.insert(key_hash);
        state.launches.push(Slot {
            client_id: client_id.clone(),
            app_id,
            expires,
            state: Arc::new(Mutex::new(Launch {
                client_id, app_id, key_id, expected_peer: normalize(peer.ip()), listener: Some(listener), cipher,
                session: MoonlightRtspSession::for_stock_client(session_id, media.ports(), ping_token, connect_token, self.audio_source.is_some()),
                media, prepared_video: None, prepared_audio: None, play_acknowledged: false, control_authenticated: false,
                lifecycle: lifecycle.clone(), expires,
            })),
            lifecycle,
        });
        HttpResponse::xml(HttpStatus::Ok, format!(
            "<root status_code=\"200\"><gamesession>1</gamesession><sessionUrl0>rtspenc://{address}</sessionUrl0></root>"
        ).into_bytes())
    }

    /// Nonblocking while idle. For a matching peer, serve exactly one encrypted
    /// transaction with a hard I/O deadline and retain session state for the next.
    /// Call from a control worker rather than an async media thread.
    pub fn poll_rtsp(&self) -> Result<Option<LaunchTransaction>, RtspConnectionError> {
        for slot in self.active_launches()? {
            let mut launch = match slot.try_lock() {
                Ok(launch) => launch,
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Poisoned(_)) => return Err(lock_error()),
            };
            if !launch.lifecycle.live(Instant::now(), launch.expires) || launch.session.state() == SessionState::Closed {
                continue;
            }
            let Some(listener) = &launch.listener else { continue; };
            let (mut stream, peer) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => continue,
                Err(error) => return Err(RtspConnectionError::Io(error)),
            };
            if normalize(peer.ip()) != launch.expected_peer {
                continue;
            }
            stream.set_nonblocking(false).map_err(RtspConnectionError::Io)?;
            let timeout = if launch.lifecycle.running.load(Ordering::Acquire) {
                TRANSACTION_TIMEOUT
            } else {
                launch.expires.saturating_duration_since(Instant::now()).min(TRANSACTION_TIMEOUT)
            };
            let Launch { ref mut session, ref mut cipher, .. } = *launch;
            let event = serve_encrypted_rtsp_transaction(&mut stream, session, cipher, timeout)?;
            let mut video_prepare_error = None;
            if matches!(event, Some(SessionEvent::Announced)) {
                if self.video_source.is_some() || self.headless_encoder.is_some() {
                    let profile = launch.session.stream_profile().expect("ANNOUNCE validates profile");
                    match self.prepare_stock_video(launch.app_id, profile) {
                        Ok(prepared) => {
                            let audio = self.audio_source.as_ref().map(|factory| {
                                let profile = launch.session.stock_audio_profile()
                                    .map_err(|reason| io::Error::new(io::ErrorKind::InvalidInput, reason))?;
                                factory(profile)
                            }).transpose();
                            match audio {
                                Ok(audio) => {
                                    launch.prepared_video = Some(prepared);
                                    launch.prepared_audio = audio;
                                    launch.session.mark_stock_video_prepared();
                                }
                                Err(error) => video_prepare_error = Some(format!("audio preparation: {error}")),
                            }
                        }
                        Err(error) => video_prepare_error = Some(error.to_string()),
                    }
                }
            }
            if matches!(event, Some(SessionEvent::PlaybackStarted)) {
                // The RTSP adapter returns only after writing and closing the
                // PLAY response. Control and the destination may arrive later.
                launch.play_acknowledged = true;
            }
            let info = LaunchTransaction {
                client_id: launch.client_id.clone(), app_id: launch.app_id,
                key_id: launch.key_id, event, video_prepare_error,
            };
            let closed = launch.session.state() == SessionState::Closed;
            if closed {
                launch.lifecycle.stopped.store(true, Ordering::Release);
                launch.listener.take();
            }
            drop(launch);
            if closed {
                self.state.lock().map_err(|_| lock_error())?.launches
                    .retain(|candidate| !Arc::ptr_eq(&slot, &candidate.state));
            }
            return Ok(Some(info));
        }
        Ok(None)
    }

    /// Locate stock Moonlight's real audio/video source ports from the initial
    /// per-launch ping. A reported peer is pinned for that track until expiry.
    /// Control-channel association is a separate ENet handshake.
    pub fn poll_media_peers(&self) -> Result<Vec<MediaPeer>, RtspConnectionError> {
        let mut peers = Vec::new();
        for slot in self.active_launches()? {
            let mut launch = match slot.try_lock() {
                Ok(launch) => launch,
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Poisoned(_)) => return Err(lock_error()),
            };
            if !launch.lifecycle.live(Instant::now(), launch.expires) || launch.session.state() == SessionState::Closed {
                continue;
            }
            let expected = launch.expected_peer;
            for track in [MediaTrack::Video, MediaTrack::Audio] {
                if !launch.session.stock_track_is_configured(track) { continue; }
                if let Some(address) = launch.media.poll_track(track, expected).map_err(RtspConnectionError::Io)? {
                    peers.push(MediaPeer { client_id: launch.client_id.clone(), app_id: launch.app_id, track, address });
                }
            }
        }
        Ok(peers)
    }

    /// Service the reserved ENet sockets. Only admitted peers are reported to
    /// the caller; this API does not dispatch Moonlight control or input payloads.
    pub fn poll_control_peers(&self) -> Result<Vec<ControlPeer>, RtspConnectionError> {
        let mut peers = Vec::new();
        for slot in self.active_launches()? {
            let mut launch = match slot.try_lock() {
                Ok(launch) => launch,
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Poisoned(_)) => return Err(lock_error()),
            };
            if !launch.lifecycle.live(Instant::now(), launch.expires) || launch.session.state() == SessionState::Closed
                || !launch.session.stock_control_v2_ready()
            {
                continue;
            }
            let expected = launch.expected_peer;
            let event = launch.media.control.poll(expected).map_err(RtspConnectionError::Io)?;
            let (address, state) = match event {
                Some(EndpointEvent::Admitted(address)) => (address, ControlPeerState::Connected),
                Some(EndpointEvent::StartupAuthenticated(address)) => {
                    launch.control_authenticated = true;
                    (address, ControlPeerState::StartupAuthenticated)
                }
                Some(EndpointEvent::Disconnected(address)) => {
                    launch.lifecycle.stopped.store(true, Ordering::Release);
                    (address, ControlPeerState::Disconnected)
                }
                Some(EndpointEvent::KeyframeRequested) => {
                    if launch.control_authenticated && launch.play_acknowledged
                        && launch.lifecycle.running.load(Ordering::Acquire)
                    {
                        // One outstanding request per playback, independent of ENet backlog.
                        launch.lifecycle.keyframe_requested.store(true, Ordering::Release);
                    }
                    continue;
                }
                Some(EndpointEvent::Input(event)) => {
                    if launch.control_authenticated && launch.play_acknowledged {
                        if let Some(input) = &self.input {
                            input.offer(&launch.lifecycle, event);
                        }
                    }
                    continue;
                }
                Some(EndpointEvent::Rejected) | None => continue,
            };
            peers.push(ControlPeer { client_id: launch.client_id.clone(), app_id: launch.app_id, address, state });
        }
        Ok(peers)
    }

    /// Claim one ready video launch. Success requires acknowledged PLAY,
    /// verified encrypted startup, and the observed video ping endpoint; no
    /// packet can leave before those gates. The reservation transfers once.
    pub fn take_ready_video(&self) -> Result<Option<StockVideoSession>, RuntimeError> {
        for slot in self.active_launches()? {
            let mut launch = match slot.try_lock() {
                Ok(launch) => launch,
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Poisoned(_)) => return Err(Box::new(lock_error())),
            };
            if !launch.lifecycle.live(Instant::now(), launch.expires) || !launch.play_acknowledged
                || !launch.control_authenticated
            {
                continue;
            }
            let (Some(peer), Some(_), Some(_)) = (launch.media.video_peer, &launch.prepared_video, &launch.media.video) else { continue; };
            let prepared = launch.prepared_video.take().expect("checked preparation");
            let reservation = launch.media.video.take().expect("checked reservation");
            let worker = match prepared.attach(reservation, peer) {
                Ok(worker) => worker,
                Err(error) => {
                    launch.lifecycle.stopped.store(true, Ordering::Release);
                    return Err(error);
                }
            };
            launch.lifecycle.running.store(true, Ordering::Release);
            return Ok(Some(StockVideoSession {
                client_id: launch.client_id.clone(),
                app_id: launch.app_id,
                worker, lifecycle: launch.lifecycle.clone(), next_recovery: None,
            }));
        }
        Ok(None)
    }

    /// Hand the already prepared audio source its exact advertised socket
    /// after authenticated PLAY/control and the valid audio ping. Video-only
    /// hosts never return an audio session.
    pub fn take_ready_audio(&self) -> Result<Option<StockAudioSession>, RuntimeError> {
        for slot in self.active_launches()? {
            let mut launch = match slot.try_lock() {
                Ok(launch) => launch,
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Poisoned(_)) => return Err(Box::new(lock_error())),
            };
            if !launch.lifecycle.live(Instant::now(), launch.expires) || !launch.play_acknowledged
                || !launch.control_authenticated
            { continue; }
            let (Some(peer), Some(_), Some(_)) = (launch.media.audio_peer, &launch.prepared_audio, &launch.media.audio) else { continue; };
            let prepared = launch.prepared_audio.take().expect("checked audio preparation");
            let reserved = launch.media.audio.take().expect("checked audio socket");
            let sender = match StockAudioSender::from_reserved(prepared.encoder, reserved, peer) {
                Ok(sender) => sender,
                Err(error) => {
                    launch.lifecycle.stopped.store(true, Ordering::Release);
                    return Err(Box::new(error));
                }
            };
            return Ok(Some(StockAudioSession {
                source: prepared.source, primed: Some(prepared.primed), sender, period: prepared.period,
                next_frame: Instant::now(), lifecycle: launch.lifecycle.clone(),
            }));
        }
        Ok(None)
    }

    fn active_launches(&self) -> Result<Vec<Arc<Mutex<Launch>>>, RtspConnectionError> {
        let mut state = self.state.lock().map_err(|_| lock_error())?;
        let now = Instant::now();
        state.reap(now);
        Ok(state.launches.iter().map(|slot| slot.state.clone()).collect())
    }
}

fn normalize(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        IpAddr::V4(_) => ip,
    }
}

fn launch_failure(status: HttpStatus, code: u16) -> HttpResponse {
    HttpResponse::xml(status, format!("<root status_code=\"{code}\"><gamesession>0</gamesession></root>").into_bytes())
}

fn lock_error() -> RtspConnectionError {
    RtspConnectionError::Io(io::Error::other("Moonlight launch broker state unavailable"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::{Read, Write}, net::TcpStream, thread};

    use rustls::{
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName},
        ClientConfig, ClientConnection, StreamOwned,
    };

    use crate::{
        moonlight_control_v2::tests::stock_control_record,
        moonlight_discovery::DiscoveryApp,
        moonlight_pairing_store::MoonlightPairingStore,
        rtsp_connection::tests::{client_encrypted_record, decrypt_host_record},
        tls_http::{tests::TestServerCertVerifier, PairedTlsHttpListener},
    };

    fn header<'a>(response: &'a str, name: &str) -> &'a str {
        response.lines().find_map(|line| line.strip_prefix(name)).unwrap()
    }

    fn port(response: &str) -> u16 {
        header(response, "Transport: server_port=").split_once('-').unwrap().0.parse().unwrap()
    }

    #[test]
    fn paired_launch_negotiates_stock_rtsp_without_claiming_unattached_playback() {
        exercise_stock_launch(false, None, H264Backend::Software);
    }

    #[test]
    fn attached_stock_launch_delivers_ffmpeg_h264_from_the_advertised_udp_socket() {
        exercise_stock_launch(true, None, H264Backend::Software);
    }

    #[test]
    fn pinned_stock_moonlight_client_receives_actual_h264_and_opus() {
        let Some(binary) = std::env::var_os("APHELION_STOCK_CLIENT") else { return; };
        exercise_stock_launch(true, Some(std::path::Path::new(&binary)), H264Backend::Software);
    }

    #[test]
    fn unavailable_nvenc_rejects_play_without_software_fallback() {
        if std::env::var_os("APHELION_EXPECT_NO_NVENC").is_none() { return; }
        exercise_stock_launch(true, None, H264Backend::Nvenc);
    }

    fn exercise_stock_launch(attach_video: bool, stock_binary: Option<&std::path::Path>, backend: H264Backend) {
        const SERVER_CERT: &[u8] = include_bytes!("../tests/fixtures/server-cert.der");
        const SERVER_KEY: &[u8] = include_bytes!("../tests/fixtures/server-key.der");
        const CLIENT_CERT: &[u8] = include_bytes!("../tests/fixtures/client-cert.der");
        const CLIENT_KEY: &[u8] = include_bytes!("../tests/fixtures/client-key.der");
        const KEY: [u8; 16] = [0x31; 16];

        struct TestDir(std::path::PathBuf);
        impl Drop for TestDir {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
        }
        let root = TestDir(std::env::temp_dir().join(format!("aphelion-launch-{:032x}", rand::random::<u128>())));
        let store = MoonlightPairingStore::open(&root.0).unwrap();
        store.authorize_client(&PairedClient {
            client_id: "verified-phone".into(),
            client_name: "Moonlight".into(),
            certificate_der: CLIENT_CERT.to_vec(),
        }).unwrap();
        let paired = Arc::new(PairedTlsHttpListener::bind("127.0.0.1:0", SERVER_CERT, SERVER_KEY, store).unwrap());
        let app_id = AppId::new(4).unwrap();
        let discovery = Arc::new(MoonlightDiscovery::new(17, "Aphelion".into(), vec![
            DiscoveryApp { id: app_id, title: "Desktop".into() },
        ]).unwrap());
        let mut broker = MoonlightLaunchBroker::new("127.0.0.1".parse().unwrap()).unwrap().with_video_encoder(backend);
        let (input_tx, input_rx) = std::sync::mpsc::channel();
        if attach_video {
            struct LocalSink(std::sync::mpsc::Sender<(u16, bool)>);
            impl ApprovedDesktopInput for LocalSink {
                fn key(&mut self, code: u16, pressed: bool) -> io::Result<()> {
                    self.0.send((code, pressed)).map_err(io::Error::other)
                }
                fn button(&mut self, _: u16, _: bool) -> io::Result<()> { Ok(()) }
                fn motion(&mut self, _: i16, _: i16) -> io::Result<()> { Ok(()) }
            }
            broker = broker.with_approved_desktop_input(LocalSink(input_tx)).unwrap();
            broker.video_source = Some(Box::new(|_, profile| {
                struct FixtureFrames(u32, u32, u8, bool);
                impl FrameSource for FixtureFrames {
                    fn next_frame(&mut self) -> Result<crate::capture::CapturedFrame, crate::capture::CaptureError> {
                        std::thread::sleep(Duration::from_millis(16));
                        self.2 = self.2.wrapping_add(9);
                        Ok(crate::capture::CapturedFrame {
                            width: self.0, height: self.1, received_at: Instant::now(),
                            bgra: if self.3 {
                                // Media fixture only: force several packets so withholding
                                // all but the first cannot accidentally deliver a whole frame.
                                (0..self.0 * self.1).flat_map(|i| {
                                    let value = i.wrapping_mul(2_654_435_761).rotate_left(i % 11)
                                        ^ u32::from(self.2).wrapping_mul(32_749);
                                    let [b, g, r, _] = value.to_le_bytes();
                                    [b, g, r, 255]
                                }).collect::<Vec<_>>().into()
                            } else { vec![self.2; self.0 as usize * self.1 as usize * 4].into() },
                        })
                    }
                }
                Ok(Box::new(FixtureFrames(profile.width, profile.height, 0,
                    std::env::var_os("APHELION_TEST_STAGGER_SLICES").is_some())))
            }));
            broker.audio_source = Some(Box::new(|profile| {
                let pcm = move || Ok::<_, io::Error>((0..profile.samples())
                    .map(|i| (((i as f32) * 0.035).sin() * 4200.0) as i16).collect::<Vec<_>>());
                let primed = pcm()?;
                Ok(PreparedAudio {
                    source: Box::new(pcm),
                    primed,
                    encoder: StockAudioEncoder::new(profile).map_err(io::Error::other)?,
                    period: Duration::from_millis(profile.duration_ms()),
                })
            }));
        }
        let broker = Arc::new(broker);
        let tls_config = Arc::new(ClientConfig::builder().dangerous().with_custom_certificate_verifier(
            Arc::new(TestServerCertVerifier(CertificateDer::from(SERVER_CERT.to_vec()))),
        ).with_client_auth_cert(
            vec![CertificateDer::from(CLIENT_CERT.to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(CLIENT_KEY.to_vec())),
        ).unwrap());

        let launch = |app| {
            let addr = paired.local_addr().unwrap();
            let (server, discovery, broker) = (paired.clone(), discovery.clone(), broker.clone());
            let task = thread::spawn(move || discovery.serve_with_launch_once(&server, &broker, || None).unwrap());
            let socket = TcpStream::connect(addr).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let conn = ClientConnection::new(tls_config.clone(), ServerName::try_from("localhost").unwrap()).unwrap();
            let mut client = StreamOwned::new(conn, socket);
            write!(client, "GET /launch?appid={app}&rikey={}&rikeyid=-2&uniqueid=untrusted HTTP/1.1\r\nHost: ignored.invalid\r\n\r\n", "31".repeat(16)).unwrap();
            let mut reply = String::new();
            client.read_to_string(&mut reply).unwrap();
            task.join().unwrap();
            reply
        };
        assert!(launch(99).contains("<gamesession>0</gamesession>"));
        assert!(broker.state.lock().unwrap().launches.is_empty());
        let reply = launch(4);
        assert!(reply.contains("<gamesession>1</gamesession>"));
        let (_, url) = reply.split_once("<sessionUrl0>rtspenc://").unwrap();
        let (address, _) = url.split_once("</sessionUrl0>").unwrap();
        let address: SocketAddr = address.parse().unwrap();
        assert_eq!(address.ip(), "127.0.0.1".parse::<IpAddr>().unwrap());
        assert!(launch(4).contains("<gamesession>0</gamesession>"));

        if let Some(binary) = stock_binary {
            run_stock_client(&broker, binary, address, &root.0.join("stock.h264"));
            return;
        }

        let slot = broker.state.lock().unwrap().launches[0].state.clone();
        slot.lock().unwrap().expected_peer = "127.0.0.2".parse().unwrap();
        let foreign = TcpStream::connect(address).unwrap();
        assert!(broker.poll_rtsp().unwrap().is_none());
        drop(foreign);
        slot.lock().unwrap().expected_peer = address.ip();

        let transact = |sequence, method: &str, target: &str, headers: &str, body: &str| {
            let mut client = TcpStream::connect(address).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let request = format!(
                "{method} {target} RTSP/1.0\r\nCSeq: {sequence}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
                body.len(),
            );
            client.write_all(&client_encrypted_record(&KEY, sequence, request.as_bytes())).unwrap();
            let transaction = broker.poll_rtsp().unwrap().expect("queued encrypted request");
            assert_eq!(transaction.client_id, "verified-phone");
            assert_eq!(transaction.app_id, app_id);
            assert_eq!(transaction.key_id, u32::MAX - 1);
            if backend == H264Backend::Nvenc && sequence == 7 {
                assert!(transaction.video_prepare_error.as_deref().is_some_and(|error| error.contains("FFmpeg")),
                    "missing actual encoder failure: {:?}", transaction.video_prepare_error);
            } else {
                assert!(transaction.video_prepare_error.is_none(), "{:?}", transaction.video_prepare_error);
            }
            let mut wire = Vec::new();
            client.read_to_end(&mut wire).unwrap();
            assert_eq!(u32::from_be_bytes(wire[4..8].try_into().unwrap()), sequence);
            let plaintext = String::from_utf8(decrypt_host_record(&KEY, &wire)).unwrap();
            assert!(plaintext.lines().any(|line| line == format!("CSeq: {sequence}")));
            (plaintext, transaction.event)
        };
        assert!(transact(1, "OPTIONS", "*", "", "").0.contains("DESCRIBE"));
        let describe = transact(2, "DESCRIBE", "*", "", "").0;
        assert!(describe.starts_with("RTSP/1.0 200 OK"));
        assert!(describe.contains("a=rtpmap:96 H264/90000"));
        assert!(describe.contains("a=x-ss-general.encryptionSupported:1"));
        assert!(describe.contains("a=x-ss-general.encryptionRequested:1"));
        assert_eq!(describe.contains("a=rtpmap:97 opus/48000/2"), attach_video);

        let transport = "Transport: unicast;X-GS-ClientPort=50000-50001\r\n";
        let (audio, event) = transact(3, "SETUP", "streamid=audio/0/0", transport, "");
        assert_eq!(event, Some(SessionEvent::TrackConfigured(MediaTrack::Audio)));
        assert!(audio.starts_with("RTSP/1.0 200 OK"));
        let session = header(&audio, "Session: ");
        let setup_headers = format!("Session: {session}\r\n{transport}");
        let (video, event) = transact(4, "SETUP", "streamid=video/0/0", &setup_headers, "");
        assert_eq!(event, Some(SessionEvent::TrackConfigured(MediaTrack::Video)));
        let control = transact(5, "SETUP", "streamid=control/13/0", &setup_headers, "").0;
        assert!(control.starts_with("RTSP/1.0 200 OK"));
        let audio_port = port(&audio);
        let video_port = port(&video);
        let control_port = port(&control);
        let connect_data = header(&control, "X-SS-Connect-Data: ").parse::<u32>().unwrap();
        assert_ne!(connect_data, 0);
        assert!(audio_port != video_port && audio_port != control_port && video_port != control_port);
        for p in [audio_port, video_port, control_port] {
            assert!(std::net::UdpSocket::bind((address.ip(), p)).is_err());
            assert!(std::net::UdpSocket::bind((address.ip(), p + 1)).is_err());
        }
        assert!(!video.contains("client_port"));

        let sdp = "v=0\r\na=x-nv-video[0].clientViewportWd:64\r\na=x-nv-video[0].clientViewportHt:48\r\na=x-nv-video[0].maxFPS:60\r\na=x-nv-video[0].packetSize:1200\r\na=x-nv-vqos[0].bw.maximumBitrateKbps:30000\r\na=x-nv-vqos[0].bitStreamFormat:0\r\n";
        let session_header = format!("Session: {session}\r\n");
        let announce_headers = format!("{session_header}Content-Type: application/sdp\r\n");
        let (legacy, event) = transact(6, "ANNOUNCE", "*", &announce_headers, sdp);
        assert!(legacy.starts_with("RTSP/1.0 415 Unsupported Media Profile"));
        assert_eq!(event, None);
        let modern_sdp = format!("{sdp}a=x-ss-general.encryptionEnabled:1\r\n");
        let (announce, event) = transact(7, "ANNOUNCE", "*", &announce_headers, &modern_sdp);
        assert!(announce.starts_with("RTSP/1.0 200 OK"));
        assert_eq!(event, Some(SessionEvent::Announced));
        let (play, event) = transact(8, "PLAY", "/", &session_header, "");
        if backend == H264Backend::Nvenc {
            assert!(play.starts_with("RTSP/1.0 503 Media Pipeline Unavailable"));
            assert_eq!(event, None);
            assert!(broker.take_ready_video().unwrap().is_none());
            assert!(broker.take_ready_audio().unwrap().is_none());
            return;
        }
        if attach_video {
            assert!(play.starts_with("RTSP/1.0 200 OK"));
            assert_eq!(event, Some(SessionEvent::PlaybackStarted));
        } else {
            assert!(play.starts_with("RTSP/1.0 503 Media Pipeline Unavailable"));
            assert_eq!(event, None);
        }
        assert!(broker.take_ready_video().unwrap().is_none(), "PLAY alone cannot send");

        let control_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let control_source = control_socket.local_addr().unwrap();
        let mut control_client = rusty_enet::Host::new(control_socket, rusty_enet::HostSettings {
            peer_limit: 1, channel_limit: 0x30, ..rusty_enet::HostSettings::default()
        }).unwrap();
        control_client.connect(SocketAddr::new(address.ip(), control_port), 0x30, connect_data).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let control_peers = loop {
            let _ = control_client.service().unwrap();
            let peers = broker.poll_control_peers().unwrap();
            if !peers.is_empty() { break peers; }
            assert!(Instant::now() < deadline, "ENet did not associate with the paired launch");
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(control_peers.len(), 1);
        assert_eq!(control_peers[0].client_id, "verified-phone");
        assert_eq!(control_peers[0].app_id, app_id);
        assert_eq!(control_peers[0].address, control_source);
        assert_eq!(control_peers[0].state, ControlPeerState::Connected);

        let mut forged = stock_control_record(&KEY, u32::MAX, 0x0302, &[0, 0]);
        forged[8] ^= 1;
        let peer = control_client.connected_peers_mut().next().unwrap();
        peer.send(0, &rusty_enet::Packet::reliable(stock_control_record(&KEY, 0, 0x0307, &[0]))).unwrap();
        peer.send(0, &rusty_enet::Packet::reliable(forged)).unwrap();
        let discard_until = Instant::now() + Duration::from_millis(30);
        while Instant::now() < discard_until {
            let _ = control_client.service().unwrap();
            assert!(broker.poll_control_peers().unwrap().is_empty());
            thread::sleep(Duration::from_millis(1));
        }
        let peer = control_client.connected_peers_mut().next().unwrap();
        peer.send(0, &rusty_enet::Packet::reliable(stock_control_record(&KEY, 1, 0x0302, &[0, 0]))).unwrap();
        peer.send(1, &rusty_enet::Packet::reliable(stock_control_record(&KEY, 2, 0x0206, &[1]))).unwrap();
        peer.send(0, &rusty_enet::Packet::reliable(stock_control_record(&KEY, 3, 0x0307, &[0]))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let startup = loop {
            let _ = control_client.service().unwrap();
            let peers = broker.poll_control_peers().unwrap();
            if !peers.is_empty() { break peers; }
            assert!(Instant::now() < deadline, "encrypted startup did not reach authenticated state");
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(startup.len(), 1);
        assert_eq!(startup[0].state, ControlPeerState::StartupAuthenticated);
        assert_eq!(startup[0].client_id, "verified-phone");
        assert!(broker.take_ready_video().unwrap().is_none(), "startup without the ping cannot send");
        assert!(broker.take_ready_audio().unwrap().is_none(), "startup without the audio ping cannot send");
        let client_udp = (0..128).find_map(|_| {
            let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            (socket.local_addr().unwrap().port() % 2 == 1).then_some(socket)
        }).expect("an odd ephemeral client UDP port");
        client_udp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        client_udp.send_to(&[0; 20], (address.ip(), video_port)).unwrap();
        assert!(broker.poll_media_peers().unwrap().is_empty());
        let token = header(&video, "X-SS-Ping-Payload: ");
        let mut ping = token.as_bytes().to_vec();
        ping.extend_from_slice(&1_u32.to_be_bytes());
        client_udp.send_to(&ping, (address.ip(), video_port)).unwrap();
        let peers = broker.poll_media_peers().unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].address, client_udp.local_addr().unwrap());
        assert_eq!(peers[0].track, MediaTrack::Video);
        assert_eq!(peers[0].client_id, "verified-phone");
        client_udp.send_to(&ping, (address.ip(), video_port)).unwrap();
        assert!(broker.poll_media_peers().unwrap().is_empty());


        if attach_video {
            let mut video = broker.take_ready_video().unwrap().expect("verified stock video handoff");
            assert_eq!(video.client_id, "verified-phone");
            assert_eq!(video.app_id, app_id);
            assert!(broker.take_ready_video().unwrap().is_none(), "video reservation can only transfer once");
            assert_eq!(broker.active_app(), Some(app_id));

            let input = crate::moonlight_input::tests::stock_input(0x03, &[0, b'W', 0x80, 0, 0, 0]);
            control_client.connected_peers_mut().next().unwrap().send(
                crate::moonlight_input::KEYBOARD_CHANNEL,
                &rusty_enet::Packet::reliable(stock_control_record(&KEY, 4, 0x0206, &input)),
            ).unwrap();
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                assert!(Instant::now() < until, "the approved live input session did not receive the event");
                let _ = control_client.service().unwrap();
                let _ = broker.poll_control_peers().unwrap();
                if let Ok(event) = input_rx.try_recv() {
                    assert_eq!(event, (17, true));
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
            let sent = (0..10).find_map(|_| match video.pump_once().unwrap() {
                Some(PipelineStep::Sent { stats, .. }) => Some(stats),
                Some(PipelineStep::Buffered) => None,
                None => panic!("video worker stopped early"),
            }).expect("FFmpeg should encode and send at least one frame");
            let mut bytes = [0; 2048];
            let (len, sender) = client_udp.recv_from(&mut bytes).unwrap();
            assert_eq!(sender, SocketAddr::new(address.ip(), video_port));
            assert!(len > 32 && sent.packets > 0);
            assert_eq!(bytes[0] >> 6, 2, "RTP version");
            assert!(video.health().sent_frames > 0);
            let prior_sequence = u16::from_be_bytes(bytes[2..4].try_into().unwrap());
            let prior_timestamp = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
            for _ in 1..sent.packets { client_udp.recv_from(&mut bytes).unwrap(); }

            let deliver = |client: &mut rusty_enet::Host<std::net::UdpSocket>| {
                let until = Instant::now() + Duration::from_millis(40);
                while Instant::now() < until {
                    let _ = client.service().unwrap();
                    let _ = broker.poll_control_peers().unwrap();
                    thread::sleep(Duration::from_millis(1));
                }
            };
            let owner = control_client.connected_peers_mut().next().unwrap();
            owner.send(0, &rusty_enet::Packet::reliable(stock_control_record(&KEY, 5, 0x0302, &[0, 0]))).unwrap();
            let mut tampered = stock_control_record(&KEY, 6, 0x0302, &[0, 0]);
            tampered[8] ^= 1;
            owner.send(1, &rusty_enet::Packet::reliable(tampered)).unwrap();
            deliver(&mut control_client);
            assert!(!video.lifecycle.keyframe_requested.load(Ordering::Acquire));
            let owner = control_client.connected_peers_mut().next().unwrap();
            let idr = stock_control_record(&KEY, 7, 0x0302, &[0, 0]);
            owner.send(1, &rusty_enet::Packet::reliable(idr.clone())).unwrap();
            owner.send(1, &rusty_enet::Packet::reliable(stock_control_record(&KEY, 8, 0x0302, &[0, 0]))).unwrap();
            deliver(&mut control_client);
            assert!(video.lifecycle.keyframe_requested.load(Ordering::Acquire));
            assert!(matches!(video.pump_once().unwrap(), Some(PipelineStep::Sent { frame_index: 2, .. })));
            let (_, source) = client_udp.recv_from(&mut bytes).unwrap();
            assert_eq!(source.port(), video_port);
            assert_eq!(u16::from_be_bytes(bytes[2..4].try_into().unwrap()), prior_sequence.wrapping_add(sent.packets as u16));
            assert!(u32::from_be_bytes(bytes[4..8].try_into().unwrap()) > prior_timestamp);
            assert_eq!(bytes[35], 2, "recovery frame carries the short header's IDR type");
            assert!(!video.lifecycle.keyframe_requested.load(Ordering::Acquire));
            let deadline = video.next_recovery.unwrap();
            let owner = control_client.connected_peers_mut().next().unwrap();
            owner.send(1, &rusty_enet::Packet::reliable(idr)).unwrap();
            deliver(&mut control_client);
            assert!(!video.lifecycle.keyframe_requested.load(Ordering::Acquire), "replayed requests must not restart the encoder");
            let owner = control_client.connected_peers_mut().next().unwrap();
            owner.send(1, &rusty_enet::Packet::reliable(stock_control_record(&KEY, 9, 0x0302, &[0, 0]))).unwrap();
            deliver(&mut control_client);
            assert!(video.lifecycle.keyframe_requested.load(Ordering::Acquire));
            assert_eq!(video.next_recovery, Some(deadline));
            assert!(!video.recovery_due(deadline - Duration::from_nanos(1)));
            assert!(video.recovery_due(deadline));

            let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            receiver.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut ping = header(&audio, "X-SS-Ping-Payload: ").as_bytes().to_vec();
            ping.extend_from_slice(&1_u32.to_be_bytes());
            receiver.send_to(&ping, (address.ip(), audio_port)).unwrap();
            let peers = broker.poll_media_peers().unwrap();
            assert_eq!(peers.len(), 1);
            assert_eq!(peers[0].track, MediaTrack::Audio);
            let mut audio_worker = broker.take_ready_audio().unwrap().expect("configured audio handoff");
            assert!(broker.take_ready_audio().unwrap().is_none());
            assert_eq!(audio_worker.pump_once().unwrap(), Some(1));
            let mut datagram = [0; 512];
            let (n, peer) = receiver.recv_from(&mut datagram).unwrap();
            assert_eq!(peer, SocketAddr::new(address.ip(), audio_port));
            assert_eq!(&datagram[..2], &[0x80, 97]);
            let mut opus = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
            assert_eq!(opus.decode(&datagram[12..n], &mut [0; 480], false).unwrap(), 240);

            let (teardown, event) = transact(9, "TEARDOWN", "/", &session_header, "");
            assert!(teardown.starts_with("RTSP/1.0 200 OK"));
            assert_eq!(event, Some(SessionEvent::Teardown));
            assert_eq!(video.pump_once().unwrap(), None);
            assert_eq!(audio_worker.pump_once().unwrap(), None);
            assert_eq!(input_rx.recv_timeout(Duration::from_secs(3)).unwrap(), (17, false));
            assert_eq!(broker.active_app(), None);
            assert!(slot.lock().unwrap().listener.is_none(), "TEARDOWN closes the owned listener even while a slot reference exists");
            assert!(broker.state.lock().unwrap().launches.is_empty());
            drop(slot);
            assert!(launch(4).contains("<gamesession>0</gamesession>"));
            return;
        }
        assert!(broker.take_ready_video().unwrap().is_none(), "unattached broker never starts video");

        broker.state.lock().unwrap().launches[0].expires = Instant::now();
        assert!(broker.poll_rtsp().unwrap().is_none());
        assert!(slot.lock().unwrap().listener.is_none(), "expiry closes the owned listener, not just registry metadata");
        assert!(broker.state.lock().unwrap().launches.is_empty());
        drop(slot);
        assert!(launch(4).contains("<gamesession>0</gamesession>"));
    }

    /// Program drives the pinned official client. Control stays responsive
    /// while bounded real encoders operate on their own worker threads.
    fn run_stock_client(broker: &MoonlightLaunchBroker, binary: &std::path::Path,
                        address: SocketAddr, capture: &std::path::Path) {
        use std::process::{Child, Command, Stdio};
        struct ChildGuard(Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() { let _ = self.0.kill(); }
                let _ = self.0.wait();
            }
        }

        let recovery_capture = capture.with_extension("recovery.h264");
        let mut child = ChildGuard(Command::new(binary)
            .arg(format!("rtspenc://{address}")).arg(capture).arg(&recovery_capture)
            .stdout(Stdio::inherit()).stderr(Stdio::inherit()).spawn().unwrap());
        use crate::native_video_status::{NativeVideoWorker, VideoStatus};
        let mut video_task = None;
        let mut observations = Vec::new();
        let mut audio_task = None;
        let until = Instant::now() + Duration::from_secs(28);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() { break Some(status); }
            if Instant::now() >= until { break None; }
            if let Some(transaction) = broker.poll_rtsp().unwrap() {
                if let Some(error) = transaction.video_prepare_error { panic!("stock video preflight: {error}"); }
            }
            broker.poll_control_peers().unwrap();
            broker.poll_media_peers().unwrap();
            if video_task.is_none() {
                if let Some(video) = broker.take_ready_video().unwrap() {
                    video_task = Some(NativeVideoWorker::spawn(video).unwrap());
                }
            }
            if let Some(video) = video_task.as_mut() {
                if video.poll(|status| observations.push(status)) {
                    video_task.take().unwrap().finish().unwrap().unwrap();
                }
            }
            if audio_task.is_none() {
                if let Some(mut audio) = broker.take_ready_audio().unwrap() {
                    audio_task = Some(thread::spawn(move || -> io::Result<()> {
                        while audio.pump_once()?.is_some() {}
                        Ok(())
                    }));
                }
            }
            thread::sleep(Duration::from_millis(2));
        };
        broker.shutdown();
        assert!(status.is_some_and(|status| status.success()), "stock Moonlight did not complete: {status:?}");
        if let Some(video) = video_task {
            video.shutdown(|status| observations.push(status)).unwrap().unwrap();
        }
        let Some(VideoStatus::Started(first)) = observations.first().copied() else {
            panic!("sender did not observe the first live stock-client delivery");
        };
        let Some(VideoStatus::Stopped(last)) = observations.last().copied() else {
            panic!("sender did not observe stock-client video teardown");
        };
        assert_eq!(first.frames, 1);
        assert!(first.packets > 0 && first.bytes > 0);
        assert!(last.frames >= first.frames && last.packets >= first.packets && last.bytes >= first.bytes);
        assert_eq!(observations.iter().filter(|event| matches!(event, VideoStatus::Started(_))).count(), 1);
        assert_eq!(observations.iter().filter(|event| matches!(event, VideoStatus::Stopped(_))).count(), 1);
        audio_task.expect("live stock audio worker").join().unwrap().unwrap();
        for frame in [capture, recovery_capture.as_path()] {
            if std::env::var_os("APHELION_TEST_STAGGER_SLICES").is_some() {
                let h264 = std::fs::read(frame).unwrap();
                let slices = h264.windows(4).filter(|w| w[..3] == [0, 0, 1] && w[3] & 31 == 5).count();
                assert!(slices >= 4, "short receiver fixture did not deliver a four-slice IDR: {slices}");
                eprintln!("Client core delivered a complete, staggered {slices}-slice H.264 IDR");
            }
            let decoded = Command::new("ffmpeg").args(["-nostdin","-v","error","-xerror","-f","h264","-i"])
                .arg(frame).args(["-frames:v","1","-pix_fmt","gray","-f","rawvideo","pipe:1"])
                .output().unwrap();
            assert!(decoded.status.success(), "stock IDR did not decode: {}", String::from_utf8_lossy(&decoded.stderr));
            assert_eq!(decoded.stdout.len(), 640 * 360);
        }
        if let Some(path) = std::env::var_os("APHELION_STOCK_STATUS_RECORDS") {
            let records = observations.into_iter().map(|status| status.record(1)).collect::<Vec<_>>();
            std::fs::write(path, records.join("\n") + "\n").unwrap();
        }
    }

}
