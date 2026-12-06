# Fedora 44 x86_64 alpha package

This packages the native video host and the private KDE launcher. It does not
package the old Syzygy-backed supervisor, start a service, change the existing
KDE session, open a firewall, or enable a third-party package repository.

## Before creating an artifact

The maintainer must approve and commit these inputs, following
[the project's licensing audit](../../docs/LICENSING-AND-ATTRIBUTION-AUDIT.md):

- Root `LICENSE`: the actual Aphelion license text. Syzygy's license is not
  a substitute for an Aphelion licensing decision.
- `packaging/fedora/license.spdx`: a one-line Fedora-compatible SPDX
  expression covering the package, including linked dependencies as applicable.
- `packaging/fedora/REDISTRIBUTION.md`: reviewed inherited code, bundled
  assets, third-party Rust dependencies, notices, and source obligations;
  required texts/notices must be retained in the source and included in the
  shipped documentation as required. Update the spec's `%license` entries if
  the review identifies additional required files.
- Root `Cargo.lock`: the resolved workspace lockfile used for the build.
  The release preparation generates neither a license nor a new lockfile.

The GitHub workflow builds from the selected committed revision using Fedora
44 x86_64, installs the resulting binary RPM in an ephemeral Fedora runner,
and checks the commands and host identity initialization. Normal CI generates
a lockfile only when missing and uses a CI-only metadata marker, which does
not grant a license. It uploads no packages. After review, run the workflow
with `distribute` selected to upload the built binary RPM and SRPM together. The SRPM contains an offline
Cargo source bundle with the locked dependencies. The workflow does not create
a GitHub Release or push a tag.

## Install and run after CI passes

On Fedora 44 x86_64 with a working encoder:

```sh
sudo dnf install ./aphelion-*.x86_64.rpm
aphelion-kde --help
aphelion-kde --tailscale --phrase-pair
```

The installed launcher resolves the native host without a source checkout.
Tailscale, NVIDIA's driver and an available `nvh264enc` GStreamer element
remain host-provided and are not auto-installed. Running with `--encoder
gst-x264` instead requires an installed `x264enc` GStreamer element.
Optional audio needs the host's `pipewire-pulse` executable
(`pipewire-pulseaudio`), `pactl` (`pulseaudio-utils`), and FFmpeg with Pulse
input support. The optional zero-copy diagnostic needs GStreamer EGL/GL and
NVENC support plus Konsole for its repaint stimulus. These are feature
prerequisites, not packages the launcher installs.
The build and install smoke test does not prove GPU access, codec support, or
successful video/audio playback. Run those checks on the intended Fedora host.

The routine CI package uses a development prerelease version. Before uploading
an alpha RPM, commit `packaging/fedora/ALPHA-VALIDATION.md` with the maintainer's
reviewed evidence for private KDE audio, the production no-CPU-copy video path
on the target GPU, and the Fedora install smoke test. The standalone DMA-BUF
probe alone is not evidence that production streaming is zero-copy.
