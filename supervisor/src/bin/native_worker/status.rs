use aphelion_supervisor::{Message, SessionIdMapper};
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::{HashMap, VecDeque}, time::Duration};
use tokio::time::Instant;

pub const PREFIX: &str = "VIDEO-STATUS/1 ";
const MAX_PENDING: usize = 128;
const MAX_ACTIVE: usize = 16;
const FRESH_FOR: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Video {
    frames: u64,
    packets: u64,
    bytes: u64,
}
impl Video {
    fn follows(self, previous: Self) -> bool {
        self.frames >= previous.frames && self.packets >= previous.packets && self.bytes >= previous.bytes
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind { Start, Sample, Stop }
struct Record { kind: Kind, seq: u64, video: Video }

#[derive(Default)]
pub struct Inbox {
    ready: bool,
    broken: bool,
    closed: bool,
    records: VecDeque<(Record, Instant)>,
}

impl Inbox {
    pub fn take_line(&mut self, line: &str) {
        if self.broken { return; }
        let Some(body) = line.trim_end().strip_prefix(PREFIX) else { return; };
        if body == "ready" && !self.ready {
            self.ready = true;
            return;
        }
        let parsed = (|| {
            let mut words = body.split_ascii_whitespace();
            let kind = match words.next()? {
                "start" => Kind::Start,
                "sample" => Kind::Sample,
                "stop" => Kind::Stop,
                _ => return None,
            };
            let seq = words.next()?.parse().ok()?;
            let video = Video {
                frames: words.next()?.parse().ok()?,
                packets: words.next()?.parse().ok()?,
                bytes: words.next()?.parse().ok()?,
            };
            if seq == 0 || video.frames == 0 || video.packets < video.frames || video.bytes < video.packets
                || words.next().is_some() { return None; }
            Some(Record { kind, seq, video })
        })();
        if let Some(record) = parsed.filter(|_| self.ready && self.records.len() < MAX_PENDING) {
            self.records.push_back((record, Instant::now()));
        } else {
            self.broken = true;
        }
    }

    pub fn close(&mut self) { self.closed = true; }
}

struct ActiveVideo { id: String, video: Video, progress: Instant }

pub struct Status<'a> {
    worker: &'a str,
    generation: u64,
    ids: SessionIdMapper,
    active: HashMap<u64, ActiveVideo>,
    ready: bool,
}

impl<'a> Status<'a> {
    pub fn new(worker: &'a str, generation: u64) -> Self {
        Self {
            worker, generation, ids: SessionIdMapper::new(worker, generation),
            active: HashMap::new(), ready: false,
        }
    }
    pub fn reset_process(&mut self) { self.ready = false; }

    fn event(&self, kind: &str, id: String, body: Value) -> Message {
        Message::new("event", kind, self.worker, self.generation, None, Some(id), body)
    }

    pub fn collect(&mut self, inbox: &mut Inbox) -> Vec<Message> {
        let mut events = Vec::new();
        while let Some((r, at)) = inbox.records.pop_front() {
            if inbox.broken { continue; }
            let token = r.seq.to_string();
            match r.kind {
                Kind::Start => {
                    let fresh = !self.active.contains_key(&r.seq) && self.active.len() < MAX_ACTIVE;
                    // IDs are assigned at worker creation, not at first delivery.
                    // Do not require starts to arrive in creation order.
                    if !fresh || r.video.frames != 1 {
                        inbox.broken = true;
                        continue;
                    }
                    let Ok((id, true)) = self.ids.start(&token) else {
                        inbox.broken = true;
                        continue;
                    };
                    self.active.insert(r.seq, ActiveVideo { id: id.clone(), video: r.video, progress: at });

                    events.push(self.event("session.started", id, json!({"source":"native_video_sender","video":r.video})));
                }
                Kind::Sample | Kind::Stop => {
                    let Some(active) = self.active.get_mut(&r.seq) else { inbox.broken = true; continue; };
                    if !r.video.follows(active.video) || (r.kind == Kind::Sample && r.video.frames <= active.video.frames) {
                        inbox.broken = true;
                        continue;
                    }
                    if r.video.frames > active.video.frames { active.progress = at; }
                    active.video = r.video;
                    if r.kind == Kind::Stop {
                        self.active.remove(&r.seq);
                        if let Some(id) = self.ids.stop(&token) {
                            events.push(self.event("session.stopped", id,
                                json!({"source":"native_video_sender","reason":"video_worker_stopped","video":r.video})));
                        }
                    }
                }
            }
        }
        self.ready = inbox.ready && !inbox.broken && !inbox.closed;
        if !self.ready {
            events.extend(self.end_all(if inbox.broken { "telemetry_invalid" } else { "host_output_closed" }));
        }
        events
    }

    pub fn end_all(&mut self, reason: &str) -> Vec<Message> {
        self.ready = false;
        let counters: HashMap<_, _> = self.active.drain().map(|(_, v)| (v.id, v.video)).collect();
        self.ids.stop_all().into_iter().map(|id| {
            let last = counters.get(&id);
            self.event("session.stopped", id,
                json!({"source":"native_video_sender","reason":reason,"last_observed_video":last}))
        }).collect()
    }

    pub fn health(&self) -> Value {
        if !self.ready {
            return json!({"stream_ready":false, "client_session_count":null,
                "client_session_count_source":"unavailable", "video_sessions":null});
        }
        let mut streaming = false;
        let mut video_sessions: Vec<_> = self.active.values().map(|active| {
            let elapsed = active.progress.elapsed();
            let fresh = elapsed < FRESH_FOR;
            streaming |= fresh;
            json!({"session_id":active.id, "video":active.video,
                "last_observed_progress_age_ms":elapsed.as_millis(), "sending":fresh})
        }).collect();
        video_sessions.sort_by(|a, b| a["session_id"].as_str().cmp(&b["session_id"].as_str()));
        json!({"stream_ready":streaming,"client_session_count":self.active.len(),
            "client_session_count_source":"native_video_sender", "video_sessions":video_sessions})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_video_has_scoped_identity_and_survives_repeated_host_lifecycles() {
        let mut status = Status::new("worker", 7);
        let mut inbox = Inbox::default();
        assert_eq!(status.health()["client_session_count"], Value::Null);
        inbox.take_line("VIDEO-STATUS/1 ready");
        assert!(status.collect(&mut inbox).is_empty());
        assert_eq!(status.health()["client_session_count"], 0);
        for sequence in 1..=2 {
            inbox.take_line("VIDEO-STATUS/1 start 1 1 3 400");
            let events = status.collect(&mut inbox);
            let id = format!("session-worker-7-{sequence}");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].message_type, "session.started");
            assert_eq!(events[0].session_id.as_deref(), Some(id.as_str()));
            assert_eq!(status.health()["stream_ready"], true);
            inbox.take_line("VIDEO-STATUS/1 sample 1 4 17 3000");
            assert!(status.collect(&mut inbox).is_empty());
            assert_eq!(status.health()["video_sessions"][0]["video"]["frames"], 4);
            status.active.get_mut(&1).unwrap().progress = Instant::now() - FRESH_FOR;
            assert_eq!(status.health()["stream_ready"], false);
            assert_eq!(status.health()["client_session_count"], 1);
            inbox.take_line("VIDEO-STATUS/1 stop 1 6 21 3500");
            let events = status.collect(&mut inbox);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].message_type, "session.stopped");
            assert_eq!(events[0].session_id.as_deref(), Some(id.as_str()));
            assert_eq!(events[0].body["video"]["frames"], 6);
            assert_eq!(status.health()["client_session_count"], 0);
            inbox.close();
            assert!(status.collect(&mut inbox).is_empty());
            assert_eq!(status.health()["client_session_count"], Value::Null);
            status.reset_process();
            inbox = Inbox::default();
            inbox.take_line("VIDEO-STATUS/1 ready");
        }
    }

    #[test]
    fn pinned_stock_client_wire_records_reach_supervisor_lifecycle() {
        let Some(path) = std::env::var_os("APHELION_STOCK_STATUS_RECORDS") else { return; };
        let records = std::fs::read_to_string(path).unwrap();
        let mut status = Status::new("stock-wire", 3);
        let mut inbox = Inbox::default();
        let mut registry = aphelion_supervisor::SessionRegistry::default();
        let mut terminal = None;
        inbox.take_line("VIDEO-STATUS/1 ready");
        for line in records.lines() {
            inbox.take_line(line);
            for event in status.collect(&mut inbox) {
                registry.apply_event(&event).unwrap();
                assert_eq!(event.session_id.as_deref(), Some("session-stock-wire-3-1"));
                if event.message_type == "session.started" {
                    assert_eq!(status.health()["client_session_count"], 1);
                    assert_eq!(status.health()["stream_ready"], true);
                    assert_eq!(event.body["video"]["frames"], 1);
                    assert!(event.body["video"]["bytes"].as_u64().unwrap() > 0);
                } else {
                    terminal = event.body["video"]["bytes"].as_u64();
                }
            }
        }
        assert!(terminal.is_some_and(|bytes| bytes > 0));
        assert_eq!(status.health()["client_session_count"], 0);
        assert_eq!(registry.started_total(), 1);
        assert_eq!(registry.stopped_total(), 1);
        assert_eq!(registry.active_count(), 0);
    }

    #[test]
    fn malformed_or_closed_stream_does_not_leave_a_phantom_client() {
        for malformed in [false, true] {
            let mut status = Status::new("worker", 1);
            let mut inbox = Inbox::default();
            inbox.take_line("VIDEO-STATUS/1 ready");
            inbox.take_line("VIDEO-STATUS/1 start 1 1 2 300");
            assert_eq!(status.collect(&mut inbox).len(), 1);
            if malformed { inbox.take_line("VIDEO-STATUS/1 sample 1 0 1 2"); } else { inbox.close(); }
            let events = status.collect(&mut inbox);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].message_type, "session.stopped");
            assert_eq!(status.health()["client_session_count"], Value::Null);
            assert_eq!(status.health()["stream_ready"], false);
        }
    }
}
