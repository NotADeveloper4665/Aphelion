//! Single-process encoded video path for an explicitly supplied PipeWire node.
//! Only compressed H.264 crosses stdout. CPU memory can still be used inside
//! the graph; this is not a DMA-BUF or zero-copy implementation.
use std::{
    io::{self, Read},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::encoder::{AnnexBAccessUnitParser, EncodedAccessUnit, EncoderConfig};

const FRAME_DEADLINE: Duration = Duration::from_secs(3);
const MAX_PARTIAL_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub enum GstEncoder { Nvenc, X264 }

impl GstEncoder {
    fn plugin(self) -> &'static str {
        match self { Self::Nvenc => "nvh264enc", Self::X264 => "x264enc" }
    }

    pub fn validate_plugins(self) -> io::Result<()> {
        // The graph itself confirms usable encoder hardware at stream preflight.
        for plugin in ["pipewiresrc", "videoconvert", self.plugin(), "h264parse"] {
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

fn pipeline(node: u32, profile: EncoderConfig, encoder: GstEncoder) -> Vec<String> {
    let mut args = vec![
        "-q".into(), "pipewiresrc".into(), format!("path={node}"),
        "do-timestamp=true".into(), "!".into(), "queue".into(),
        "max-size-buffers=2".into(), "max-size-bytes=0".into(),
        "max-size-time=0".into(), "leaky=downstream".into(), "!".into(),
        format!("video/x-raw,format=BGRA,width={},height={},framerate={}/1",
            profile.width, profile.height, profile.frames_per_second),
        "!".into(), "videoconvert".into(), "!".into(), "video/x-raw,format=NV12".into(),
        "!".into(), encoder.plugin().into(), format!("bitrate={}", profile.bitrate_kbps),
        "aud=true".into(), "bframes=0".into(),
    ];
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
    pub(crate) fn spawn(node: u32, profile: EncoderConfig, encoder: GstEncoder) -> io::Result<Self> {
        if node == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "PipeWire node must be nonzero"));
        }
        profile.validate().map_err(io::Error::other)?;
        let child = Command::new("gst-launch-1.0").args(pipeline(node, profile, encoder))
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
            let args = pipeline(42, p, encoder);
            assert_eq!(args[2], "path=42");
            assert!(args.iter().any(|a| a == encoder.plugin()));
            assert!(!args.iter().any(|a| a == "ffmpeg"));
            assert_eq!(&args[args.len()-4..], &["!", "fdsink", "fd=1", "sync=false"]);
            assert!(args[args.len()-5].starts_with("video/x-h264"));
        }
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
