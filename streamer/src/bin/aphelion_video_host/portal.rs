//! Owner-mediated KDE/Wayland desktop authorization through XDG ScreenCast.
use std::{
    error::Error, io, os::fd::OwnedFd,
    sync::{atomic::{AtomicBool, Ordering}, Arc},
    time::Duration,
};

use ashpd::desktop::{
    remote_desktop::{DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions},
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
    PersistMode, Session,
};
use futures_util::{pin_mut, StreamExt};
use tokio::{runtime::Handle, sync::oneshot, task::JoinHandle, time};

type PortalError = Box<dyn Error + Send + Sync>;
const CHOOSER_DEADLINE: Duration = Duration::from_secs(120);
const REQUEST_DEADLINE: Duration = Duration::from_secs(5);

pub(super) struct Grant {
    proxy: Arc<Screencast>,
    session: Arc<Session<Screencast>>,
    watcher: JoinHandle<()>,
    stopping: Arc<AtomicBool>,
    node: u32,
}

impl Grant {
    pub(super) async fn authorize(stopping: Arc<AtomicBool>) -> Result<Self, PortalError> {
        let proxy = Arc::new(time::timeout(REQUEST_DEADLINE, Screencast::new()).await??);
        let session = Arc::new(time::timeout(REQUEST_DEADLINE, proxy.create_session(Default::default())).await??);
        let (watch_session, stop) = (session.clone(), stopping.clone());
        let (ready, subscribed) = oneshot::channel();
        let watcher = tokio::spawn(async move {
            let mut events = match watch_session.receive_closed().await {
                Ok(events) => {
                    let _ = ready.send(Ok::<_, ashpd::Error>(()));
                    events
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            pin_mut!(events);
            let _ = events.next().await;
            // Revocation or loss of the portal connection fails closed. The
            // synchronous server then stops and closes the video worker.
            stop.store(true, Ordering::Release);
        });

        let chosen = async {
            subscribed.await??;
            let modes = proxy.available_cursor_modes().await?;
            let cursor = if modes.contains(CursorMode::EMBEDDED) {
                CursorMode::EMBEDDED
            } else {
                CursorMode::HIDDEN
            };
            let request = proxy.select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                    .set_cursor_mode(cursor)
                    .set_multiple(false)
                    .set_persist_mode(PersistMode::DoNot),
            ).await?;
            request.response()?;
            let request = proxy.start(&session, None, Default::default()).await?;
            let response = request.response()?;
            let [stream] = response.streams() else {
                return Err(io::Error::other("screen chooser did not return exactly one stream").into());
            };
            let node = stream.pipe_wire_node_id();
            if node == 0 {
                return Err(io::Error::other("screen chooser returned an invalid PipeWire node").into());
            }
            Ok::<u32, PortalError>(node)
        };
        let result = tokio::select! {
            result = time::timeout(CHOOSER_DEADLINE, chosen) => match result {
                Ok(result) => result,
                Err(error) => Err(error.into()),
            },
            _ = wait_for_stop(&stopping) => Err(io::Error::new(io::ErrorKind::Interrupted, "desktop authorization cancelled").into()),
        };
        match result {
            Ok(node) if !stopping.load(Ordering::Acquire) => Ok(Self { proxy, session, watcher, stopping, node }),
            result => {
                let _ = time::timeout(REQUEST_DEADLINE, session.close()).await;
                watcher.abort();
                Err(result.err().unwrap_or_else(|| io::Error::other("screen cast closed before host startup").into()))
            }
        }
    }

    pub(super) fn node(&self) -> u32 { self.node }

    /// Called by the synchronous media broker. The portal remains alive on the
    /// runtime's worker; each capture gets a fresh authorization-bound remote FD.
    pub(super) fn remote_provider(&self, runtime: Handle) -> impl Fn() -> io::Result<OwnedFd> + Send + Sync + 'static {
        let (proxy, session, stop) = (self.proxy.clone(), self.session.clone(), self.stopping.clone());
        move || {
            if stop.load(Ordering::Acquire) { return Err(io::Error::other("desktop grant closed")); }
            let fd = runtime.block_on(async {
                time::timeout(REQUEST_DEADLINE, proxy.open_pipe_wire_remote(&session, Default::default())).await
            }).map_err(io::Error::other)?.map_err(io::Error::other)?;
            if stop.load(Ordering::Acquire) { return Err(io::Error::other("desktop grant closed")); }
            Ok(fd)
        }
    }

    pub(super) async fn close(self) {
        let _ = time::timeout(REQUEST_DEADLINE, self.session.close()).await;
        self.watcher.abort();
    }
}

async fn wait_for_stop(stopping: &AtomicBool) {
    while !stopping.load(Ordering::Acquire) {
        time::sleep(Duration::from_millis(40)).await;
    }
}

pub(super) struct RemoteGrant {
    desktop: Arc<RemoteDesktop>,
    screen: Arc<Screencast>,
    session: Arc<Session<RemoteDesktop>>,
    watcher: JoinHandle<()>,
    stopping: Arc<AtomicBool>,
    node: u32,
}

impl RemoteGrant {
    pub(super) async fn authorize(stopping: Arc<AtomicBool>) -> Result<Self, PortalError> {
        let desktop = Arc::new(time::timeout(REQUEST_DEADLINE, RemoteDesktop::new()).await??);
        let screen = Arc::new(time::timeout(REQUEST_DEADLINE, Screencast::new()).await??);
        let session = Arc::new(time::timeout(REQUEST_DEADLINE, desktop.create_session(Default::default())).await??);
        let (observed, stop) = (session.clone(), stopping.clone());
        let (ready, subscribed) = oneshot::channel();
        let watcher = tokio::spawn(async move {
            match observed.receive_closed().await {
                Ok(events) => {
                    let _ = ready.send(Ok::<_, ashpd::Error>(()));
                    pin_mut!(events);
                    let _ = events.next().await;
                    stop.store(true, Ordering::Release);
                }
                Err(error) => { let _ = ready.send(Err(error)); }
            }
        });

        let choose = async {
            subscribed.await??;
            let requested = DeviceType::KEYBOARD | DeviceType::POINTER;
            let devices = desktop.select_devices(
                &session,
                SelectDevicesOptions::default().set_devices(requested).set_persist_mode(PersistMode::DoNot),
            ).await?;
            devices.response()?;
            let modes = screen.available_cursor_modes().await?;
            let cursor = if modes.contains(CursorMode::EMBEDDED) { CursorMode::EMBEDDED } else { CursorMode::HIDDEN };
            let display = screen.select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                    .set_cursor_mode(cursor).set_multiple(false).set_persist_mode(PersistMode::DoNot),
            ).await?;
            display.response()?;
            let started = desktop.start(&session, None, Default::default()).await?;
            let response = started.response()?;
            if !response.devices().contains(requested) {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "keyboard and pointer were not both granted").into());
            }
            let [stream] = response.streams() else {
                return Err(io::Error::other("desktop chooser must return exactly one stream").into());
            };
            let node = stream.pipe_wire_node_id();
            if node == 0 { return Err(io::Error::other("desktop chooser returned an invalid node").into()); }
            Ok::<u32, PortalError>(node)
        };
        let result = tokio::select! {
            result = time::timeout(CHOOSER_DEADLINE, choose) => match result {
                Ok(result) => result,
                Err(error) => Err(error.into()),
            },
            _ = wait_for_stop(&stopping) => Err(io::Error::new(io::ErrorKind::Interrupted, "desktop input authorization cancelled").into()),
        };
        match result {
            Ok(node) if !stopping.load(Ordering::Acquire) => Ok(Self { desktop, screen, session, watcher, stopping, node }),
            result => {
                let _ = time::timeout(REQUEST_DEADLINE, session.close()).await;
                watcher.abort();
                Err(result.err().unwrap_or_else(|| io::Error::other("desktop input session closed before startup").into()))
            }
        }
    }

    pub(super) fn node(&self) -> u32 { self.node }

    pub(super) fn remote_provider(&self, runtime: Handle) -> impl Fn() -> io::Result<OwnedFd> + Send + Sync + 'static {
        let (screen, session, stop) = (self.screen.clone(), self.session.clone(), self.stopping.clone());
        move || {
            if stop.load(Ordering::Acquire) { return Err(io::Error::other("desktop input grant closed")); }
            let fd = runtime.block_on(async {
                time::timeout(REQUEST_DEADLINE, screen.open_pipe_wire_remote(&session, Default::default())).await
            }).map_err(io::Error::other)?.map_err(io::Error::other)?;
            if stop.load(Ordering::Acquire) { return Err(io::Error::other("desktop input grant closed")); }
            Ok(fd)
        }
    }

    pub(super) fn input(&self, runtime: Handle) -> PortalInput {
        PortalInput { desktop: self.desktop.clone(), session: self.session.clone(), stopping: self.stopping.clone(), runtime }
    }

    pub(super) async fn close(self) {
        let _ = time::timeout(REQUEST_DEADLINE, self.session.close()).await;
        self.watcher.abort();
    }
}

pub(super) struct PortalInput {
    desktop: Arc<RemoteDesktop>,
    session: Arc<Session<RemoteDesktop>>,
    stopping: Arc<AtomicBool>,
    runtime: Handle,
}

impl PortalInput {
    fn send(&self, release: bool, call: impl std::future::Future<Output = ashpd::Result<()>>) -> io::Result<()> {
        // Only release requests are allowed during host shutdown; the portal
        // additionally revokes the virtual devices when its session closes.
        if !release && self.stopping.load(Ordering::Acquire) {
            return Err(io::Error::other("desktop grant revoked"));
        }
        const INPUT_DEADLINE: Duration = Duration::from_millis(250);
        match self.runtime.block_on(async { time::timeout(INPUT_DEADLINE, call).await }) {
            Ok(Ok(())) => Ok(()),
            _ => Err(io::Error::other("desktop portal refused input")),
        }
    }
}

impl aphelion_streamer::desktop_input::ApprovedDesktopInput for PortalInput {
    fn key(&mut self, code: u16, pressed: bool) -> io::Result<()> {
        let state = if pressed { KeyState::Pressed } else { KeyState::Released };
        self.send(!pressed, self.desktop.notify_keyboard_keycode(&self.session, code.into(), state, Default::default()))
    }
    fn button(&mut self, code: u16, pressed: bool) -> io::Result<()> {
        let state = if pressed { KeyState::Pressed } else { KeyState::Released };
        self.send(!pressed, self.desktop.notify_pointer_button(&self.session, code.into(), state, Default::default()))
    }
    fn motion(&mut self, dx: i16, dy: i16) -> io::Result<()> {
        self.send(false, self.desktop.notify_pointer_motion(&self.session, dx.into(), dy.into(), Default::default()))
    }
}
