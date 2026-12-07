Name:           aphelion
Version:        0.1.0~@APHELION_CHANNEL@
Release:        1.git@APHELION_REVISION@%{?dist}
Summary:        Aphelion game-streaming host for a private KDE desktop
License:        @APHELION_LICENSE@
URL:            https://github.com/NotADeveloper4665/Aphelion
Source0:        %{name}-source.tar.gz
ExclusiveArch:  x86_64

BuildRequires:  cargo
BuildRequires:  cmake
BuildRequires:  gcc
BuildRequires:  gcc-c++
BuildRequires:  make
BuildRequires:  pkgconfig(opus)
Requires:       /usr/bin/dbus-run-session
Requires:       /usr/bin/dbus-update-activation-environment
Requires:       /usr/bin/gst-launch-1.0
Requires:       /usr/bin/gst-inspect-1.0
Requires:       /usr/bin/kbuildsycoca6
Requires:       /usr/bin/kwin_wayland
Requires:       /usr/bin/openssl
Requires:       /usr/bin/plasmashell
Requires:       /usr/bin/Xwayland
Requires:       python3
Requires:       pipewire
Requires:       pipewire-gstreamer
Requires:       wireplumber
Requires:       gstreamer1-plugins-base
Requires:       gstreamer1-plugins-good
Requires:       gstreamer1-plugins-bad-free

%description
Aphelion's native Moonlight-compatible host and private KDE launcher.
The package does not start a host or alter the logged-in desktop, firewall,
or system services. The chosen H.264 encoder must already work on the host.

%prep
%autosetup -n aphelion-source

%build
CARGO_PROFILE_RELEASE_DEBUG=1 cargo build --release --locked --offline -p aphelion-streamer --bin aphelion-video-host

%install
install -Dpm0755 target/release/aphelion-video-host %{buildroot}%{_bindir}/aphelion-video-host
install -Dpm0755 scripts/aphelion-kde.py %{buildroot}%{_libexecdir}/aphelion/aphelion-kde.py
install -Dpm0755 packaging/fedora/aphelion-kde %{buildroot}%{_bindir}/aphelion-kde
install -Dpm0644 streamer/src/phrase_words/LICENSE %{buildroot}%{_licensedir}/%{name}/BIP39-LICENSE

cp -a THIRD-PARTY-RUST %{buildroot}%{_licensedir}/%{name}/THIRD-PARTY-RUST

%files
%license %{_licensedir}/%{name}/THIRD-PARTY-RUST
%license %{_licensedir}/%{name}/BIP39-LICENSE
%if @APHELION_DISTRIBUTABLE@
%license LICENSE
%license packaging/fedora/REDISTRIBUTION.md
%endif
%doc docs/HEADLESS-STREAMING.md
%{_bindir}/aphelion-video-host
%{_bindir}/aphelion-kde
%{_libexecdir}/aphelion/
