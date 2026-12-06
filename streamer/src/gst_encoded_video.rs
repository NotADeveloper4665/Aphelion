//! Single-process encoded video path for a private source.
//! Only compressed H.264 crosses stdout. CPU memory can still be used inside
//! the graph; this is not a DMA-BUF or zero-copy implementation.
use std::{
    env, fs,
    io::{self, Read},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::encoder::{AnnexBAccessUnitParser, EncodedAccessUnit, EncoderConfig};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

const FRAME_DEADLINE: Duration = Duration::from_secs(3);
const MAX_PARTIAL_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub enum GstInput {
    PipeWire(u32),
    KwinPipeWire(u32),
    Xvfb(String),
}

impl GstInput {
    pub(crate) fn validate(&self) -> io::Result<()> {
        match self {
            Self::PipeWire(0) | Self::KwinPipeWire(0) => Err(io::Error::new(io::ErrorKind::InvalidInput, "PipeWire node must be nonzero")),
            Self::PipeWire(_) | Self::KwinPipeWire(_) => Ok(()),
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

    pub fn validate_plugins(self, input: &GstInput) -> io::Result<()> {
        input.validate()?;
        // The graph itself confirms usable encoder hardware at stream preflight.
        let common = ["videoconvert", self.plugin(), "h264parse"];
        let required: &[&str] = match input {
            GstInput::PipeWire(_) => &["pipewiresrc"],
            GstInput::KwinPipeWire(_) => &["pipewiresrc", "videoscale", "imagefreeze"],
            GstInput::Xvfb(_) => &["ximagesrc", "videoscale", "videorate"],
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
        GstInput::PipeWire(node) | GstInput::KwinPipeWire(node) => args.extend(["pipewiresrc".into(), format!("path={node}"), "do-timestamp=true".into()]),
        GstInput::Xvfb(display) => args.extend(["ximagesrc".into(), format!("display-name={display}"),
            "use-damage=false".into(), "show-pointer=false".into(), "do-timestamp=true".into()]),
    }
    args.extend(["!", "queue", "max-size-buffers=2", "max-size-bytes=0",
        "max-size-time=0", "leaky=downstream", "!"].into_iter().map(str::to_owned));
    match source {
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

pub(crate) struct GstEncodedVideo {
    child: Child,
    output: Option<Receiver<io::Result<EncodedAccessUnit>>>,
    reader: Option<JoinHandle<()>>,
}

impl GstEncodedVideo {
    pub(crate) fn spawn(input: &GstInput, profile: EncoderConfig, encoder: GstEncoder) -> io::Result<Self> {
        input.validate()?;
        profile.validate().map_err(io::Error::other)?;
        let mut command = Command::new("gst-launch-1.0");
        if matches!(input, GstInput::Xvfb(_)) { command.env("GST_XINITTHREADS", "1"); }
        let child = command.args(pipeline(input, profile, encoder))
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn()
            .map_err(|e| io::Error::other(format!("cannot start GStreamer capture and encode: {e}")))?;
        let mut source = Self { child, output: None, reader: None };
        let stdout = source.child.stdout.take().ok_or_else(|| io::Error::other("missing GStreamer H.264 pipe"))?;
        let (sender, output) = mpsc::sync_channel(2);
        source.output = Some(output);
        source.reader = Some(thread::Builder::new().name("aphelion-encoded-video".into()).spawn(move || {
            if let Err(error) = read_units(stdout, &sender) { let _ = sender.send(Err(error)); }
        })?);
        Ok(source)
    }

    pub(crate) fn next(&mut self) -> io::Result<EncodedAccessUnit> {
        match self.output.as_ref().expect("source owns receiver while live").recv_timeout(FRAME_DEADLINE) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(io::Error::new(io::ErrorKind::TimedOut, "no encoded H.264 access unit before deadline")),
            Err(RecvTimeoutError::Disconnected) => {
                let status = self.child.try_wait()?;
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
    }
}

fn read_units(mut bytes: impl Read, output: &SyncSender<io::Result<EncodedAccessUnit>>) -> io::Result<()> {
    let mut chunk = [0; 16 * 1024];
    let mut parser = AnnexBAccessUnitParser::default();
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
            if output.send(Ok(EncodedAccessUnit { nals, received_at: Some(Instant::now()) })).is_err() {
                return Ok(());
            }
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
    fn reads_annex_b_units_but_does_not_release_incomplete_final_frames() {
        let (tx, rx) = mpsc::sync_channel(2);
        let stream = b"\0\0\x01\x09a\0\0\x01\x67b\0\0\x01\x68c\0\0\x01\x65d\0\0\x01\x09e\0\0\x01\x41f";
        read_units(&stream[..], &tx).unwrap();
        let first = rx.try_recv().unwrap().unwrap();
        assert_eq!(first.nals.iter().map(|n| n[0] & 31).collect::<Vec<_>>(), [9, 7, 8, 5]);
        assert!(rx.try_recv().is_err());
    }
}
