//! Hardware-only probe for PipeWire capture through DMA-BUF, EGL/GL and CUDA/NVENC.
//! No listeners, no raw pixels over subprocess pipes, and no recording.
use std::{
    io::{self, Read},
    os::fd::OwnedFd,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const FRAMES: usize = 12;
const MAX_OUTPUT: u64 = 16 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(20);
const DMABUF: &str = "video/x-raw(memory:DMABuf),format=DMA_DRM";
const GL: &str = "video/x-raw(memory:GLMemory),format=RGBA,texture-target=2D";

pub(super) struct Evidence {
    pub imports: usize,
    pub encoded_bytes: usize,
}

fn pipeline(node: u32, portal_fd: bool) -> Vec<String> {
    let mut args = vec!["-q".into(), "pipewiresrc".into(), format!("path={node}"), format!("num-buffers={FRAMES}")];
    if portal_fd {
        args.push("fd=0".into());
    }
    args.extend([
        "do-timestamp=true", "!", DMABUF, "!",
        "queue", "max-size-buffers=2", "max-size-bytes=0", "max-size-time=0",
        "leaky=no", "!", "glupload", "!", "glcolorconvert", "!", GL, "!",
    ].into_iter().map(str::to_owned));
    if !portal_fd {
        // RGBA conversion may pass an imported texture through untouched.
        // Render an identity pass into a GL pool so NVENC can try registering
        // an owned PBO. This can copy on the GPU; it must not copy via the CPU.
        args.extend(["glshader", "!", GL, "!"].into_iter().map(str::to_owned));
    }
    args.extend([
        "nvh264enc", "zerolatency=true", "bframes=0", "aud=true", "!", "h264parse",
        "config-interval=-1", "!", "video/x-h264,stream-format=byte-stream,alignment=au",
        "!", "fdsink", "fd=1", "sync=false",
    ].into_iter().map(str::to_owned));
    args
}

// Owns the process even on an unexpected error from try_wait or pipe setup.
struct CaptureProcess(Child);
impl Drop for CaptureProcess {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn read_bounded(pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    pipe.take(MAX_OUTPUT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_OUTPUT {
        return Err(io::Error::other("GStreamer probe output exceeded its safety limit"));
    }
    Ok(data)
}

pub(super) fn run(node: u32, remote: OwnedFd, stop: &AtomicBool) -> io::Result<Evidence> {
    run_capture(node, Some(remote), stop)
}

/// Use the isolated PipeWire socket inherited from the private KDE launcher.
/// The caller must keep the validated private Wayland capture owner alive.
pub(super) fn run_private(node: u32, stop: &AtomicBool) -> io::Result<Evidence> {
    run_capture(node, None, stop)
}

fn run_capture(node: u32, remote: Option<OwnedFd>, stop: &AtomicBool) -> io::Result<Evidence> {
    let private = remote.is_none();
    let mut command = Command::new("gst-launch-1.0");
    if private {
        command.env("GST_GL_WINDOW", "wayland");
    }
    let mut process = CaptureProcess(command
        .args(pipeline(node, !private))
        .env("GST_GL_PLATFORM", "egl")
        .env("GST_GL_API", "opengl3")
        .env("GST_DEBUG_NO_COLOR", "1")
        .env_remove("GST_DEBUG_FILE")
        .env("GST_DEBUG", "2,glupload:7,nvencoder:7")
        .stdin(remote.map(Stdio::from).unwrap_or_else(Stdio::null))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn().map_err(|e| io::Error::other(format!("cannot start gst-launch-1.0: {e}")))?);
    let stdout = process.0.stdout.take().ok_or_else(|| io::Error::other("missing GStreamer stdout"))?;
    let stderr = process.0.stderr.take().ok_or_else(|| io::Error::other("missing GStreamer stderr"))?;
    let encoded = thread::spawn(move || read_bounded(stdout));
    let trace = thread::spawn(move || read_bounded(stderr));
    let deadline = Instant::now() + DEADLINE;
    let result = loop {
        if stop.load(Ordering::Acquire) {
            let why = if private { "private KDE capture cancelled" } else { "capture cancelled or portal permission revoked" };
            break Err(io::Error::new(io::ErrorKind::Interrupted, why));
        }
        match process.0.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Err(e) => break Err(e),
            Ok(None) if Instant::now() >= deadline => {
                let why = if private {
                    "private KDE capture-to-encode did not drain; keep a window repainting inside the private desktop"
                } else {
                    "capture-to-encode did not drain; move a window while probing"
                };
                break Err(io::Error::new(io::ErrorKind::TimedOut, why));
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
        }
    };
    drop(process);
    let trace = trace.join().map_err(|_| io::Error::other("GStreamer trace reader panicked"))??;
    let encoded = encoded.join().map_err(|_| io::Error::other("GStreamer output reader panicked"))??;
    let trace = String::from_utf8_lossy(&trace);
    let details = || {
        trace.lines().filter(|line| line.contains("ERROR") || line.contains("WARN"))
            .rev().take(5).collect::<Vec<_>>().join("\n")
    };
    let status = result.map_err(|e| io::Error::new(e.kind(), format!("{e}\n{}", details())))?;
    if !status.success() {
        return Err(io::Error::other(format!("GStreamer capture/encode failed ({status})\n{}", details())));
    }
    let imports = assess_trace(&trace, private).map_err(|e| io::Error::other(format!("{e}\n{}", details())))?;
    let (access_units, startup_and_delta) = inspect_h264(&encoded);
    if !startup_and_delta || access_units != FRAMES {
        return Err(io::Error::other(format!(
            "NVENC emitted {access_units}/{FRAMES} access units, with startup and delta output={startup_and_delta}"
        )));
    }
    Ok(Evidence { imports, encoded_bytes: encoded.len() })
}

// 1.28's uploader may negotiate GLMemory and still upload via raw data.
// Accept only successful imports for the actual captured frames. Framework
// traces are a diagnostic, not a contract for a future serving backend.
fn assess_trace(trace: &str, require_cuda_gl: bool) -> io::Result<usize> {
    let mut imports = 0;
    let mut encoder_traced = false;
    let mut cuda_gl_registration = false;
    for line in trace.lines() {
        if line.contains("nvencoder") {
            encoder_traced = true;
            if line.contains("registering gl buffer ") && line.ends_with(" to CUDA") {
                cuda_gl_registration = true;
            }
            if line.contains("system copy") || line.contains("GL interop failed")
                || (require_cuda_gl && line.contains("Couldn't register gl buffer"))
            {
                return Err(io::Error::other("NVENC used or attempted a system-memory copy"));
            }
        }
        if !line.contains("glupload") { continue; }
        if let Some((method, _)) = line.split_once("uploader ").and_then(|(_, suffix)| suffix.split_once(" returned 1, buffer: ")) {
            match method {
                "DirectDmabuf" | "DirectDmabufExternal" | "Dmabuf" => imports += 1,
                _ => return Err(io::Error::other(format!("non-DMA-BUF OpenGL upload method: {method}"))),
            }
        }
    }
    if imports < FRAMES || !encoder_traced {
        return Err(io::Error::other(format!("incomplete GPU-path trace: {imports}/{FRAMES} DMA-BUF imports, NVENC traced={encoder_traced}")));
    }
    // GStreamer 1.28 nvencoder logs the registration attempt, not a
    // success marker. Require encoded output separately and reject any
    // registration failure or CPU copy. A recycled GL buffer need not be
    // registered again for every frame.
    if require_cuda_gl && !cuda_gl_registration {
        return Err(io::Error::other("missing NVENC CUDA/OpenGL buffer registration trace"));
    }
    Ok(imports)
}

fn inspect_h264(data: &[u8]) -> (usize, bool) {
    let (mut sps, mut pps, mut idr, mut delta) = (false, false, false, false);
    let mut access_units = 0;
    for bytes in data.windows(5) {
        if bytes[..3] != [0, 0, 1] || bytes[3] & 0x80 != 0 { continue; }
        match bytes[3] & 31 {
            7 => sps = true,
            8 => pps = true,
            5 if sps && pps => idr = true,
            1 if idr => delta = true,
            9 => access_units += 1,
            _ => (),
        }
    }
    (access_units, delta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_raw_video_off_the_process_pipes() {
        let args = pipeline(42, true);
        assert_eq!(&args[..5], &["-q", "pipewiresrc", "path=42", "num-buffers=12", "fd=0"]);
        assert!(args.iter().any(|a| a == DMABUF));
        assert!(args.iter().any(|a| a == GL));
        assert!(args.iter().any(|a| a == "nvh264enc"));
        assert!(args.iter().any(|a| a.starts_with("video/x-h264")));
        assert!(!args.iter().any(|a| matches!(a.as_str(), "videoconvert" | "gldownload" | "x264enc")));
    }

    #[test]
    fn private_kde_opens_the_inherited_pipewire_socket_not_stdin() {
        let portal = pipeline(42, true);
        let private = pipeline(42, false);
        assert_eq!(&private[..5], &["-q", "pipewiresrc", "path=42", "num-buffers=12", "do-timestamp=true"]);
        assert!(!portal.iter().any(|a| a == "glshader"));
        assert!(private.windows(5).any(|a| a == ["glshader", "!", GL, "!", "nvh264enc"]));
        assert!(!private.iter().any(|a| matches!(a.as_str(), "gldownload" | "videoconvert")));
    }

    #[test]
    fn private_kde_requires_positive_cuda_gl_evidence_and_no_fallback() {
        let imports = "LOG glupload uploader DirectDmabuf returned 1, buffer: 0xabc\n".repeat(FRAMES);
        let incomplete = imports + "DEBUG nvencoder capability\n";
        assert!(assess_trace(&incomplete, true).is_err());
        let complete = incomplete + "LOG nvencoder registering gl buffer 9 to CUDA\n";
        assert_eq!(assess_trace(&complete, true).unwrap(), FRAMES);
        for fallback in ["Couldn't register gl buffer 9", "GL interop failed", "Not a CUDA buffer, system copy"] {
            assert!(assess_trace(&format!("{complete}ERROR nvencoder {fallback}"), true).is_err());
        }
    }

    #[test]
    fn refuses_missing_imports_and_even_one_cpu_fallback() {
        let import = "LOG glupload uploader DirectDmabuf returned 1, buffer: 0xabc\n";
        let complete = "DEBUG nvencoder capability\n".to_owned() + &import.repeat(FRAMES);
        assert_eq!(assess_trace(&complete, false).unwrap(), FRAMES);
        assert!(assess_trace(&import.repeat(FRAMES), false).is_err());
        assert!(assess_trace(&complete.replacen("returned 1", "returned 2", 1), false).is_err());
        assert!(assess_trace(&(complete.clone() + "LOG glupload uploader Raw Data returned 1, buffer: 0xabc"), false).is_err());
        assert!(assess_trace(&(complete + "LOG nvencoder Not a CUDA buffer, system copy"), false).is_err());
    }

    #[test]
    fn requires_parameter_sets_and_a_delta_after_idr() {
        let data = b"\0\0\0\x01\x09x\0\0\x01\x67x\0\0\x01\x68y\0\0\x01\x65z\0\0\x01\x09x\0\0\x01\x41q";
        assert_eq!(inspect_h264(data), (2, true));
        assert!(!inspect_h264(&data[12..]).1);
        assert_eq!(inspect_h264(&data[..data.len() - 5]), (2, false));
    }
}
