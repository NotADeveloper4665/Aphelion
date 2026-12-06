# Run Aphelion headless from SSH

This is an opt-in, video-only Aphelion host. It never shares the physical KDE
desktop, does not use a Wayland portal, and does not start, stop, or reconfigure
Syzygy. It does not implement zero-copy, remote keyboard/mouse, or audio.
It reuses the standard authenticated Aphelion host and its existing private
PipeWire source support. By default, only localhost can connect.

## Try a remote connection with no virtual desktop dependencies

Requirements on the host: the built `aphelion-video-host` binary, PipeWire,
WirePlumber, GStreamer with `videotestsrc` and `pipewiresink`, OpenSSL, jq, and
the ordinary shell/Linux tools checked by the script. Tailscale must already be
connected on the host and Moonlight device. The script never installs packages,
opens a firewall, changes Tailscale policy, or uses router port forwarding.

From the repository on T1600:

```sh
cargo build -p aphelion-streamer --bin aphelion-video-host
bash scripts/aphelion-headless.sh --test-pattern --tailscale
```

Enter the printed Tailscale IP and port (default `48989`) in Moonlight's
**Add PC**. Set Moonlight to 720p, 60 FPS, and H.264. If Moonlight shows a PIN,
wait for the terminal to print `PAIR ID` and enter `approve ID PIN` using the
actual values. Launch the Desktop tile: it should show color bars. This is
evidence of remote reachability and playback, not desktop capture. Use a
private Tailscale connection that allows traffic between both devices; the
launcher binds only to Tailscale's IPv4, with no public binding. Routine manual
restarts keep the separate identity and paired devices in
`~/.local/state/aphelion-headless`. Enter `stop` in the SSH terminal when done.

## Use the six-word Syzygy Pair option

On Eclipse or Occultation, enable phrase pairing when you start the host:

```sh
bash scripts/aphelion-headless.sh --tailscale --phrase-pair -- xterm
```

The launcher prints a separate generated **Aphelion** phrase in an interactive
terminal. Choose **Syzygy Pair** on the Aphelion host tile and enter those six
words. It does not read or reuse Syzygy's phrase and does not auto-authorize
devices on the tailnet. Legacy PIN pairing stays available. The generated phrase
is kept in the owner-only headless state directory; treat it like a password.
Read it in a separate local terminal with `aphelion-video-host pair-phrase STATE_DIR`.
Omitting `--phrase-pair` stops accepting the phrase without removing already
paired certificates.

Compatibility uses the v2 Syzygy scrypt/HMAC and signed certificate challenge.
It is not a PAKE: a captured transcript permits offline guessing, so use the
generated phrase and keep the service on a trusted LAN or encrypted tailnet.
Never paste the phrase into logs or chat.

## Stream a separate virtual screen

If `Xvfb`, `xauth`, `xdpyinfo`, and GStreamer `ximagesrc` are already available,
omit `--test-pattern`. Use `--` to start one X11 application you want on
that screen. The screen is isolated from the physical session and is protected
by its own cookie. This is a virtual X11 screen, not a GPU-rendered gaming
desktop or a way to control the existing session. A bare screen can be blank;
start an X11 app to see content. For example, where XTerm is already installed:

```sh
bash scripts/aphelion-headless.sh --tailscale -- xterm
```

Set both ends to the same resolution and frame rate. The default is 1280x720 at
60 FPS; `--size` and `--fps` select another matching profile. The encoder starts
in software; `--nvenc` selects the existing CPU-memory-to-NVENC path and fails
if NVENC initialization fails. This switch does not make the display
GPU-rendered or the capture zero-copy. The launcher never switches to the
regular desktop on errors. Use `--help` for the local test and custom port options.


## Opt-in: keep raw frames out of Aphelion's encoder pipe

```sh
bash scripts/aphelion-headless.sh --tailscale --phrase-pair --gst-nvenc --test-pattern
```

With `--gst-nvenc`, one GStreamer graph converts frames to NV12 and encodes
using `nvh264enc`. The test pattern uses the existing private PipeWire source.
Without `--test-pattern`, GStreamer captures the authenticated private Xvfb
display directly: no PipeWire relay is started for that route. It scales and
paces the virtual canvas to the client's negotiated resolution and frame rate.
Only H.264 access units flow to the Rust packetizer; there is no raw-frame pipe
into FFmpeg. The encoder must initialize and produce a valid initial IDR, or
the selected path fails explicitly. Use `--gst-x264` for the same architecture
with GStreamer's x264 encoder. The script does not install missing plug-ins.
Remove the flag to return to the unchanged FFmpeg path.

This deliberately does not claim zero-copy: the headless graph still accepts
CPU-visible frames and NVENC can require an upload. For example, to stream a
Konsole window from a private display (where Konsole is already installed):

```sh
bash scripts/aphelion-headless.sh --tailscale --phrase-pair --gst-nvenc -- \
  env QT_QPA_PLATFORM=xcb konsole --separate
```
 It does not
change the consent-bound KDE/Wayland backend or the Moonlight handshake.
Encoded-arrival times are not GPU-capture timestamps, so the new path does not
report capture-to-send latency. It uses a one-second GOP instead of restarting
the encoder on a keyframe request. Hardware latency, frame ownership, and
GPU-side zero-copy stay separate acceptance gates.


## Private KDE/Plasma desktop (opt-in)

```sh
cargo build -p aphelion-streamer --bin aphelion-video-host
python3 scripts/aphelion-kde.py --tailscale --phrase-pair
```

This alternative launcher starts its own KWin compositor, one virtual display,
Plasma shell, Xwayland, D-Bus and PipeWire. Run it as the normal user, over SSH if
needed. It never attaches to the currently logged-in KDE session, does not use
a shared portal approval or global KWin bypass, and does not run Syzygy. Stop the
previous headless Aphelion instance before switching; it uses the same private
pairing store and default Tailscale address/ports. Ctrl+C or `stop` shuts down the
private session.

By default, authenticated playback sessions may send supported keyboard keys,
relative pointer movement and buttons to this private KWin compositor only. Use
`--view-only` to omit that capability, not merely to hide controls in the client.
This route does not accept absolute pointer, touch, gamepad, or microphone
forwarding. Desktop stereo output is opt-in with `--audio`. Use relative mouse mode on your client.

`--size 1920x1080` sets the virtual canvas and `--encoder gst-x264` is an explicit
software alternative to the default NVENC if the matching GStreamer element is
already installed. Pass `-- APPLICATION ARG...` to open a specific program on the
private desktop. KWin needs an accessible, working DRM render device. The script
checks commands and fails without installing anything or starting a different
desktop on error. The original Xvfb launcher remains available.

KWin provides the selected private output as a damage-driven PipeWire stream.
The private KDE graph repeats its latest real image when the desktop is idle
and immediately accepts a replacement image. The other capture routes are
unchanged. Aphelion passes only encoded H.264 through the encoder pipe. GPU-native capture, zero-copy,
and latency comparisons are separate verification targets.

### Audio from the private KDE desktop

```sh
python3 scripts/aphelion-kde.py --tailscale --audio -- konsole --separate
```

The launcher starts its own PipeWire PulseAudio server, selects a virtual stereo
output, and streams only that output's monitor through Aphelion's stereo Opus
pipeline. WirePlumber's ALSA and Bluetooth audio monitors are disabled for
this audio-enabled private instance, not in the user's regular session. The
launcher checks for `pipewire-pulse` and `pactl` without installing them. It does
not use the physical microphone, mix the physical desktop's audio, or redirect
the default output of the user's existing session. Without `--audio`, behavior
is unchanged.

### Local-only DMA-BUF/NVENC probe

```sh
python3 scripts/aphelion-kde.py --probe-zero-copy
```

The probe starts an isolated private KDE test desktop with a changing terminal
window. It opens no Aphelion network ports, creates no pairing identity, and
does not use or modify the physical desktop. It accepts the specifically selected
DMA-BUF to EGL/GL/CUDA path only when the GPU interop trace and H.264 output are
both observed; it does not fall back to software or the ordinary headless video
graph. This is a GTX 1060 hardware evidence gate, not an option that makes live
streams zero-copy. GPU-internal copies may still occur even if CPU readback is
avoided. Existing software and normal NVENC playback paths are unchanged.

### Opt in to GPU-resident capture during a private KDE stream

```sh
python3 scripts/aphelion-kde.py --tailscale --gpu-capture --audio
```

This is experimental and requires the NVENC GStreamer encoder and the
DMA-BUF/OpenGL path on the host. It keeps desktop pixels off the CPU readback
path, not necessarily free of GPU-to-GPU staging. The host requires logged
DMA-BUF import and CUDA/GL registration plus actual H.264 output. If it detects
an unsupported route or reports a CPU-copy fallback, it fails rather than
silently falling back. Start without `--gpu-capture` to use the unchanged
default. The flag is for private KDE only; it does not alter portal capture,
pairing, or Syzygy.
