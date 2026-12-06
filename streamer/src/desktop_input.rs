//! Explicitly authorized local input backend and bounded single-seat dispatch.

use std::{
    io, sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex, Weak},
    thread::{self, JoinHandle}, time::Duration,
};

use crate::{moonlight_input::InputEvent, moonlight_launch_broker::PlaybackLease};

const MAX_QUEUED: usize = 64;
const MAX_HELD: usize = 24;
const POLL: Duration = Duration::from_millis(12);

/// Only construct a backend after a local owner has granted desktop input.
/// Each call must be bounded and confined to that grant. Codes are Linux evdev.
pub trait ApprovedDesktopInput: Send + 'static {
    fn key(&mut self, code: u16, pressed: bool) -> io::Result<()>;
    fn button(&mut self, code: u16, pressed: bool) -> io::Result<()>;
    fn motion(&mut self, dx: i16, dy: i16) -> io::Result<()>;
}

pub(crate) struct InputDispatcher {
    send: mpsc::SyncSender<Delivery>,
    claim: Mutex<Weak<PlaybackLease>>,
    stop: Arc<AtomicBool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

struct Delivery {
    seat: Arc<PlaybackLease>,
    event: InputEvent,
}

impl InputDispatcher {
    pub(crate) fn start(backend: impl ApprovedDesktopInput) -> io::Result<Self> {
        let (send, receive) = mpsc::sync_channel(MAX_QUEUED);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let handle = thread::Builder::new().name("aphelion-desktop-input".into())
            .spawn(move || dispatch(backend, receive, worker_stop))?;
        Ok(Self { send, claim: Mutex::new(Weak::new()), stop, handle: Mutex::new(Some(handle)) })
    }

    pub(crate) fn offer(&self, seat: &Arc<PlaybackLease>, event: InputEvent) {
        if self.stop.load(Ordering::Acquire) || !seat.can_dispatch_input() { return; }
        let Ok(mut claim) = self.claim.lock() else {
            self.stop.store(true, Ordering::Release);
            return;
        };
        if let Some(current) = claim.upgrade() {
            if !Arc::ptr_eq(&current, seat) && current.can_dispatch_input() { return; }
        }
        *claim = Arc::downgrade(seat);
        // Treat overflow as loss of input continuity, not permission to drop a
        // release and leave a key pressed. The worker releases and fails closed.
        if self.send.try_send(Delivery { seat: seat.clone(), event }).is_err() {
            self.stop.store(true, Ordering::Release);
        }
    }

    pub(crate) fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut handle) = self.handle.lock() {
            if let Some(task) = handle.take() { let _ = task.join(); }
        }
    }
}
impl Drop for InputDispatcher {
    fn drop(&mut self) { self.shutdown(); }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Held { Key(u16), Button(u16) }

impl Held {
    fn send(self, backend: &mut impl ApprovedDesktopInput, pressed: bool) -> io::Result<()> {
        match self {
            Self::Key(code) => backend.key(code, pressed),
            Self::Button(code) => backend.button(code, pressed),
        }
    }
}

fn release_all(backend: &mut impl ApprovedDesktopInput, held: &mut Vec<Held>) {
    while let Some(item) = held.pop() { let _ = item.send(backend, false); }
}

fn dispatch(mut backend: impl ApprovedDesktopInput, receive: mpsc::Receiver<Delivery>, stop: Arc<AtomicBool>) {
    let mut owner: Option<Arc<PlaybackLease>> = None;
    let mut held = Vec::with_capacity(MAX_HELD);
    while !stop.load(Ordering::Acquire) {
        if owner.as_ref().is_some_and(|seat| !seat.can_dispatch_input()) {
            release_all(&mut backend, &mut held);
            owner = None;
        }
        let delivery = match receive.recv_timeout(POLL) {
            Ok(delivery) => delivery,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if stop.load(Ordering::Acquire) || !delivery.seat.can_dispatch_input() { continue; }
        if let Some(current) = &owner {
            if !Arc::ptr_eq(current, &delivery.seat) {
                if current.can_dispatch_input() { continue; }
                release_all(&mut backend, &mut held);
            }
        }
        owner = Some(delivery.seat);
        if apply(&mut backend, &mut held, delivery.event).is_err() { break; }
    }
    stop.store(true, Ordering::Release);
    release_all(&mut backend, &mut held);
}

fn apply(backend: &mut impl ApprovedDesktopInput, held: &mut Vec<Held>, event: InputEvent) -> io::Result<()> {
    let (item, pressed) = match event {
        InputEvent::RelativeMotion { dx, dy } => return backend.motion(dx, dy),
        InputEvent::Key { evdev, pressed } => (Held::Key(evdev), pressed),
        InputEvent::PointerButton { evdev, pressed } => (Held::Button(evdev), pressed),
    };
    let existing = held.iter().position(|stored| *stored == item);
    if pressed {
        if existing.is_some() { return Ok(()); }
        if held.len() == MAX_HELD {
            return Err(io::Error::other("too many held desktop inputs"));
        }
        // Track the press first: if the portal applies it but loses its reply,
        // a best-effort release is still attempted at shutdown.
        held.push(item);
        item.send(backend, true)?;
    } else if let Some(index) = existing {
        item.send(backend, false)?;
        held.remove(index);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sink(mpsc::Sender<InputEvent>);
    impl ApprovedDesktopInput for Sink {
        fn key(&mut self, evdev: u16, pressed: bool) -> io::Result<()> {
            self.0.send(InputEvent::Key { evdev, pressed }).map_err(io::Error::other)
        }
        fn button(&mut self, evdev: u16, pressed: bool) -> io::Result<()> {
            self.0.send(InputEvent::PointerButton { evdev, pressed }).map_err(io::Error::other)
        }
        fn motion(&mut self, dx: i16, dy: i16) -> io::Result<()> {
            self.0.send(InputEvent::RelativeMotion { dx, dy }).map_err(io::Error::other)
        }
    }

    #[test]
    fn input_has_one_live_owner_and_releases_held_devices_before_switching() {
        let (tx, rx) = mpsc::channel();
        let dispatcher = InputDispatcher::start(Sink(tx)).unwrap();
        let first = Arc::new(PlaybackLease::default());
        let second = Arc::new(PlaybackLease::default());
        let down = InputEvent::Key { evdev: 17, pressed: true };
        let up = InputEvent::Key { evdev: 17, pressed: false };
        let button = InputEvent::PointerButton { evdev: 0x110, pressed: true };
        let release = InputEvent::PointerButton { evdev: 0x110, pressed: false };
        let motion = InputEvent::RelativeMotion { dx: 4, dy: -3 };
        let recv = || rx.recv_timeout(Duration::from_secs(2)).unwrap();
        dispatcher.offer(&first, down); // No audio/video activity, no input.
        first.running.store(true, Ordering::Release);
        second.running.store(true, Ordering::Release);
        dispatcher.offer(&first, down);
        dispatcher.offer(&first, down); // no duplicate down
        dispatcher.offer(&first, button);
        dispatcher.offer(&second, motion); // occupied
        assert_eq!(recv(), down);
        assert_eq!(recv(), button);
        assert!(rx.recv_timeout(Duration::from_millis(30)).is_err());
        first.stopped.store(true, Ordering::Release);
        dispatcher.offer(&second, motion);
        assert_eq!(recv(), release);
        assert_eq!(recv(), up);
        assert_eq!(recv(), motion);
        dispatcher.offer(&second, down);
        assert_eq!(recv(), down);
        dispatcher.shutdown();
        assert_eq!(recv(), up);
    }
}
