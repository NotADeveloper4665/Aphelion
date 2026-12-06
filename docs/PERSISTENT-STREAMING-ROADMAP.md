# Persistent private desktops and low-latency streaming

The product goal is a private Linux desktop that stays open when its stream
drops or fails, with true sub-frame encoder output on hardware that delivers a
measurable benefit. These are roadmap goals, not current feature claims.

The first Fedora alpha and [Linux feature parity](LINUX-FEATURE-PARITY.md) without
QUIC remain the delivery gates already agreed with the maintainer. Research may
run in parallel without changing the default capture backend, Moonlight
handshake, or alpha acceptance criteria. Benchmark against alternatives after
the implementation is ready, not to substitute for it.

## Desktop lifetime separate from stream lifetime

- One private desktop has its own lifetime, identity and ownership. A client
  disconnect, reconnect, or failed stream worker must not implicitly stop KDE
  or the user's running apps. Explicit desktop shutdown ends it and cleans up
  the resources Aphelion owns. Surviving an OS reboot is not part of this claim.
- Grant input, capture and audio only to an authorized worker for that desktop;
  clean up stale grants, held keys and worker resources on stream termination.
  A reconnect must pass the existing authorization checks. Do not weaken
  authentication or bind to wider interfaces for recovery.
- Keep worker restart bounded. Make worker failure observable in the host's
  status, and leave the desktop available even if automatic retries stop.

**Acceptance:** Launch a private KDE app with identifiable unsaved state, stream
to a real client, stop the stream worker unexpectedly, and reconnect without
restarting the desktop. Verify the same app process and state, restored video,
audio and input, no stray worker or held keys, and clean explicit desktop stop.
Test a normal disconnect separately. Passing a mock restart test is not enough.

## True sub-frame sliced encoding

- First query the actual GTX 1060 driver for H.264 sub-frame readback, then time
  first slice availability versus the end of the same picture. Multiple NAL
  slices emitted only after the full picture completes do not qualify.
- If supported, prototype the encoder output path without changing the default
  or replacing the working GPU capture path. Measure polling CPU cost, bitrate,
  picture quality, pacing, loss recovery and first/last slice timings at fixed
  settings. Retain the frame-based path on unsupported configurations.
- Separate three milestones: early hardware output, sending meaningful bytes
  before the frame finishes encoding, and decoding before a full frame arrives.
  Stock Moonlight's complete-frame receiver means the first two do not prove
  the third. Keep the standard path compatible; any transport or client
  extension is a separately reviewed opt-in experiment.

**Acceptance:** Capture monotonic first-slice and frame-complete timestamps from
the hardware and independent first-packet timestamps from the sender. A real
client must decode correctly through stalls or loss at the intended settings.
Only claim a user-visible latency win after measuring time to visible output
with a compatible client, at matched quality and load.
