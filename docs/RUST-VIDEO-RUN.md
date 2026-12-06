# Run the experimental Linux video host

The Rust host is **opt-in and video by default**. The Syzygy launcher and backend remain unchanged. Hosted checks do not establish compatibility with a real KDE portal or a phone. There is no input or automatic host discovery. Audio is separately opt-in and supports stereo Opus only.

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

3. Add the bound address manually in Moonlight. The local terminal reports `PAIR APPROVAL_ID`. Enter `approve APPROVAL_ID PIN` there, using the code on the Moonlight client. Never share the PIN or private key in a public channel. Launch the listed **Desktop** app. Its title indicates whether stereo audio was enabled.

Audio is off by default, even after granting screen capture. To opt in, append `--audio-pulse EXACT_SOURCE_NAME` to the serving command. Choose the named source deliberately (for example, a specific output monitor from `pactl list short sources`). That monitor may include audio from applications outside the shared window; this option does not obtain audio permission from the ScreenCast portal. The audio profile is 48 kHz stereo Opus with 5/10/20 ms GameStream packets and 4+2 audio FEC; it does not support surround or audio encryption. Keep the experimental host on a trusted LAN. If the selected source cannot produce PCM or the client requests an unsupported profile, playback is not acknowledged with audio enabled.

Enter `stop` or press Ctrl+C in the host terminal to stop and close the portal session. This experimental host is intended for a trusted LAN; do not expose it directly to the internet.
