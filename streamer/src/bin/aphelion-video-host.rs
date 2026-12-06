//! Opt-in Linux host for the experimental Aphelion video stack.
#[cfg(target_os = "linux")]
#[path = "aphelion_video_host/portal.rs"]
mod portal;
#[cfg(target_os = "linux")]
#[path = "aphelion_video_host/mdns.rs"]
mod mdns;
#[cfg(target_os = "linux")]
#[path = "aphelion_video_host/dmabuf_probe.rs"]
mod dmabuf_probe;
#[cfg(target_os = "linux")]
#[path = "aphelion_video_host/private_kde.rs"]
mod private_kde;

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("aphelion-video-host is available only on Linux");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
fn main() {
    if let Err(error) = linux::run() {
        eprintln!("aphelion-video-host: {error}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        collections::HashSet, error::Error, fs, io::{self, BufRead, Write},
        net::{IpAddr, SocketAddr}, os::fd::{FromRawFd, OwnedFd},
        path::Path, sync::{atomic::{AtomicBool, Ordering}, Arc},
        thread::{self, JoinHandle}, time::{Duration, Instant},
    };
    use aphelion_streamer::{
        encoder::H264Backend,
        gst_encoded_video::{GstEncoder, GstInput},
        moonlight_bootstrap::MoonlightBootstrapService,
        moonlight_discovery::{AppId, DiscoveryApp, MoonlightDiscovery},
        moonlight_launch_broker::{MoonlightLaunchBroker, StockAudioSession},
        moonlight_pairing_coordinator::MoonlightPairingCoordinator,
        moonlight_pairing_store::MoonlightPairingStore,
        native_video_status::{NativeVideoWorker, VideoStatus},
        tls_http::{server_tls_config, PairedTlsHttpListener, TlsHttpError},
    };
    use nix::fcntl::{fcntl, FcntlArg};
    use super::mdns::{Announcement, Scope};
    use rsa::{pkcs8::DecodePrivateKey, traits::PublicKeyParts, RsaPrivateKey};
    use sha2::{Digest, Sha256};
    use zeroize::Zeroizing;

    type ErrorBox = Box<dyn Error + Send + Sync>;
    const USAGE: &str = concat!(
        "aphelion-video-host init STATE_DIR CERT.der KEY.pkcs8.der\n",
        "aphelion-video-host probe-nvenc\n",
        "aphelion-video-host pair-phrase STATE_DIR\n",
        "aphelion-video-host probe-dmabuf-nvenc\n",
        "aphelion-video-host probe-kde-dmabuf-nvenc\n",
        "aphelion-video-host serve STATE_DIR BIND_IP HTTP_PORT HTTPS_PORT NODE_ID [INHERITED_PORTAL_FD] [--encoder=software|nvenc|gst-nvenc|gst-x264] [--phrase-pair]\n",
        "aphelion-video-host serve-kde STATE_DIR BIND_IP HTTP_PORT HTTPS_PORT --encoder=gst-nvenc|gst-x264 [--input] [--kde-audio] [--gpu-capture] [--phrase-pair]\n",
        "aphelion-video-host serve-xvfb STATE_DIR BIND_IP HTTP_PORT HTTPS_PORT X11_DISPLAY --encoder=gst-nvenc|gst-x264 [--phrase-pair]\n",
        "aphelion-video-host serve-portal STATE_DIR BIND_IP HTTP_PORT HTTPS_PORT [--audio-pulse SOURCE] [--input] [--encoder=nvenc] [--phrase-pair]\n",
        "Local stdin commands: approve APPROVAL_ID PIN, stop. EOF also stops the host.\n",
        "Discovery is off unless --mdns-interface=IFNAME selects the private IPv4 LAN for the bound listeners.\n",
        "Video is the default; audio requires a named source and input requires local portal consent."
    );
    const IDLE: Duration = Duration::from_millis(4);

    pub fn run() -> Result<(), ErrorBox> {
        let mut args: Vec<_> = std::env::args().skip(1).collect();
        let count = args.iter().filter(|arg| arg.as_str() == "--phrase-pair").count();
        if count > 1 || (count == 1 && !matches!(args.first().map(String::as_str), Some("serve" | "serve-xvfb" | "serve-kde" | "serve-portal"))) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "--phrase-pair is only valid once when serving").into());
        }
        let phrase_pairing = count == 1;
        if phrase_pairing { args.retain(|arg| arg != "--phrase-pair"); }
        let requested: Vec<_> = args.iter().filter_map(|arg| arg.strip_prefix("--encoder=")).collect();
        let (video_encoder, gst_encoder) = match requested.as_slice() {
            [] | ["software"] => (H264Backend::Software, None),
            ["nvenc"] => (H264Backend::Nvenc, None),
            ["gst-nvenc"] => (H264Backend::Software, Some(GstEncoder::Nvenc)),
            ["gst-x264"] => (H264Backend::Software, Some(GstEncoder::X264)),
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "choose one encoder: software, nvenc, gst-nvenc, or gst-x264").into()),
        };
        if gst_encoder.is_some() && !matches!(args.first().map(String::as_str), Some("serve" | "serve-xvfb" | "serve-kde")) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the encoded GStreamer path requires an explicitly provided headless node").into());
        }
        if !requested.is_empty() {
            if !matches!(args.first().map(String::as_str), Some("serve" | "serve-xvfb" | "serve-kde" | "serve-portal")) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "--encoder is only valid for serving").into());
            }
            args.retain(|arg| !arg.starts_with("--encoder="));
        }
        let interfaces: Vec<_> = args.iter().filter_map(|arg| arg.strip_prefix("--mdns-interface=")).collect();
        let mdns_interface = match interfaces.as_slice() {
            [] => None,
            [name] if !name.is_empty() && matches!(args.first().map(String::as_str), Some("serve" | "serve-portal")) => Some((*name).to_owned()),
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "select at most one --mdns-interface=IFNAME when serving").into()),
        };
        if mdns_interface.is_some() { args.retain(|arg| !arg.starts_with("--mdns-interface=")); }
        let input_count = args.iter().filter(|arg| arg.as_str() == "--input").count();
        if input_count > 1 || (input_count == 1 && !matches!(args.first().map(String::as_str), Some("serve-portal" | "serve-kde"))) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "--input requires the local serve-portal chooser or the isolated KDE launcher").into());
        }
        let input = input_count == 1;
        if input { args.retain(|arg| arg != "--input"); }
        let private_audio_count = args.iter().filter(|arg| arg.as_str() == "--kde-audio").count();
        if private_audio_count > 1 || (private_audio_count == 1 && args.first().map(String::as_str) != Some("serve-kde")) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "--kde-audio requires the isolated KDE launcher").into());
        }
        let private_audio = private_audio_count == 1;
        if private_audio { args.retain(|arg| arg != "--kde-audio"); }
        let gpu_capture_count = args.iter().filter(|arg| arg.as_str() == "--gpu-capture").count();
        let gpu_capture = gpu_capture_count == 1;
        if gpu_capture_count > 1 || (gpu_capture && (args.first().map(String::as_str) != Some("serve-kde")
            || !matches!(gst_encoder, Some(GstEncoder::Nvenc)))) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "--gpu-capture requires serve-kde with --encoder=gst-nvenc").into());
        }
        if gpu_capture { args.retain(|arg| arg != "--gpu-capture"); }
        let audio = if args.len() >= 2 && args[args.len() - 2] == "--audio-pulse" {
            if !matches!(args.first().map(String::as_str), Some("serve" | "serve-portal")) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "--audio-pulse is only valid for serving").into());
            }
            let source = args.pop().unwrap();
            args.pop();
            Some(source)
        } else { None };
        match args.as_slice() {
            [flag] if flag == "--help" || flag == "-h" => { println!("{USAGE}"); Ok(()) }
            [cmd] if cmd == "probe-nvenc" => {
                check_encoder(H264Backend::Nvenc)?;
                println!("NVENC produced an H.264 IDR at 128x128 and 30 FPS");
                Ok(())
            }
            [cmd] if cmd == "probe-dmabuf-nvenc" => probe_dmabuf_nvenc(),
            [cmd] if cmd == "probe-kde-dmabuf-nvenc" => probe_kde_dmabuf_nvenc(),
            [cmd, state] if cmd == "pair-phrase" => {
                let phrase = MoonlightPairingStore::open(state)?.headless_pair_phrase()?;
                println!("{}", phrase.as_str());
                Ok(())
            }
            [cmd, state, cert, key] if cmd == "init" => initialize(state.as_ref(), cert.as_ref(), key.as_ref()),
            [cmd, state, ip, http, https, node, tail @ ..] if cmd == "serve" && tail.len() <= 1 => {
                let ip = ip.parse()?;
                let discovery = mdns_interface.map(|name| Scope::new(name, ip)).transpose()?;
                if let Some(encoder) = gst_encoder {
                    if !tail.is_empty() {
                        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the encoded GStreamer path is not enabled for a portal source").into());
                    }
                    encoder.validate_plugins(&GstInput::PipeWire(node.parse()?))?;
                } else { check_encoder(video_encoder)?; }
                let remote = tail.first().map(|fd| inherited_portal_remote(fd)).transpose()?;
                let node = node.parse()?;
                serve(state.as_ref(), ip, http.parse()?, https.parse()?, stop_flag()?, audio, video_encoder, phrase_pairing, discovery,
                    move |broker, desktop| match (gst_encoder, remote) {
                        (Some(encoder), None) => broker.with_headless_encoder(desktop, GstInput::PipeWire(node), encoder),
                        (None, Some(remote)) => broker.with_portal_pipewire_remote(desktop, node, remote),
                        (None, None) => broker.with_authorized_pipewire(desktop, node),
                        (Some(_), Some(_)) => Err(io::Error::new(io::ErrorKind::InvalidInput, "one capture route is required")),
                    },
                )
            }
            [cmd, state, ip, http, https, display] if cmd == "serve-xvfb" => {
                let encoder = gst_encoder.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput,
                    "direct Xvfb requires --encoder=gst-nvenc or --encoder=gst-x264"))?;
                let source = GstInput::Xvfb(display.clone());
                encoder.validate_plugins(&source)?;
                serve(state.as_ref(), ip.parse()?, http.parse()?, https.parse()?, stop_flag()?,
                    None, video_encoder, phrase_pairing, None,
                    move |broker, desktop| broker.with_headless_encoder(desktop, source, encoder))
            }
            [cmd, state, ip, http, https] if cmd == "serve-kde" => {
                let encoder = gst_encoder.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput,
                    "private KDE requires --encoder=gst-nvenc or --encoder=gst-x264"))?;
                serve_kde(state.as_ref(), ip.parse()?, http.parse()?, https.parse()?, encoder, input, phrase_pairing, private_audio, gpu_capture)
            }
            [cmd, state, ip, http, https] if cmd == "serve-portal" => {
                let ip = ip.parse()?;
                let discovery = mdns_interface.map(|name| Scope::new(name, ip)).transpose()?;
                serve_portal(state.as_ref(), ip, http.parse()?, https.parse()?, audio, input, video_encoder, phrase_pairing, discovery)
            }
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE).into()),
        }
    }

    fn initialize(state: &Path, cert: &Path, key: &Path) -> Result<(), ErrorBox> {
        let store = MoonlightPairingStore::open(state)?;
        if store.load_server_identity()?.is_some() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "host identity already exists").into());
        }
        let cert = fs::read(cert)?;
        let key = Zeroizing::new(fs::read(key)?);
        let rsa = RsaPrivateKey::from_pkcs8_der(&key)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Moonlight pairing needs an RSA PKCS#8 key"))?;
        if !(2048..=4096).contains(&rsa.n().bits()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "pairing needs a 2048–4096-bit RSA key").into());
        }
        server_tls_config(&cert, &key)?;
        store.save_server_identity(&cert, &key)?;
        Ok(())
    }

    fn inherited_portal_remote(value: &str) -> Result<OwnedFd, ErrorBox> {
        let fd = value.parse::<i32>()?;
        if fd < 3 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "portal FD must be inherited on descriptor 3 or higher").into());
        }
        let copied = fcntl(fd, FcntlArg::F_DUPFD_CLOEXEC(3))?;
        // F_DUPFD_CLOEXEC returned a new descriptor owned by this process.
        let remote = unsafe { OwnedFd::from_raw_fd(copied) };
        // The descriptor was explicitly transferred to this executable. Do not
        // leak the original inheritable handle to the encoder or other children.
        nix::unistd::close(fd)?;
        Ok(remote)
    }

    fn stop_flag() -> Result<Arc<AtomicBool>, ErrorBox> {
        let stopping = Arc::new(AtomicBool::new(false));
        let signal = stopping.clone();
        ctrlc::set_handler(move || signal.store(true, Ordering::Release))?;
        Ok(stopping)
    }

    fn check_encoder(backend: H264Backend) -> Result<(), ErrorBox> {
        backend.verify_device().map_err(|error| io::Error::other(format!(
            "selected NVIDIA NVENC H.264 encoder is unavailable; check FFmpeg NVENC support and the NVIDIA driver: {error}"
        )).into())
    }

    fn probe_dmabuf_nvenc() -> Result<(), ErrorBox> {
        let stopping = stop_flag()?;
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        let grant = runtime.block_on(super::portal::Grant::authorize(stopping.clone()))
            .map_err(|e| io::Error::other(format!("desktop authorization failed: {e}")))?;
        let provider = grant.remote_provider(runtime.handle().clone());
        let result = provider().and_then(|remote| super::dmabuf_probe::run(grant.node(), remote, &stopping));
        runtime.block_on(grant.close());
        let evidence = result?;
        println!("Observed {} DMA-BUF imports, no reported CPU-copy fallback, and {} bytes of NVENC H.264 with IDR and delta output",
            evidence.imports, evidence.encoded_bytes);
        Ok(())
    }

    fn probe_kde_dmabuf_nvenc() -> Result<(), ErrorBox> {
        let stopping = stop_flag()?;
        let desktop = super::private_kde::PrivateKde::start(stopping.clone(), false)?;
        let evidence = super::dmabuf_probe::run_private(desktop.node, &stopping)?;
        println!("Private KDE: observed {} DMA-BUF imports and {} bytes of NVENC H.264; no CPU-copy fallback was reported",
            evidence.imports, evidence.encoded_bytes);
        Ok(())
    }

    fn private_kde_audio_source() -> io::Result<String> {
        use std::os::unix::fs::FileTypeExt;
        let root = std::env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| io::Error::other("private KDE runtime is missing"))?;
        let socket = Path::new(&root).join("pulse/native");
        let mut server = std::ffi::OsString::from("unix:");
        server.push(&socket);
        if std::env::var_os("PULSE_SERVER").as_deref() != Some(server.as_os_str())
            || !fs::symlink_metadata(&socket)?.file_type().is_socket()
        {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "private KDE audio must use its own PulseAudio socket"));
        }
        Ok(String::from("aphelion_kde.monitor"))
    }

    fn serve_kde(state: &Path, ip: IpAddr, http: u16, https: u16,
        encoder: GstEncoder, input: bool, phrase_pairing: bool, private_audio: bool, gpu_capture: bool) -> Result<(), ErrorBox> {
        let stopping = stop_flag()?;
        let mut desktop = super::private_kde::PrivateKde::start(stopping.clone(), input)?;
        let source = if gpu_capture { GstInput::KwinDmaBuf(desktop.node) } else { GstInput::KwinPipeWire(desktop.node) };
        encoder.validate_plugins(&source)?;
        let input = desktop.input.take();
        let audio = private_audio.then(private_kde_audio_source).transpose()?;
        let result = serve(state, ip, http, https, stopping, audio, H264Backend::Software,
            phrase_pairing, None, move |broker, app| {
                let broker = broker.with_headless_encoder(app, source, encoder)?;
                match input {
                    Some(backend) => broker.with_approved_desktop_input(backend),
                    None => Ok(broker),
                }
            });
        drop(desktop);
        result
    }

    fn serve_portal(state: &Path, ip: IpAddr, http: u16, https: u16, audio: Option<String>, input: bool, video_encoder: H264Backend, phrase_pairing: bool, mdns_scope: Option<Scope>) -> Result<(), ErrorBox> {
        // Fail on an uninitialized host before asking the desktop owner to share.
        if MoonlightPairingStore::open(state)?.load_server_identity()?.is_none() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "run init to create the host identity").into());
        }
        check_encoder(video_encoder)?;
        let stopping = stop_flag()?;
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()?;
        if input {
            let grant = runtime.block_on(super::portal::RemoteGrant::authorize(stopping.clone()))
                .map_err(|error| io::Error::other(format!("desktop input authorization failed: {error}")))?;
            let (node, provider, backend) = (grant.node(), grant.remote_provider(runtime.handle().clone()), grant.input(runtime.handle().clone()));
            let result = serve(state, ip, http, https, stopping, audio, video_encoder, phrase_pairing, mdns_scope, move |broker, desktop| {
                broker.with_portal_remote_provider(desktop, node, provider)?.with_approved_desktop_input(backend)
            });
            runtime.block_on(grant.close());
            return result;
        }
        let grant = runtime.block_on(super::portal::Grant::authorize(stopping.clone()))
            .map_err(|error| io::Error::other(format!("desktop authorization failed: {error}")))?;
        let node = grant.node();
        let provider = grant.remote_provider(runtime.handle().clone());
        let result = serve(state, ip, http, https, stopping, audio, video_encoder, phrase_pairing, mdns_scope, move |broker, desktop| {
            broker.with_portal_remote_provider(desktop, node, provider)
        });
        runtime.block_on(grant.close());
        result
    }

    fn serve(
        state: &Path, ip: IpAddr, http: u16, https: u16, stopping: Arc<AtomicBool>, audio: Option<String>, video_encoder: H264Backend, phrase_pairing: bool, mdns_scope: Option<Scope>,
        prepare: impl FnOnce(MoonlightLaunchBroker, AppId) -> io::Result<MoonlightLaunchBroker>,
    ) -> Result<(), ErrorBox> {
        if stopping.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "host stopped before serving").into());
        }
        let store = MoonlightPairingStore::open(state)?;
        let identity = store.load_server_identity()?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "run init to create the host identity"))?;
        let host_id = u128::from_be_bytes(Sha256::digest(&identity.certificate_der)[..16].try_into().unwrap());
        let desktop = AppId::new(1).expect("positive desktop ID");
        let discovery = MoonlightDiscovery::new(
            host_id, "Aphelion Rust Video".into(), vec![DiscoveryApp { id: desktop,
                title: if audio.is_some() { "Desktop (stereo audio)" } else { "Desktop (video only)" }.into(),
            }],
        )?;
        let discovery = Arc::new(if phrase_pairing { discovery.with_phrase_pairing() } else { discovery });
        let broker = prepare(MoonlightLaunchBroker::new(ip)?.with_video_encoder(video_encoder), desktop)?;
        let broker = Arc::new(match audio { Some(source) => broker.with_pulse_audio(source)?, None => broker });
        let paired = Arc::new(PairedTlsHttpListener::bind(
            SocketAddr::new(ip, https), &identity.certificate_der, identity.private_key_pkcs8_der(),
            MoonlightPairingStore::open(state)?,
        )?);
        let bootstrap = MoonlightBootstrapService::bind(
            SocketAddr::new(ip, http), &paired, MoonlightPairingCoordinator::open(store)?,
        )?;
        let bootstrap = Arc::new(if phrase_pairing {
            bootstrap.with_phrase_pairing(MoonlightPairingStore::open(state)?, &identity.certificate_der)?
        } else { bootstrap });
        paired.set_nonblocking_accept(true)?;
        bootstrap.set_nonblocking_accept(true)?;
        let mut listeners = Vec::new();
        // A held PIN exchange does not monopolize bootstrap discovery. These
        // are finite workers, with bounded per-connection handshake deadlines.
        for _ in 0..4 {
            let (service, discovery, stop) = (bootstrap.clone(), discovery.clone(), stopping.clone());
            listeners.push(thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    if service.serve_once(&discovery).is_err() { thread::sleep(IDLE); }
                }
            }));
        }
        for _ in 0..2 {
            let (listener, discovery, broker, stop) = (paired.clone(), discovery.clone(), broker.clone(), stopping.clone());
            listeners.push(thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    if let Err(error) = discovery.serve_with_launch_once(&listener, &broker, || broker.active_app()) {
                        if matches!(error, TlsHttpError::Io(e) if e.kind() == io::ErrorKind::WouldBlock) {
                            thread::sleep(IDLE);
                        }
                    }
                }
            }));
        }
        let (service, stop) = (bootstrap.clone(), stopping.clone());
        thread::spawn(move || {
            for line in io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                let line = Zeroizing::new(line);
                let words: Vec<_> = line.split_ascii_whitespace().collect();
                match words.as_slice() {
                    ["approve", id, pin] => match service.approve(id, pin) {
                        Ok(()) => println!("APPROVED {id}"),
                        Err(error) => eprintln!("PIN approval rejected: {error}"),
                    },
                    ["stop"] => break,
                    _ => eprintln!("Use approve APPROVAL_ID PIN or stop."),
                }
            }
            stop.store(true, Ordering::Release);
        });
        let (http_address, https_address) = (bootstrap.local_addr()?, paired.local_addr()?);
        let mut mdns = if stopping.load(Ordering::Acquire) { None } else {
            mdns_scope.and_then(|scope| match Announcement::publish(scope, http_address, https_address) {
                Ok(announcement) => Some(announcement),
                Err(error) => {
                    eprintln!("mDNS could not publish on the selected interface; add the host manually: {error}");
                    None
                }
            })
        };
        let mut next_discovery_check = Instant::now() + Duration::from_secs(1);
        let managed_status = std::env::var_os("APHELION_NATIVE_STATUS_V1").is_some();
        if managed_status { println!("VIDEO-STATUS/1 ready"); }
        println!("READY http={http_address} https={https_address}");
        io::stdout().flush()?;

        let mut announced = HashSet::new();
        // Sequence is process-local and does not contain a client identifier.
        let mut next_video = 0u64;
        let mut videos: Vec<(u64, NativeVideoWorker)> = Vec::new();
        let mut audio_tasks: Vec<JoinHandle<()>> = Vec::new();
        while !stopping.load(Ordering::Acquire) {
            if mdns.is_some() && Instant::now() >= next_discovery_check {
                if mdns.as_ref().is_some_and(|service| !service.scope_is_current()) {
                    mdns.take();
                    eprintln!("mDNS withdrawn because the selected interface or address changed");
                }
                next_discovery_check = Instant::now() + Duration::from_secs(1);
            }
            if let Ok(pending) = bootstrap.pending_requests() {
                announced.retain(|id| pending.iter().any(|summary| &summary.approval_id == id));
                for item in pending {
                    if announced.insert(item.approval_id.clone()) {
                        println!("PAIR {}", item.approval_id);
                    }
                }
            }
            if let Ok(Some(transaction)) = broker.poll_rtsp() {
                if let Some(error) = transaction.video_prepare_error {
                    eprintln!("Video preparation failed: {error}");
                }
            }
            let _ = broker.poll_control_peers();
            let _ = broker.poll_media_peers();
            if let Ok(Some(video)) = broker.take_ready_video() {
                match NativeVideoWorker::spawn(video) {
                    Ok(worker) => {
                        next_video = next_video.checked_add(1).expect("video sequence exhausted");
                        videos.push((next_video, worker));
                    }
                    Err(error) => eprintln!("Could not start video worker: {error}"),
                }
            }
            if let Ok(Some(audio)) = broker.take_ready_audio() {
                audio_tasks.push(thread::spawn(move || run_audio(audio)));
            }
            let mut i = 0;
            while i < videos.len() {
                let (sequence, video) = &mut videos[i];
                let id = *sequence;
                if video.poll(|status| report_video(managed_status, id, status)) {
                    log_video_exit(videos.swap_remove(i).1.finish());
                } else { i += 1; }
            }
            let mut i = 0;
            while i < audio_tasks.len() {
                if audio_tasks[i].is_finished() {
                    let _ = audio_tasks.swap_remove(i).join();
                } else { i += 1; }
            }
            thread::sleep(IDLE);
        }
        drop(mdns);
        bootstrap.shutdown();
        broker.shutdown();
        for (sequence, video) in videos {
            log_video_exit(video.shutdown(|status| report_video(managed_status, sequence, status)));
        }
        for task in listeners.into_iter().chain(audio_tasks) { let _ = task.join(); }
        Ok(())
    }

    fn run_audio(mut audio: StockAudioSession) {
        loop {
            match audio.pump_once() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(error) => { eprintln!("Audio worker stopped: {error}"); break; }
            }
        }
    }

    fn report_video(enabled: bool, sequence: u64, status: VideoStatus) {
        if enabled { println!("{}", status.record(sequence)); }
    }

    fn log_video_exit(exit: thread::Result<Result<(), aphelion_streamer::pipeline::PipelineError>>) {
        match exit {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("Video worker stopped: {error}"),
            Err(_) => eprintln!("Video worker panicked"),
        }
    }
}
