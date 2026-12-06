//! Video delivery observed at the native sender, not acknowledgement by a client.
use crate::{
    moonlight_launch_broker::StockVideoSession,
    pipeline::{PipelineError, PipelineHealth, PipelineStep},
};
use std::{
    io,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SentVideo {
    pub frames: u64,
    pub packets: u64,
    pub bytes: u64,
}

impl From<PipelineHealth> for SentVideo {
    fn from(value: PipelineHealth) -> Self {
        Self { frames: value.sent_frames, packets: value.packets_sent, bytes: value.bytes_sent }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoStatus {
    Started(SentVideo),
    Sample(SentVideo),
    Stopped(SentVideo),
}

impl VideoStatus {
    /// Private stdout framing consumed by the supervised host adapter.
    pub fn record(self, sequence: u64) -> String {
        let (kind, video) = match self {
            Self::Started(video) => ("start", video),
            Self::Sample(video) => ("sample", video),
            Self::Stopped(video) => ("stop", video),
        };
        format!("VIDEO-STATUS/1 {kind} {sequence} {} {} {}", video.frames, video.packets, video.bytes)
    }
}

#[derive(Default)]
struct Delivery {
    first: Option<SentVideo>,
    latest: Option<SentVideo>,
}

pub struct NativeVideoWorker {
    delivery: Arc<Mutex<Delivery>>,
    task: JoinHandle<Result<(), PipelineError>>,
    reported: Option<SentVideo>,
}

impl NativeVideoWorker {
    pub fn spawn(mut video: StockVideoSession) -> io::Result<Self> {
        let delivery = Arc::new(Mutex::new(Delivery::default()));
        let publish = delivery.clone();
        let task = thread::Builder::new().name("native-video".into()).spawn(move || {
            let mut last_sample = None;
            let result = loop {
                match video.pump_once() {
                    Ok(Some(PipelineStep::Sent { .. })) => {
                        let now = Instant::now();
                        if last_sample.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1)) {
                            let video = SentVideo::from(video.health());
                            let mut state = publish.lock().unwrap();
                            state.first.get_or_insert(video);
                            state.latest = Some(video);
                            last_sample = Some(now);
                        }
                    }
                    Ok(Some(PipelineStep::Buffered)) => {}
                    Ok(None) => break Ok(()),
                    Err(error) => break Err(error),
                }
            };
            let mut state = publish.lock().unwrap();
            if state.first.is_some() {
                state.latest = Some(video.health().into());
            }
            result
        })?;
        Ok(Self { delivery, task, reported: None })
    }

    /// Drain the initial send even if the stream ended between polls. Later
    /// samples are coalesced; the final observation is retained on exit.
    pub fn poll(&mut self, mut report: impl FnMut(VideoStatus)) -> bool {
        let finished = self.task.is_finished();
        let (first, latest) = {
            let state = self.delivery.lock().unwrap();
            (state.first, state.latest)
        };
        if self.reported.is_none() {
            if let Some(first) = first {
                report(VideoStatus::Started(first));
                self.reported = Some(first);
            }
        }
        if let Some(latest) = latest {
            if finished {
                report(VideoStatus::Stopped(latest));
            } else if self.reported != Some(latest) {
                report(VideoStatus::Sample(latest));
                self.reported = Some(latest);
            }
        }
        finished
    }

    pub fn finish(self) -> thread::Result<Result<(), PipelineError>> {
        self.task.join()
    }

    /// Used after the broker has cancelled playback. Join first so the final
    /// counters and teardown record are available regardless of poll cadence.
    pub fn shutdown(self, mut report: impl FnMut(VideoStatus)) -> thread::Result<Result<(), PipelineError>> {
        let result = self.task.join();
        let state = self.delivery.lock().unwrap();
        if self.reported.is_none() {
            if let Some(first) = state.first { report(VideoStatus::Started(first)); }
        }
        if let Some(latest) = state.latest { report(VideoStatus::Stopped(latest)); }
        result
    }
}
