//! Single-process encoded video path for a private source.
//! Only compressed H.264 crosses stdout. Opt-in KDE DMA-BUF mode additionally
//! requires successful GPU import and encoder registration, with no CPU fallback.
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Condvar, Mutex, OnceLock, mpsc::{self, Receiver, RecvTimeoutError, SyncSender}},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::encoder::{AnnexBAccessUnitParser, EncodedAccessUnit, EncoderConfig};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

const FRAME_DEADLINE: Duration = Duration::from_secs(3);
const GPU_START_DEADLINE: Duration = Duration::from_secs(8);
const DMABUF: &str = "video/x-raw(memory:DMABuf),format=DMA_DRM";
const GL_RGBA: &str = "video/x-raw(memory:GLMemory),format=RGBA,texture-target=2D";
const MAX_PARTIAL_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub enum GstInput {
    PipeWire(u32),
    KwinPipeWire(u32),
    KwinDmaBuf(u32),
    Xvfb(String),
}

impl GstInput {
    pub(crate) fn validate(&self) -> io::Result<()> {
        match self {
            Self::PipeWire(0) | Self::KwinPipeWire(0) | Self::KwinDmaBuf(0) => Err(io::Error::new(io::ErrorKind::InvalidInput, "PipeWire node must be nonzero")),
            Self::PipeWire(_) | Self::KwinPipeWire(_) | Self::KwinDmaBuf(_) => Ok(()),
            Self::Xvfb(display) => {
                let number = display.strip_prefix(':').and_then(|n| n.parse::<u16>().ok())
                    .filter(|n| (10..=9999).contains(n) && format!(":{n}") == *display);
                if number.is_none() || env::var("DISPLAY").as_deref().ok() != Some(display.as_str()) {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput,
                        "direct capture needs the private Xvfb DISPLAY from the headless launcher"));
                }
                let auth = env::var_os("XAUTHORITY").ok_or_else(|| io::Error::other("private Xvfb authorization is missing"))?;
                let auth = Path::new(&auth);
                let parent = auth.parent().filter(|_| auth.is_absolute() && auth.file_name().is_some_and(|n| n == "Xauthority"))
                    .ok_or_else(|| io::Error::other("expected the headless launcher's private Xauthority file"))?;
                let file = fs::symlink_metadata(auth)?;
                let directory = fs::symlink_metadata(parent)?;
                if !file.is_file() || !directory.is_dir() {
                    return Err(io::Error::other("Xvfb authorization is not a regular file in a private directory"));
                }
                #[cfg(unix)]
                if file.permissions().mode() & 0o077 != 0 || directory.permissions().mode() & 0o077 != 0 {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Xvfb authorization must not be shared"));
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum GstEncoder { Nvenc, X264 }

impl GstEncoder {
    fn plugin(self) -> &'static str {
        match self { Self::Nvenc => "nvh264enc", Self::X264 => "x264enc" }
    }

    fn validate_route(self, input: &GstInput) -> io::Result<()> {
        if matches!(input, GstInput::KwinDmaBuf(_)) && !matches!(self, Self::Nvenc) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "private KDE GPU capture requires GStreamer NVENC"));
        }
        Ok(())
    }

    pub fn validate_plugins(self, input: &GstInput) -> io::Result<()> {
        input.validate()?;
        // The graph itself confirms usable encoder hardware at stream preflight.
        self.validate_route(input)?;
        let common = [self.plugin(), "h264parse"];
        let required: &[&str] = match input {
            GstInput::PipeWire(_) => &["pipewiresrc", "videoconvert"],
            GstInput::KwinPipeWire(_) => &["pipewiresrc", "videoconvert", "videoscale", "imagefreeze"],
            GstInput::KwinDmaBuf(_) => &["pipewiresrc", "glupload", "glcolorconvert", "glcolorscale", "glshader", "imagefreeze"],
            GstInput::Xvfb(_) => &["ximagesrc", "videoconvert", "videoscale", "videorate"],
        };
        for plugin in common.into_iter().chain(required.iter().copied()) {
            let status = Command::new("gst-inspect-1.0").arg(plugin)
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status()
                .map_err(|e| io::Error::other(format!("cannot run gst-inspect-1.0: {e}")))?;
            if !status.success() {
                return Err(io::Error::new(io::ErrorKind::NotFound, format!("selected encoded path needs GStreamer element {plugin}; no fallback used")));
            }
        }
        Ok(())
    }
}

fn pipeline(source: &GstInput, profile: EncoderConfig, encoder: GstEncoder) -> Vec<String> {
    let mut args = vec!["-q".into()];
    match source {
        GstInput::PipeWire(node) | GstInput::KwinPipeWire(node) | GstInput::KwinDmaBuf(node) => args.extend(["pipewiresrc".into(), format!("path={node}"), "do-timestamp=true".into()]),
        GstInput::Xvfb(display) => args.extend(["ximagesrc".into(), format!("display-name={display}"),
            "use-damage=false".into(), "show-pointer=false".into(), "do-timestamp=true".into()]),
    }
    args.extend(["!", "queue", "max-size-buffers=2", "max-size-bytes=0",
        "max-size-time=0", "leaky=downstream", "!"].into_iter().map(str::to_owned));
    match source {
        GstInput::KwinDmaBuf(_) => {
            args.extend([DMABUF, "!", "glupload", "!", "glcolorconvert", "!", GL_RGBA, "!",
                "glcolorscale", "!", "glshader", "!", GL_RGBA, "!",
                "imagefreeze", "is-live=true", "allow-replace=true", "!"].into_iter().map(str::to_owned));
            args.push(format!("{GL_RGBA},width={},height={},framerate={}/1",
                profile.width, profile.height, profile.frames_per_second));
        }
        GstInput::PipeWire(_) => {
            args.push(format!("video/x-raw,format=BGRA,width={},height={},framerate={}/1",
                profile.width, profile.height, profile.frames_per_second));
            args.extend(["!", "videoconvert", "!", "video/x-raw,format=NV12"].into_iter().map(str::to_owned));
        }
        GstInput::Xvfb(_) | GstInput::KwinPipeWire(_) => {
            if matches!(source, GstInput::KwinPipeWire(_)) {
                // Keep this first version on CPU-visible video. Do not claim
                // DMA-BUF import or accept unknown GPU modifier layouts here.
                args.extend(["video/x-raw", "!"].into_iter().map(str::to_owned));
            }
            args.extend(["videoconvert", "!", "videoscale", "!"].into_iter().map(str::to_owned));
            if matches!(source, GstInput::KwinPipeWire(_)) {
                // KWin emits damage-driven frames. Keep the clock going using
                // the latest real frame, without fabricating a startup image.
                args.extend(["imagefreeze", "is-live=true", "allow-replace=true", "!"].into_iter().map(str::to_owned));
            } else {
                args.extend(["videorate", "!"].into_iter().map(str::to_owned));
            }
            args.push(format!("video/x-raw,format=NV12,width={},height={},framerate={}/1",
                profile.width, profile.height, profile.frames_per_second));
        }
    }
    args.extend(["!".into(), encoder.plugin().into(), format!("bitrate={}", profile.bitrate_kbps),
        "aud=true".into(), "bframes=0".into()]);
    match encoder {
        GstEncoder::Nvenc => {
            args.push(format!("gop-size={}", profile.frames_per_second));
            args.push("zerolatency=true".into());
        }
        GstEncoder::X264 => {
            args.push(format!("key-int-max={}", profile.frames_per_second));
            args.extend(["tune=zerolatency", "speed-preset=ultrafast", "byte-stream=true"].into_iter().map(str::to_owned));
        }
    }
    args.extend(["!", "h264parse", "config-interval=-1", "!",
        "video/x-h264,stream-format=byte-stream,alignment=au", "!", "fdsink",
        "fd=1", "sync=false"].into_iter().map(str::to_owned));
    args
}

#[derive(Default)]
struct GpuEvidence {
    imported: bool,
    registered: bool,
    announced: bool,
    closed: bool,
    failure: Option<String>,
}

#[derive(Default)]
struct GpuAudit {
    state: Mutex<GpuEvidence>,
    changed: Condvar,
}

impl GpuAudit {
    fn observe(&self, line: &str) {
        let mut state = self.state.lock().expect("GPU audit lock");
        if state.failure.is_some() { return; }
        if line.contains("nvencoder") {
            if line.contains("system copy") || line.contains("GL interop failed")
                || line.contains("Couldn't register gl buffer") || line.contains("Not a GL PBO memory") {
                state.failure = Some("private KDE NVENC attempted a CPU-copy fallback".into());
            } else if line.contains("registering gl buffer ") && line.ends_with(" to CUDA") {
                state.registered = true;
            }
        }
        if line.contains("glupload") {
            if let Some((method, _)) = line.split_once("uploader ")
                .and_then(|(_, suffix)| suffix.split_once(" returned 1, buffer: ")) {
                match method {
                    "DirectDmabuf" | "DirectDmabufExternal" | "Dmabuf" => state.imported = true,
                    _ => state.failure = Some(format!("private KDE selected a non-DMA-BUF upload ({method})")),
                }
            }
        }
        self.changed.notify_all();
    }

    fn close(&self) {
        self.state.lock().expect("GPU audit lock").closed = true;
        self.changed.notify_all();
    }

    fn check(&self) -> io::Result<()> {
        let state = self.state.lock().expect("GPU audit lock");
        match &state.failure {
            Some(reason) => Err(io::Error::other(reason.clone())),
            None => Ok(()),
        }
    }

    fn verify_output(&self, deadline: Instant) -> io::Result<()> {
        let mut state = self.state.lock().expect("GPU audit lock");
        while state.failure.is_none() && !state.closed && !(state.imported && state.registered) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() { break; }
            state = self.changed.wait_timeout(state, remaining).expect("GPU audit lock").0;
        }
        if let Some(reason) = &state.failure { return Err(io::Error::other(reason.clone())); }
        if !(state.imported && state.registered) {
            return Err(io::Error::other("private KDE GPU stream lacks DMA-BUF import or NVENC GL registration evidence"));
        }
        if !state.announced {
            eprintln!("GPU capture verified: DMA-BUF imported, CUDA/GL registered, NVENC produced H.264");
            state.announced = true;
        }
        Ok(())
    }
}

/// Channel API observations, not the queue admission instant.
pub(crate) struct EncodedHandoff {
    pub(crate) dequeued_at: Instant,
    pub(crate) returned_at: Arc<OnceLock<Instant>>,
}
type QueuedAccessUnit = (EncodedAccessUnit, Option<Arc<OnceLock<Instant>>>);

pub(crate) struct GstEncodedVideo {
    child: Child,
    output: Option<Receiver<io::Result<QueuedAccessUnit>>>,
    reader: Option<JoinHandle<()>>,
    audit: Option<Arc<GpuAudit>>,
    audit_reader: Option<JoinHandle<()>>,
    started: bool,
}

impl GstEncodedVideo {
    pub(crate) fn spawn(input: &GstInput, profile: EncoderConfig, encoder: GstEncoder) -> io::Result<Self> {
        input.validate()?;
        encoder.validate_route(input)?;
        profile.validate().map_err(io::Error::other)?;
        let mut command = Command::new("gst-launch-1.0");
        if matches!(input, GstInput::Xvfb(_)) { command.env("GST_XINITTHREADS", "1"); }
        let audit = matches!(input, GstInput::KwinDmaBuf(_)).then(|| Arc::new(GpuAudit::default()));
        if audit.is_some() {
            command.env("GST_GL_WINDOW", "wayland")
                .env("GST_GL_PLATFORM", "egl")
                .env("GST_GL_API", "opengl3")
                .env("GST_DEBUG_NO_COLOR", "1")
                .env_remove("GST_DEBUG_FILE")
                .env("GST_DEBUG", "2,glupload:7,nvencoder:7");
        }
        let stderr = if audit.is_some() { Stdio::piped() } else { Stdio::inherit() };
        let child = command.args(pipeline(input, profile, encoder))
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(stderr).spawn()
            .map_err(|e| io::Error::other(format!("cannot start GStreamer capture and encode: {e}")))?;
        let mut source = Self { child, output: None, reader: None, audit, audit_reader: None, started: false };
        if let Some(audit) = source.audit.clone() {
            let stderr = source.child.stderr.take().ok_or_else(|| io::Error::other("missing GStreamer GPU audit pipe"))?;
            source.audit_reader = Some(thread::Builder::new().name("aphelion-gpu-audit".into()).spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    audit.observe(&line);
                    // Keep useful GStreamer errors, without flooding the host log with per-frame trace.
                    if line.contains(" ERROR ") || line.starts_with("ERROR:") {
                        eprintln!("{line}");
                    }
                }
                audit.close();
            })?);
        }
        let stdout = source.child.stdout.take().ok_or_else(|| io::Error::other("missing GStreamer H.264 pipe"))?;
        let eager_aud = matches!(input, GstInput::KwinDmaBuf(_))
            && env::var("APHELION_EXPERIMENT_EAGER_AUD").as_deref() == Ok("1");
        let trace = env::var("APHELION_FRAME_TIMING").as_deref() == Ok("1");
        let (sender, output) = mpsc::sync_channel(2);
        source.output = Some(output);
        source.reader = Some(thread::Builder::new().name("aphelion-encoded-video".into()).spawn(move || {
            if let Err(error) = read_units(stdout, &sender, eager_aud, trace) { let _ = sender.send(Err(error)); }
        })?);
        Ok(source)
    }

    pub(crate) fn next(&mut self) -> io::Result<EncodedAccessUnit> {
        self.next_with_handoff().map(|(unit, _)| unit)
    }

    pub(crate) fn next_with_handoff(&mut self) -> io::Result<(EncodedAccessUnit, Option<EncodedHandoff>)> {
        let timeout = if self.audit.is_some() && !self.started { GPU_START_DEADLINE } else { FRAME_DEADLINE };
        let deadline = Instant::now() + timeout;
        if let Some(audit) = &self.audit { audit.check()?; }
        match self.output.as_ref().expect("source owns receiver while live").recv_timeout(timeout) {
            Ok(result) => {
                let (unit, returned_at) = result?;
                let handoff = returned_at.map(|returned_at| EncodedHandoff {
                    dequeued_at: Instant::now(), returned_at,
                });
                if let Some(audit) = &self.audit { audit.verify_output(deadline)?; }
                self.started = true;
                Ok((unit, handoff))
            },
            Err(RecvTimeoutError::Timeout) => {
                if let Some(audit) = &self.audit { audit.check()?; }
                Err(io::Error::new(io::ErrorKind::TimedOut, "no encoded H.264 access unit before deadline"))
            },
            Err(RecvTimeoutError::Disconnected) => {
                let status = self.child.try_wait()?;
                if status.is_some() {
                    if let Some(reader) = self.audit_reader.take() { let _ = reader.join(); }
                }
                if let Some(audit) = &self.audit { audit.check()?; }
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("encoded GStreamer stream ended ({status:?})")))
            }
        }
    }
}

impl Drop for GstEncodedVideo {
    fn drop(&mut self) {
        // Release queue backpressure before waiting on either the child or reader.
        self.output.take();
        if !matches!(self.child.try_wait(), Ok(Some(_))) { let _ = self.child.kill(); }
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() { let _ = reader.join(); }
        if let Some(reader) = self.audit_reader.take() { let _ = reader.join(); }
    }
}

fn read_units(
    mut bytes: impl Read, output: &SyncSender<io::Result<QueuedAccessUnit>>,
    eager_aud: bool, trace: bool,
) -> io::Result<()> {
    let mut remaining = if trace { crate::moonlight_video::TIMING_SAMPLE_LIMIT } else { 0 };
    let mut chunk = [0; 16 * 1024];
    let mut parser = if eager_aud { AnnexBAccessUnitParser::with_eager_aud_boundary() }
        else { AnnexBAccessUnitParser::default() };
    loop {
        let count = match bytes.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        for nals in parser.push(&chunk[..count]) {
            if nals.iter().map(Vec::len).sum::<usize>() > MAX_PARTIAL_BYTES {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "encoded H.264 unit is too large"));
            }
            // This is arrival of encoded bytes, not a measured capture timestamp.
            let returned_at = (remaining != 0).then(|| Arc::new(OnceLock::new()));
            remaining = remaining.saturating_sub(1);
            let reader_marker = returned_at.clone();
            if output.send(Ok((EncodedAccessUnit { nals, received_at: Some(Instant::now()) }, reader_marker))).is_err() {
                return Ok(());
            }
            if let Some(returned_at) = returned_at { let _ = returned_at.set(Instant::now()); }
        }
        if parser.buffered_bytes() > MAX_PARTIAL_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "encoded H.264 has no bounded access-unit framing"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_uses_the_selected_encoder_and_exports_only_h264() {
        let p = EncoderConfig { width: 1280, height: 720, frames_per_second: 60, bitrate_kbps: 8000 };
        for encoder in [GstEncoder::Nvenc, GstEncoder::X264] {
            let args = pipeline(&GstInput::PipeWire(42), p, encoder);
            assert_eq!(args[2], "path=42");
            assert!(args.iter().any(|a| a == encoder.plugin()));
            assert!(!args.iter().any(|a| a == "ffmpeg"));
            assert_eq!(&args[args.len()-4..], &["!", "fdsink", "fd=1", "sync=false"]);
            assert!(args[args.len()-5].starts_with("video/x-h264"));
        }
    }

    #[test]
    fn xvfb_feeds_encoder_directly_at_the_client_profile() {
        let p = EncoderConfig { width: 1280, height: 720, frames_per_second: 60, bitrate_kbps: 8000 };
        let args = pipeline(&GstInput::Xvfb(":83".into()), p, GstEncoder::Nvenc);
        assert_eq!(&args[..3], &["-q", "ximagesrc", "display-name=:83"]);
        assert!(args.iter().any(|arg| arg == "video/x-raw,format=NV12,width=1280,height=720,framerate=60/1"));
        assert!(!args.iter().any(|arg| arg.contains("pipewire") || arg == "ffmpeg"));
        assert_eq!(&args[args.len()-4..], &["!", "fdsink", "fd=1", "sync=false"]);
    }

    #[test]
    fn kwin_repeats_the_latest_real_frame_without_altering_other_routes() {
        let p = EncoderConfig { width: 1280, height: 720, frames_per_second: 60, bitrate_kbps: 8000 };
        let args = pipeline(&GstInput::KwinPipeWire(42), p, GstEncoder::Nvenc);
        assert!(args.windows(3).any(|w| w == ["imagefreeze", "is-live=true", "allow-replace=true"]));
        assert!(!args.iter().any(|arg| arg == "videorate"));
        let raw = pipeline(&GstInput::PipeWire(42), p, GstEncoder::Nvenc);
        assert!(!raw.iter().any(|arg| arg == "imagefreeze"));
    }

    #[test]
    fn opt_in_gpu_graph_preserves_gpu_memory_and_keeps_idle_clocking() {
        let profile = EncoderConfig { width: 1280, height: 720, frames_per_second: 60, bitrate_kbps: 8000 };
        let input = GstInput::KwinDmaBuf(42);
        assert!(GstEncoder::X264.validate_route(&input).is_err());
        let args = pipeline(&input, profile, GstEncoder::Nvenc);
        for needed in [DMABUF, GL_RGBA, "glcolorscale", "glshader", "imagefreeze", "allow-replace=true"] {
            assert!(args.iter().any(|arg| arg == needed), "missing {needed}");
        }
        assert!(args.iter().any(|arg| arg == &format!("{GL_RGBA},width=1280,height=720,framerate=60/1")));
        assert!(!args.iter().any(|arg| matches!(arg.as_str(), "videoconvert" | "gldownload" | "videoscale")));
    }

    #[test]
    fn gpu_audit_requires_both_markers_and_rejects_late_fallback() {
        let audit = GpuAudit::default();
        audit.observe("LOG glupload uploader DirectDmabuf returned 1, buffer: 0x1");
        assert!(audit.verify_output(Instant::now()).is_err());
        audit.observe("DEBUG nvencoder registering gl buffer 9 to CUDA");
        assert!(audit.verify_output(Instant::now()).is_ok());
        audit.observe("WARN nvencoder GL interop failed");
        assert!(audit.verify_output(Instant::now()).is_err());
        assert!(audit.check().is_err());
    }

    #[test]
    fn reads_annex_b_units_but_does_not_release_incomplete_final_frames() {
        let (tx, rx) = mpsc::sync_channel(2);
        let stream = b"\0\0\x01\x09a\0\0\x01\x67b\0\0\x01\x68c\0\0\x01\x65d\0\0\x01\x09e\0\0\x01\x41f";
        read_units(&stream[..], &tx, false, true).unwrap();
        let (first, marker) = rx.try_recv().unwrap().unwrap();
        assert!(marker.unwrap().get().copied().unwrap() >= first.received_at.unwrap());
        assert_eq!(first.nals.iter().map(|n| n[0] & 31).collect::<Vec<_>>(), [9, 7, 8, 5]);
        assert!(rx.try_recv().is_err());
    }
}
