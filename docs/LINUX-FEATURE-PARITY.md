# Linux feature-parity acceptance

Target: a working Aphelion Linux host with the shipped user-facing Linux features
of [Syzygy at the start of this effort](https://github.com/NotADeveloper4665/Syzygy/tree/69dc18b6d602afc354f7d3bea796434150b21a33),
except QUIC. Capture the exact Syzygy reference and Aphelion candidate SHAs in
the final report. Verify what the reference actually ships; do not count
roadmap-only features or Windows/macOS paths. Do not enable Syzygy's services,
modify its configuration, or copy its credentials as part of a test.

## First deliver a usable alpha

- Run the private KDE video and input path; prove desktop audio by decoding the
  known fixture through a stock Moonlight client, not by counting UDP packets.
- On the T1600, prove the GPU-resident capture-to-NVENC path used by a streaming
  session. The standalone probe helps diagnose the path but does not close this
  criterion. Preserve a supported fallback that never silently claims zero-copy.
- Validate clean Fedora RPM install and launch. Distribution remains gated by the
  repository's licensing, dependency and release checks. Report which results
  came from hosted CI and which required the actual T1600.
- Ship a first alpha before comparing feature behavior or performance.

## Evidence required before claiming parity

| Area | Verify on matched setups after the alpha |
| --- | --- |
| Discovery and access | App list and launch, reconnect/resume, PIN and six-word enrollment, permissions and saved client lifecycle, and any shipped Linux tailnet enrollment behavior. Never expose pairing material in logs. |
| Desktop and capture | Existing supported physical desktop capture paths and private displayless KDE, virtual-monitor behavior, streamed app lifecycle, and session cleanup. Distinguish login-required features from headless ones. |
| Media | Shipped Linux encoder/backend and codec combinations, supported resolutions and framerates, audio modes and routing, fallback, recovery, stable frame/GPU allocation, and non-QUIC WAN behavior. Only claim backend parity for combinations with real evidence. |
| Remote input | Keyboard and mouse, plus the input devices and modes actually shipped by the reference on Linux. Verify delivered events in the correct desktop, release state on disconnect, and isolation. |
| Host operations | Fedora install/update/uninstall, CLI controls, background lifecycle, configuration and diagnostics, and other actually shipped host operations. Do not equate a missing command with a missing feature if a supported equivalent exists and is documented. |
| Compatibility and stability | Stock Moonlight and relevant Eclipse/Occultation flows; repeated starts/stops, sustained loopback, loss/jitter recovery, and consistent cleanup. Keep feature acceptance distinct from performance results. |

Treat this table as an inventory checklist, not evidence. Extend it with
individual reference features, exact source/command references, and recorded
result links. A missing row, missing device/backend, or untested client flow
stays open rather than being marked equivalent. Confirm scope before changing
RTSP/ENet handshake behavior, capture backends, or Fedora system dependencies.
