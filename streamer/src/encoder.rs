//! Low-latency H.264 encoder adapter backed by FFmpeg's CLI.
//!
//! The adapter is a real process boundary: raw BGRA frames enter over stdin and Annex-B
//! access units leave over stdout. A bounded channel propagates backpressure. The first
//! access unit is emitted when the next AUD is observed; this one-frame framing delay
//! avoids confusing arbitrary pipe read boundaries with encoded frame boundaries.

use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{mpsc::{self, Receiver, RecvTimeoutError, SyncSender}, Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::capture::CapturedFrame;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum H264Backend {
    #[default]
    Software,
    Nvenc,
}

impl H264Backend {
    /// Probe the actual selected encoder/device, not FFmpeg's advertised codec list.
    /// This uses only generated pixels and requests no desktop permission.
    pub fn verify_device(self) -> Result<(), EncoderError> {
        if self == Self::Software { return Ok(()); }
        let config = EncoderConfig { width: 128, height: 128, frames_per_second: 30, bitrate_kbps: 500 };
        let mut encoder = FfmpegH264Encoder::spawn_backend(config, self)?;
        let first = CapturedFrame {
            width: config.width, height: config.height, received_at: Instant::now(),
            bgra: vec![0; 128 * 128 * 4].into(),
        };
        let mut second = first.clone();
        second.received_at = Instant::now();
        encoder.prime(first, second)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub frames_per_second: u32,
    pub bitrate_kbps: u32,
}

impl EncoderConfig {
    pub(crate) fn validate(self) -> Result<usize, EncoderError> {
        if self.width == 0 || self.height == 0 || self.width % 2 != 0 || self.height % 2 != 0
            || self.frames_per_second == 0 || self.frames_per_second > 240
            || self.bitrate_kbps == 0 || self.bitrate_kbps > 200_000
        {
            return Err(EncoderError::InvalidConfig);
        }
        (self.width as usize).checked_mul(self.height as usize).and_then(|pixels| pixels.checked_mul(4))
            .filter(|bytes| *bytes <= 256 * 1024 * 1024)
            .ok_or(EncoderError::InvalidConfig)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedAccessUnit {
    /// Annex-B start codes are omitted from each NAL unit.
    pub nals: Vec<Vec<u8>>,
    pub received_at: Option<Instant>,
}

#[derive(Debug)]
pub enum EncoderError {
    InvalidConfig,
    FrameMismatch { expected: usize, received: usize },
    Spawn(io::Error),
    MissingPipe,
    Write(io::Error),
    Read(io::Error),
    ProcessExited(Option<i32>),
    ReaderPanicked,
    PrimeTimeout,
    MissingInitialIdr,
}

impl std::fmt::Display for EncoderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig => f.write_str("invalid FFmpeg H.264 encoder configuration"),
            Self::FrameMismatch { expected, received } => write!(f, "encoder frame is {received} bytes; expected {expected}"),
            Self::Spawn(error) => write!(f, "cannot start FFmpeg encoder: {error}"),
            Self::MissingPipe => f.write_str("FFmpeg encoder did not expose its raw frame pipes"),
            Self::Write(error) => write!(f, "cannot write frame to FFmpeg: {error}"),
            Self::Read(error) => write!(f, "cannot read H.264 output from FFmpeg: {error}"),
            Self::ProcessExited(code) => write!(f, "FFmpeg encoder exited with status {code:?}"),
            Self::ReaderPanicked => f.write_str("FFmpeg pipe thread panicked"),
            Self::PrimeTimeout => f.write_str("FFmpeg did not produce an initial H.264 access unit before the deadline"),
            Self::MissingInitialIdr => f.write_str("initial H.264 access unit did not contain an AUD, SPS, PPS, and IDR"),
        }
    }
}

impl std::error::Error for EncoderError {}

/// Blocking FFmpeg H.264 encoder. Keep it on the media thread and consume access units
/// while submitting frames so its two-unit output queue can apply bounded backpressure.
pub struct FfmpegH264Encoder {
    config: EncoderConfig,
    backend: H264Backend,
    program: String,
    frame_bytes: usize,
    child: Child,
    stdin: Option<ChildStdin>,
    output: Receiver<EncodedAccessUnit>,
    reader: Option<JoinHandle<Result<(), EncoderError>>>,
    timestamps: Arc<Mutex<VecDeque<Instant>>>,
}

impl FfmpegH264Encoder {
    pub fn spawn(config: EncoderConfig) -> Result<Self, EncoderError> {
        Self::spawn_with_program(config, "ffmpeg")
    }

    pub fn spawn_with_program(config: EncoderConfig, program: &str) -> Result<Self, EncoderError> {
        Self::spawn_backend_with_program(config, H264Backend::Software, program)
    }

    pub fn spawn_backend(config: EncoderConfig, backend: H264Backend) -> Result<Self, EncoderError> {
        Self::spawn_backend_with_program(config, backend, "ffmpeg")
    }

    fn spawn_backend_with_program(config: EncoderConfig, backend: H264Backend, program: &str) -> Result<Self, EncoderError> {
        let frame_bytes = config.validate()?;
        let mut command = Command::new(program);
        command.args(["-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pixel_format", "bgra",
            "-video_size", &format!("{}x{}", config.width, config.height),
            "-framerate", &config.frames_per_second.to_string(), "-i", "pipe:0", "-an"]);
        match backend {
            H264Backend::Software => command.args(["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency",
                "-x264-params", "aud=1:repeat-headers=1"]),
            H264Backend::Nvenc => command.args(["-c:v", "h264_nvenc", "-preset", "p4", "-tune", "ull",
                "-pix_fmt", "yuv420p", "-profile:v", "high", "-bf", "0", "-rc-lookahead", "0",
                "-delay", "0", "-zerolatency", "1", "-aud", "1", "-rc", "cbr",
                "-g", &config.frames_per_second.saturating_mul(2).to_string(), "-flush_packets", "1"]),
        };
        let mut child = command
            .args(["-b:v", &format!("{}k", config.bitrate_kbps), "-f", "h264", "pipe:1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if backend == H264Backend::Nvenc { Stdio::inherit() } else { Stdio::null() })
            .spawn()
            .map_err(EncoderError::Spawn)?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(EncoderError::MissingPipe);
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(EncoderError::MissingPipe);
        };
        let timestamps = Arc::new(Mutex::new(VecDeque::new()));
        let reader_timestamps = Arc::clone(&timestamps);
        let (sender, output) = mpsc::sync_channel(2);
        let reader = match thread::Builder::new().name("aphelion-h264-output".into())
            .spawn(move || read_access_units(stdout, sender, reader_timestamps)) {
            Ok(reader) => reader,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(EncoderError::Spawn(error));
            }
        };
        Ok(Self { config, backend, program: program.to_owned(), frame_bytes, child, stdin: Some(stdin), output, reader: Some(reader), timestamps })
    }

    /// The FFmpeg CLI has no runtime per-frame IDR command on this pipe. End
    /// the old encoder (including its GPU slot and unsent access units) before
    /// opening the same backend/profile. Never run a second encoder alongside it.
    pub(crate) fn restart(&mut self) -> Result<(), EncoderError> {
        self.stdin.take();
        if self.child.try_wait().map_err(EncoderError::Read)?.is_none() {
            let _ = self.child.kill();
        }
        self.child.wait().map_err(EncoderError::Read)?;
        let (_, disconnected) = mpsc::sync_channel(0);
        drop(std::mem::replace(&mut self.output, disconnected));
        if let Some(reader) = self.reader.take() {
            // A closed output queue is deliberate when invalidating old frames.
            reader.join().map_err(|_| EncoderError::ReaderPanicked).map(|_| ())?;
        }
        *self = Self::spawn_backend_with_program(self.config, self.backend, &self.program)?;
        Ok(())
    }

    fn validate_frame(&self, frame: &CapturedFrame) -> Result<(), EncoderError> {
        if frame.width != self.config.width || frame.height != self.config.height || frame.bgra.len() != self.frame_bytes {
            return Err(EncoderError::FrameMismatch { expected: self.frame_bytes, received: frame.bgra.len() });
        }
        Ok(())
    }

    /// Use the live encoder, not a separate test process. The next AUD
    /// closes the first access unit. Keep the resulting IDR for playback.
    pub(crate) fn prime(&mut self, first: CapturedFrame, second: CapturedFrame) -> Result<EncodedAccessUnit, EncoderError> {
        self.validate_frame(&first)?;
        self.validate_frame(&second)?;
        let initial_time = first.received_at;
        let mut stdin = self.stdin.take().ok_or(EncoderError::ProcessExited(None))?;
        self.timestamps.lock().expect("encoder timestamp queue poisoned").extend([initial_time, second.received_at]);
        let (written, completion) = mpsc::sync_channel(1);
        let writer = thread::Builder::new().name("aphelion-h264-prime".into()).spawn(move || {
            let result = stdin.write_all(&first.bgra).and_then(|_| stdin.write_all(&second.bgra))
                .and_then(|_| stdin.flush()).map(|_| stdin);
            let _ = written.send(result);
        }).map_err(EncoderError::Spawn)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let result = (|| {
            let unit = self.receive_timeout(deadline.saturating_duration_since(Instant::now()))?
                .ok_or(EncoderError::PrimeTimeout)?;
            let stdin = completion.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| EncoderError::PrimeTimeout)?.map_err(EncoderError::Write)?;
            let has = |kind| unit.nals.iter().any(|nal| nal.first().is_some_and(|header| header & 0x1f == kind));
            if unit.received_at != Some(initial_time) || ![9, 7, 8, 5].into_iter().all(has) {
                return Err(EncoderError::MissingInitialIdr);
            }
            self.stdin = Some(stdin);
            Ok(unit)
        })();
        if result.is_err() {
            // Unblock a writer stalled on the pipe, then reap this exact FFmpeg child.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        writer.join().map_err(|_| EncoderError::ReaderPanicked)?;
        result
    }

    pub fn submit(&mut self, frame: &CapturedFrame) -> Result<(), EncoderError> {
        self.validate_frame(frame)?;
        self.timestamps.lock().expect("encoder timestamp queue poisoned").push_back(frame.received_at);
        let stdin = self.stdin.as_mut().ok_or(EncoderError::ProcessExited(None))?;
        let result = stdin.write_all(&frame.bgra).and_then(|_| stdin.flush());
        if let Err(error) = result {
            self.timestamps.lock().expect("encoder timestamp queue poisoned").pop_back();
            if let Ok(Some(status)) = self.child.try_wait() {
                return Err(EncoderError::ProcessExited(status.code()));
            }
            return Err(EncoderError::Write(error));
        }
        Ok(())
    }

    pub fn receive(&mut self) -> Result<EncodedAccessUnit, EncoderError> {
        self.output.recv().map_err(|_| {
            let code = self.child.try_wait().ok().flatten().and_then(|status| status.code());
            EncoderError::ProcessExited(code)
        })
    }

    pub fn receive_timeout(&mut self, timeout: Duration) -> Result<Option<EncodedAccessUnit>, EncoderError> {
        match self.output.recv_timeout(timeout) {
            Ok(unit) => Ok(Some(unit)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                let code = self.child.try_wait().ok().flatten().and_then(|status| status.code());
                Err(EncoderError::ProcessExited(code))
            }
        }
    }

    /// Flushes the final encoded unit while draining bounded output, then reaps FFmpeg.
    pub fn finish(mut self) -> Result<Vec<EncodedAccessUnit>, EncoderError> {
        self.stdin.take();
        let mut tail = Vec::new();
        let mut process_status = None;
        loop {
            match self.output.recv_timeout(Duration::from_millis(20)) {
                Ok(unit) => tail.push(unit),
                Err(RecvTimeoutError::Timeout) => {
                    if process_status.is_none() {
                        process_status = self.child.try_wait().map_err(EncoderError::Read)?;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let status = match process_status {
            Some(status) => status,
            None => self.child.wait().map_err(EncoderError::Read)?,
        };
        if !status.success() { return Err(EncoderError::ProcessExited(status.code())); }
        if let Some(reader) = self.reader.take() {
            reader.join().map_err(|_| EncoderError::ReaderPanicked)??;
        }
        while let Ok(unit) = self.output.try_recv() { tail.push(unit); }
        Ok(tail)
    }
}

impl Drop for FfmpegH264Encoder {
    fn drop(&mut self) {
        self.stdin.take();
        if self.child.try_wait().ok().flatten().is_none() { let _ = self.child.kill(); }
        let _ = self.child.wait();
    }
}

fn read_access_units(mut stdout: ChildStdout, output: SyncSender<EncodedAccessUnit>, timestamps: Arc<Mutex<VecDeque<Instant>>>) -> Result<(), EncoderError> {
    let mut parser = AnnexBAccessUnitParser::default();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let count = match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(EncoderError::Read(error)),
        };
        for nals in parser.push(&chunk[..count]) {
            send_unit(&output, &timestamps, nals)?;
        }
    }
    if let Some(nals) = parser.finish() { send_unit(&output, &timestamps, nals)?; }
    Ok(())
}

fn send_unit(output: &SyncSender<EncodedAccessUnit>, timestamps: &Mutex<VecDeque<Instant>>, nals: Vec<Vec<u8>>) -> Result<(), EncoderError> {
    let received_at = timestamps.lock().expect("encoder timestamp queue poisoned").pop_front();
    output.send(EncodedAccessUnit { nals, received_at }).map_err(|_| EncoderError::ProcessExited(None))
}

#[derive(Default)]
pub(crate) struct AnnexBAccessUnitParser {
    bytes: Vec<u8>,
    current: Vec<Vec<u8>>,
    eager_aud_boundary: bool,
}

impl AnnexBAccessUnitParser {
    pub(crate) fn with_eager_aud_boundary() -> Self {
        Self { eager_aud_boundary: true, ..Self::default() }
    }

    pub(crate) fn buffered_bytes(&self) -> usize {
        self.bytes.len() + self.current.iter().map(Vec::len).sum::<usize>()
    }

    pub(crate) fn push(&mut self, input: &[u8]) -> Vec<Vec<Vec<u8>>> {
        self.bytes.extend_from_slice(input);
        let starts = start_codes(&self.bytes);
        if starts.len() < 2 && !self.eager_aud_boundary { return Vec::new(); }
        let mut complete = Vec::new();
        let mut consumed = 0;
        for pair in starts.windows(2) {
            let (start, prefix) = pair[0];
            let (next, _) = pair[1];
            if let Some(nal) = self.bytes.get(start + prefix..next).filter(|nal| !nal.is_empty()) {
                self.push_nal(nal.to_vec(), &mut complete);
            }
            consumed = next;
        }
        if self.eager_aud_boundary {
            if let Some(&(start, prefix)) = starts.last() {
                // The subsequent AUD header proves the previous access unit's
                // boundary. Keep the AUD itself buffered until its NAL is complete.
                if self.bytes.get(start + prefix).is_some_and(|header| header & 0x1f == 9) &&
                    self.current.iter().any(|nal| nal.first().is_some_and(|h| matches!(h & 0x1f, 1..=5))) {
                    complete.push(std::mem::take(&mut self.current));
                }
            }
        }
        self.bytes.drain(..consumed);
        complete
    }

    fn push_nal(&mut self, nal: Vec<u8>, complete: &mut Vec<Vec<Vec<u8>>>) {
        if nal.first().is_some_and(|header| header & 0x1f == 9) && !self.current.is_empty() {
            complete.push(std::mem::take(&mut self.current));
        }
        self.current.push(nal);
    }

    fn finish(mut self) -> Option<Vec<Vec<u8>>> {
        let starts = start_codes(&self.bytes);
        if let Some((start, prefix)) = starts.first().copied() {
            if let Some(nal) = self.bytes.get(start + prefix..).filter(|nal| !nal.is_empty()) {
                let mut ignored = Vec::new();
                self.push_nal(nal.to_vec(), &mut ignored);
            }
        }
        (!self.current.is_empty()).then_some(self.current)
    }
}

fn start_codes(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut index = 0;
    while index + 3 <= bytes.len() {
        if bytes[index..].starts_with(&[0, 0, 0, 1]) {
            found.push((index, 4));
            index += 4;
        } else if bytes[index..].starts_with(&[0, 0, 1]) {
            found.push((index, 3));
            index += 3;
        } else { index += 1; }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_unit_parser_handles_split_start_codes_and_aud_boundaries() {
        let mut parser = AnnexBAccessUnitParser::default();
        assert!(parser.push(&[0, 0]).is_empty());
        assert!(parser.push(&[0, 1, 0x09, 0xf0, 0, 0, 1, 0x65, 1]).is_empty());
        let complete = parser.push(&[0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x41, 2]);
        assert_eq!(complete.len(), 1);
        assert_eq!(complete[0], vec![vec![0x09, 0xf0], vec![0x65, 1]]);
        assert_eq!(parser.finish().unwrap(), vec![vec![0x09, 0xf0], vec![0x41, 2]]);
    }

    #[test]
    fn eager_aud_releases_complete_picture_without_waiting_for_next_slice() {
        let mut parser = AnnexBAccessUnitParser::with_eager_aud_boundary();
        assert!(parser.push(&[0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x65, 1]).is_empty());
        assert!(parser.push(&[0, 0, 0, 1]).is_empty());
        let complete = parser.push(&[0x09]);
        assert_eq!(complete, vec![vec![vec![0x09, 0xf0], vec![0x65, 1]]]);
        assert!(parser.push(&[0xf0, 0, 0, 1, 0x41, 2]).is_empty());
        let complete = parser.push(&[0, 0, 1, 0x09]);
        assert_eq!(complete, vec![vec![vec![0x09, 0xf0], vec![0x41, 2]]]);
    }

    #[test]
    fn validates_even_dimensions_and_bounded_rate_and_bitrate() {
        assert!(EncoderConfig { width: 1920, height: 1080, frames_per_second: 60, bitrate_kbps: 10_000 }.validate().is_ok());
        assert!(matches!(EncoderConfig { width: 1919, height: 1080, frames_per_second: 60, bitrate_kbps: 10_000 }.validate(), Err(EncoderError::InvalidConfig)));
    }

    #[test]
    fn ffmpeg_process_encodes_frames_and_flushes_final_access_unit() {
        let config = EncoderConfig { width: 16, height: 16, frames_per_second: 30, bitrate_kbps: 500 };
        let mut encoder = FfmpegH264Encoder::spawn(config).expect("CI installs FFmpeg with libx264");
        for fill in [0x10, 0x80] {
            encoder.submit(&CapturedFrame {
                width: config.width,
                height: config.height,
                received_at: Instant::now(),
                bgra: vec![fill; 16 * 16 * 4].into(),
            }).unwrap();
        }
        let units = encoder.finish().unwrap();
        assert_eq!(units.len(), 2);
        assert!(units.iter().all(|unit| unit.nals.iter().any(|nal| nal.first().is_some_and(|header| header & 0x1f == 9))));
        assert!(units.iter().all(|unit| unit.received_at.is_some()));
    }
}
