//! Owner-mediated KDE/Wayland desktop authorization through XDG ScreenCast.
use std::{
    error::Error, io, os::fd::OwnedFd,
    sync::{atomic::{AtomicBool, Ordering}, Arc},
    time::Duration,
};

use ashpd::desktop::{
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
