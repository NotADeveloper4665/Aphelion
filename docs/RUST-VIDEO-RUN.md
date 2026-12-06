# Run the experimental Linux video host

The Rust host is **opt-in and video by default**. The Syzygy launcher and backend remain unchanged. Hosted checks do not establish compatibility with a real KDE portal or a phone. Automatic host discovery is off by default. Keyboard/pointer and audio are separately opt-in. Audio supports stereo Opus only.

Requirements: a local Linux desktop session with the ScreenCast portal, GStreamer with the PipeWire source plugin, FFmpeg with libx264, and the libopus runtime. Run the host as the desktop user, not with sudo.

1. Initialize an empty private state directory with your own RSA host certificate (DER) and matching PKCS#8 RSA private key (DER):

   ```sh
   ./bin/aphelion-video-host init "$HOME/.local/state/aphelion-rust-video" CERT.der KEY.pkcs8.der
   ```

2. In a local terminal, bind to a concrete address on the host. Use a different pair of ports if another host already owns these:

   ```sh
   ./bin/aphelion-video-host serve-portal "$HOME/.local/state/aphelion-rust-video" HOST_LAN_IP 47989 47984
   ```

   The desktop chooser asks which monitor or window to share. No grant is restored from disk. Denial, cancellation, or revocation does not fall back to another capture source. Keep the terminal open. For a deliberately preauthorized capture, use the lower-level `serve` command shown by `--help`.

3. Add the bound address manually in Moonlight, or explicitly opt in to LAN discovery with `--mdns-interface=IFNAME` when starting the host. The selected interface must be up, support multicast, and own the exact private IPv4 bind address. With Avahi running, Aphelion publishes Moonlight's [`_nvstream._tcp.local` service](https://github.com/moonlight-stream/moonlight-qt/blob/master/app/backend/computermanager.cpp) only on that interface. Its temporary discovery name does not include your computer name. It does not advertise IPv6, other networks, or any pairing information, and it withdraws the service on a normal stop or when the selected interface/address changes. If Avahi is unavailable, add the address manually. The local terminal reports `PAIR APPROVAL_ID`. Enter `approve APPROVAL_ID PIN` there, using the code on the Moonlight client. Never share the PIN or private key in a public channel. Launch the listed **Desktop** app. Its title indicates whether stereo audio was enabled.

Software H.264 is the default. To try NVIDIA encoding, first run `./bin/aphelion-video-host probe-nvenc`. It uses generated pixels, opens no listener, and requests no desktop access. If it succeeds, append `--encoder=nvenc` to either serve command (or add it as a string in the supervisor's `APHELION_NATIVE_ARGS` array). FFmpeg must include [`h264_nvenc`](https://ffmpeg.org/doxygen/7.1/nvenc__h264_8c_source.html), and a supported NVIDIA GPU and driver must be accessible. The launcher fails rather than switching to software if the device probe fails. Each launch then verifies the actual resolution, frame rate, bitrate, and captured input by producing the initial H.264 IDR on the retained encoder before accepting RTSP PLAY. Capture still uses CPU-visible BGRA frames. This is not zero-copy, and the Linux NVIDIA/KDE/phone combination has not been verified on physical hardware.

Native video spreads each frame's UDP packets over a short window on its own media thread. The planned window uses the negotiated bitrate, packet bytes including FEC, and the video frame period; it never exceeds half a frame period or 6 ms. Small frames can be sent immediately. No packets queue across frames, and the same wire bytes and packet order go to Moonlight. This is burst smoothing, not a network bandwidth cap or a measured end-to-end latency improvement.

When a connected Moonlight client asks for a fresh keyframe after losing its picture, the native host restarts only that stream's selected encoder and sends a fresh H.264 IDR on the existing stream. It keeps one pending request and waits at least half a second between encoder restarts. An encoder that fails to restart ends the affected session rather than switching encoders. Hosted recovery is verified on software H.264; real-network recovery time and NVIDIA recovery are unmeasured.

Audio is off by default, even after granting screen capture. To opt in, append `--audio-pulse EXACT_SOURCE_NAME` to the serving command. Choose the named source deliberately (for example, a specific output monitor from `pactl list short sources`). That monitor may include audio from applications outside the shared window; this option does not obtain audio permission from the ScreenCast portal. The audio profile is 48 kHz stereo Opus with 5/10/20 ms GameStream packets and 4+2 audio FEC; it does not support surround or audio encryption. Keep the experimental host on a trusted LAN. If the selected source cannot produce PCM or the client requests an unsupported profile, playback is not acknowledged with audio enabled.

Keyboard and relative mouse are off by default. Add `--input` only to `serve-portal` to explicitly request both devices in the local RemoteDesktop chooser along with the monitor/window. The grant can permit controlling the desktop beyond a selected window; approve it only if you trust the paired client. Only one live playing launch controls the desktop. No grant is stored or restored, and there is no global input fallback. Supported inputs are normalized basic keys, relative motion, and standard mouse buttons (not clipboard, touch, gamepads, or absolute pointer). Hosted software checks do not prove your KDE compositor implements the input calls.

Enter `stop` or press Ctrl+C in the host terminal to stop and close the portal session. This experimental host is intended for a trusted LAN; do not expose it directly to the internet.
