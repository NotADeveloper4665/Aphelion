//! Owner-approved capture and input for an independently booted KWin session.
use std::{
    env, fs, io,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::PathBuf,
    sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use nix::poll::{poll, PollFd, PollFlags};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    protocol::{wl_callback::WlCallback, wl_output::WlOutput, wl_registry::{self, WlRegistry}},
};
use wayland_protocols_plasma::{
    fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput,
    screencast::v1::client::{
        zkde_screencast_stream_unstable_v1::{self, ZkdeScreencastStreamUnstableV1},
        zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1,
    },
};
use aphelion_streamer::desktop_input::ApprovedDesktopInput;

const START_TIMEOUT: Duration = Duration::from_secs(12);
const PRIVATE_SOCKET: &str = "wayland-aphelion";
const CAPTURE_INTERFACE: &str = "zkde_screencast_unstable_v1";
const INPUT_INTERFACE: &str = "org_kde_kwin_fake_input";

fn private_session() -> io::Result<()> {
    if env::var_os("APHELION_PRIVATE_KDE").as_deref() != Some(std::ffi::OsStr::new("1"))
        || env::var("WAYLAND_DISPLAY").as_deref().ok() != Some(PRIVATE_SOCKET)
        || env::var_os("WAYLAND_SOCKET").is_some()
        || env::var_os("PIPEWIRE_RUNTIME_DIR").is_some()
        || env::var_os("PIPEWIRE_REMOTE").is_some()
    {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "private KDE capture must run inside the Aphelion launcher"));
    }
    let runtime = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| io::Error::other("private KDE runtime is missing"))?);
    let meta = fs::symlink_metadata(&runtime)?;
    if !runtime.is_absolute() || !runtime.file_name().is_some_and(|n| n.to_string_lossy().starts_with("aphelion-kde."))
        || !meta.is_dir() || meta.permissions().mode() & 0o077 != 0
        || !fs::symlink_metadata(runtime.join(PRIVATE_SOCKET))?.file_type().is_socket()
        || !fs::symlink_metadata(runtime.join("pipewire-0"))?.file_type().is_socket()
    {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "KWin and PipeWire must use the launcher-owned private runtime"));
    }
    Ok(())
}

#[derive(Default)]
struct State {
    registry_done: bool,
    listen_for_input: bool,
    outputs: Vec<(u32, WlOutput)>,
    screencast: Option<ZkdeScreencastUnstableV1>,
    fake: Option<OrgKdeKwinFakeInput>,
    node: Option<u32>,
    failure: Option<String>,
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(state: &mut Self, registry: &WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        match event {
            wl_registry::Event::Global { name, interface, version } => match interface.as_str() {
                "wl_output" => state.outputs.push((name, registry.bind::<WlOutput, _, _>(name, version.min(4), qh, ()))),
                CAPTURE_INTERFACE if state.screencast.is_none() =>
                    state.screencast = Some(registry.bind(name, 1, qh, ())),
                INPUT_INTERFACE if state.listen_for_input && state.fake.is_none() && version >= 4 =>
                    state.fake = Some(registry.bind(name, 4, qh, ())),
                _ => (),
            },
            wl_registry::Event::GlobalRemove { name } if state.outputs.iter().any(|(id, _)| *id == name) => {
                state.failure = Some("private KWin output was removed".into());
            }
            _ => (),
        }
    }
}
impl Dispatch<WlCallback, ()> for State {
    fn event(state: &mut Self, _: &WlCallback, _: wayland_client::protocol::wl_callback::Event,
        _: &(), _: &Connection, _: &QueueHandle<Self>) { state.registry_done = true; }
}
impl Dispatch<ZkdeScreencastStreamUnstableV1, ()> for State {
    fn event(state: &mut Self, _: &ZkdeScreencastStreamUnstableV1,
        event: zkde_screencast_stream_unstable_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>)
    {
        match event {
            zkde_screencast_stream_unstable_v1::Event::Created { node } if node != 0 => state.node = Some(node),
            zkde_screencast_stream_unstable_v1::Event::Created { .. } =>
                state.failure = Some("KWin supplied an invalid PipeWire node".into()),
            zkde_screencast_stream_unstable_v1::Event::Failed { error } =>
                state.failure = Some(format!("KWin rejected private screencast: {error}")),
            zkde_screencast_stream_unstable_v1::Event::Closed =>
                state.failure = Some("KWin closed the private screencast".into()),
            _ => (),
        }
    }
}
delegate_noop!(State: ignore WlOutput);
delegate_noop!(State: ignore ZkdeScreencastUnstableV1);
delegate_noop!(State: ignore OrgKdeKwinFakeInput);

fn pump(queue: &mut EventQueue<State>, state: &mut State) -> io::Result<()> {
    queue.dispatch_pending(state).map_err(io::Error::other)?;
    if let Some(error) = state.failure.take() { return Err(io::Error::other(error)); }
    queue.flush().map_err(io::Error::other)?;
    if let Some(guard) = queue.prepare_read() {
        let mut fds = [PollFd::new(guard.connection_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, 60u8) {
            Ok(0) | Err(nix::errno::Errno::EINTR) => (),
            Err(error) => return Err(io::Error::from_raw_os_error(error as i32)),
            Ok(_) => {
                let events = fds[0].revents().unwrap_or_else(PollFlags::empty);
                if events.contains(PollFlags::POLLIN) {
                    guard.read().map_err(io::Error::other)?;
                } else if events.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "private KWin disconnected"));
                }
            }
        }
    }
    Ok(())
}

fn await_condition(queue: &mut EventQueue<State>, state: &mut State, stop: &AtomicBool,
    ready: impl Fn(&State) -> bool, message: &str) -> io::Result<()> {
    let deadline = Instant::now() + START_TIMEOUT;
    while !ready(state) {
        if stop.load(Ordering::Acquire) { return Err(io::Error::new(io::ErrorKind::Interrupted, "KWin session stopped")); }
        if Instant::now() >= deadline { return Err(io::Error::new(io::ErrorKind::TimedOut, message)); }
        pump(queue, state)?;
    }
    Ok(())
}

pub(super) struct PrivateKde {
    pub node: u32,
    pub input: Option<KdeInput>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl PrivateKde {
    pub(super) fn start(stop: Arc<AtomicBool>, enable_input: bool) -> io::Result<Self> {
        private_session()?;
        let (tx, rx) = mpsc::sync_channel(1);
        let reader_stop = stop.clone();
        let worker = thread::Builder::new().name("aphelion-kwin-private".into()).spawn(move || {
            let mut ready = Some(tx);
            if let Err(error) = run(&reader_stop, enable_input, &mut ready) {
                if let Some(tx) = ready.take() { let _ = tx.send(Err(error)); }
                else if !reader_stop.load(Ordering::Acquire) { eprintln!("Private KDE capture stopped: {error}"); }
                reader_stop.store(true, Ordering::Release);
            }
        })?;
        let result = rx.recv_timeout(START_TIMEOUT * 3 + Duration::from_secs(2))
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "private KWin did not provide capture readiness"))
            .and_then(|r| r);
        match result {
            Ok((node, input)) => Ok(Self { node, input, stop, worker: Some(worker) }),
            Err(error) => {
                stop.store(true, Ordering::Release);
                // Drop rather than block if the compositor never completed connect.
                Err(error)
            }
        }
    }
}
impl Drop for PrivateKde {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

fn run(stop: &AtomicBool, enable_input: bool,
    ready: &mut Option<mpsc::SyncSender<io::Result<(u32, Option<KdeInput>)>>>) -> io::Result<()>
{
    let conn = Connection::connect_to_env().map_err(io::Error::other)?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let mut state = State { listen_for_input: enable_input, ..State::default() };
    let display = conn.display();
    let _registry = display.get_registry(&qh, ());
    let _sync = display.sync(&qh, ());
    await_condition(&mut queue, &mut state, stop, |s| s.registry_done, "private KWin registry timed out")?;
    // KWin can expose the socket before its output and screencast plug-in are ready.
    // Keep the registry subscribed without bypassing the executable allowlist.
    await_condition(&mut queue, &mut state, stop, |s| {
        !s.outputs.is_empty() && s.screencast.is_some() && (!enable_input || s.fake.is_some())
    }, "KWin did not grant private capture/input; check the private desktop entry and DRM access")?;
    if state.outputs.len() != 1 {
        return Err(io::Error::other(format!("expected one private KWin output, found {}", state.outputs.len())));
    }
    let screencast = state.screencast.as_ref().ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied,
        "KWin did not advertise private screencast; check its scoped desktop entry"))?;
    let input = if enable_input {
        let fake = state.fake.clone().ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied,
            "KWin did not advertise private keyboard and mouse input"))?;
        fake.authenticate("Aphelion".into(), "Owner-enabled private virtual desktop".into());
        Some(KdeInput { connection: conn.clone(), fake })
    } else { None };
    // The launcher creates exactly one virtual output. Embedded cursor mode
    // (2) makes the compositor include the real cursor in the video.
    let stream = screencast.stream_output(&state.outputs[0].1, if enable_input { 2 } else { 1 }, &qh, ());
    await_condition(&mut queue, &mut state, stop, |s| s.node.is_some(), "private KWin did not produce a PipeWire node")?;
    ready.take().expect("one readiness result").send(Ok((state.node.expect("validated node"), input)))
        .map_err(io::Error::other)?;
    while !stop.load(Ordering::Acquire) { pump(&mut queue, &mut state)?; }
    stream.close();
    let _ = conn.flush();
    Ok(())
}

pub(super) struct KdeInput {
    connection: Connection,
    fake: OrgKdeKwinFakeInput,
}
impl KdeInput {
    fn flush(&self) -> io::Result<()> {
        if !self.fake.is_alive() { return Err(io::Error::new(io::ErrorKind::BrokenPipe, "private KWin input closed")); }
        self.connection.flush().map_err(io::Error::other)
    }
}
impl ApprovedDesktopInput for KdeInput {
    fn key(&mut self, code: u16, pressed: bool) -> io::Result<()> {
        self.fake.keyboard_key(u32::from(code), u32::from(pressed));
        self.flush()
    }
    fn button(&mut self, code: u16, pressed: bool) -> io::Result<()> {
        self.fake.button(u32::from(code), u32::from(pressed));
        self.flush()
    }
    fn motion(&mut self, dx: i16, dy: i16) -> io::Result<()> {
        self.fake.pointer_motion(f64::from(dx), f64::from(dy));
        self.flush()
    }
}
