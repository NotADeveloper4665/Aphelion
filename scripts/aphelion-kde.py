#!/usr/bin/env python3
"""Boot one private KWin/Plasma session and an Aphelion video host."""
import argparse
from contextlib import nullcontext
import fcntl
import ipaddress
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

REPO = Path(__file__).resolve().parents[1]
PROGRAMS = ("dbus-run-session", "dbus-update-activation-environment", "kwin_wayland",
            "plasmashell", "Xwayland", "pipewire", "wireplumber", "kbuildsycoca6", "openssl")
CLEARED = ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "XAUTHORITY",
           "DBUS_SESSION_BUS_ADDRESS", "DBUS_SESSION_BUS_PID",
           "PULSE_SERVER", "PULSE_RUNTIME_PATH", "PIPEWIRE_REMOTE",
           "PIPEWIRE_RUNTIME_DIR", "PIPEWIRE_CONFIG_DIR", "KWIN_DRM_DEVICES",
           "XDG_SESSION_ID", "SESSION_MANAGER", "XDG_SEAT", "XDG_VTNR",
           "KWIN_WAYLAND_NO_PERMISSION_CHECKS",
           # KDE otherwise tries to chown the private service cache to the sudo caller.
           "SUDO_UID", "SUDO_GID", "SUDO_USER", "SUDO_COMMAND")
SOCKET = "wayland-aphelion"
AUDIO_SINK = "aphelion_kde"


def private_env(source, root):
    env = {k: v for k, v in source.items() if k not in CLEARED}
    env.update(
        APHELION_PRIVATE_KDE="1", XDG_RUNTIME_DIR=str(root),
        XDG_DATA_HOME=str(root / "data"), XDG_CONFIG_HOME=str(root / "config"),
        XDG_CACHE_HOME=str(root / "cache"), XDG_STATE_HOME=str(root / "state"),
        XDG_SESSION_TYPE="wayland", XDG_CURRENT_DESKTOP="KDE", XDG_MENU_PREFIX="plasma-",
        QT_QPA_PLATFORM="wayland",
        KWIN_COMPOSE="O2", PULSE_SERVER=f"unix:{root / 'pulse' / 'native'}",
    )
    return env


def desktop_entry(root, host, view_only):
    target = root / "data" / "applications" / "aphelion-private-kde.desktop"
    target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    # The private desktop entry grants access only in the new compositor.
    exe = str(host)
    if any(c in exe for c in '\r\n%\\`"$'):
        raise ValueError("host path contains characters unsupported by the private KWin entry")
    capabilities = "zkde_screencast_unstable_v1"
    if not view_only:
        capabilities += ",org_kde_kwin_fake_input"
    target.write_text(
        "[Desktop Entry]\nType=Application\nName=Aphelion private desktop\n"
        f'Exec="{exe}"\nNoDisplay=true\nX-KDE-Wayland-Interfaces={capabilities}\n',
        encoding="utf-8",
    )
    return target


def launch(command, *, stdin=subprocess.DEVNULL, env=None):
    return subprocess.Popen(command, stdin=stdin, env=env)


def terminate(children):
    live = [p for p in reversed(children) if p.poll() is None]
    for process in live:
        try:
            process.terminate()
        except ProcessLookupError:
            pass
    deadline = time.monotonic() + 3
    for process in live:
        try:
            process.wait(timeout=max(0.05, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=3)


def wait_for_socket(path, process):
    until = time.monotonic() + 15
    while not path.is_socket():
        if process.poll() is not None:
            raise RuntimeError(f"{Path(process.args[0]).name} exited ({process.returncode})")
        if time.monotonic() >= until:
            raise RuntimeError(f"timed out creating private {path.name} socket")
        time.sleep(0.05)


def isolate_audio_devices(root):
    config = root / "config" / "wireplumber" / "wireplumber.conf.d"
    config.mkdir(parents=True, mode=0o700, exist_ok=True)
    (config / "90-aphelion-private-audio.conf").write_text(
        "wireplumber.profiles = { main = { monitor.alsa = disabled\n"
        "monitor.bluez = disabled\nmonitor.bluez-midi = disabled\n} }\n", encoding="utf-8",
    )


def start_audio(root, children):
    pulse = launch(["pipewire-pulse"])
    children.append(pulse)
    wait_for_socket(root / "pulse" / "native", pulse)
    for arguments in (
        ["load-module", "module-null-sink", f"sink_name={AUDIO_SINK}",
         "sink_properties=device.description=Aphelion", "rate=48000",
         "channels=2", "channel_map=front-left,front-right"],
        ["set-default-sink", AUDIO_SINK],
    ):
        subprocess.run(["pactl", *arguments], check=True, timeout=10, stdout=subprocess.DEVNULL)
    sources = subprocess.check_output(["pactl", "list", "short", "sources"], text=True, timeout=10)
    if not any(line.split()[1:2] == [f"{AUDIO_SINK}.monitor"] for line in sources.splitlines()):
        raise RuntimeError("private audio monitor did not appear")
    print("Audio: private KDE stereo output (no host microphone)", flush=True)
    return pulse


def desktop(root, config):
    # The compositor provides its own Wayland display to the child. Never import
    # these variables into the user's shared systemd manager.
    if os.getenv("WAYLAND_DISPLAY") != SOCKET:
        raise RuntimeError("KWin did not supply the expected private Wayland display")
    activation = [k for k in ("WAYLAND_DISPLAY", "DISPLAY", "XAUTHORITY", "XDG_RUNTIME_DIR",
                              "XDG_CURRENT_DESKTOP", "XDG_SESSION_TYPE", "QT_QPA_PLATFORM") if k in os.environ]
    subprocess.run(["dbus-update-activation-environment", *activation], check=True, timeout=15)
    children = []
    try:
        plasma = launch(["plasmashell"])
        children.append(plasma)
        if config["application"]:
            children.append(launch(config["application"]))
        with open(root / "control", "r+b", buffering=0) as control:
            host = launch(config["host_args"], stdin=control)
            children.append(host)
            while host.poll() is None:
                if plasma.poll() is not None:
                    raise RuntimeError(f"private plasmashell exited ({plasma.returncode})")
                time.sleep(0.1)
            return host.returncode
    finally:
        terminate(children)


def session(root, config):
    children = []
    try:
        subprocess.run(["kbuildsycoca6", "--noincremental"], timeout=30, check=True)
        if config["audio"]:
            isolate_audio_devices(root)
        pipewire = launch(["pipewire"])
        children.append(pipewire)
        wait_for_socket(root / "pipewire-0", pipewire)
        wireplumber = launch(["wireplumber"])
        children.append(wireplumber)
        pulse = start_audio(root, children) if config["audio"] else None
        cmd = [sys.executable, str(Path(__file__).resolve()), "--internal", "desktop"]
        runner = root / "aphelion-desktop"
        runner.write_text("#!/bin/sh\nexec " + shlex.join(cmd) + "\n", encoding="utf-8")
        runner.chmod(0o700)
        width, height = config["size"]
        kwin = launch(["kwin_wayland", "--virtual", "--width", str(width), "--height", str(height),
                       "--output-count", "1", "--socket", SOCKET, "--xwayland", "--no-lockscreen",
                       "--no-global-shortcuts", "--exit-with-session", str(runner)])
        children.append(kwin)
        while kwin.poll() is None:
            for component in (pipewire, wireplumber, pulse):
                if component is None:
                    continue
                if component.poll() is not None:
                    raise RuntimeError(f"private {component.args[0]} exited ({component.returncode})")
            time.sleep(0.1)
        status = root / "desktop-status"
        return int(status.read_text()) if status.is_file() else (kwin.returncode or 2)
    finally:
        terminate(children)


def internal(stage):
    root = Path(os.environ["XDG_RUNTIME_DIR"])
    if os.getenv("APHELION_PRIVATE_KDE") != "1" or not root.name.startswith("aphelion-kde.") or root.stat().st_mode & 0o077:
        raise RuntimeError("invalid private KDE wrapper")
    config = json.loads((root / "launch.json").read_text(encoding="utf-8"))
    if stage == "session":
        return session(root, config)
    result = 1
    try:
        result = desktop(root, config)
        return result
    finally:
        (root / "desktop-status").write_text(str(result), encoding="ascii")


def relay_console(control):
    # Use an OS read, not Python's buffered stdin, so interpreter exit cannot
    # deadlock on a daemon thread. Any one command is far smaller than PIPE_BUF.
    line = bytearray()
    overflow = False
    try:
        while data := os.read(0, 512):
            for byte in data:
                if byte != 10:
                    if len(line) < 511:
                        line.append(byte)
                    else:
                        overflow = True
                    continue
                command = bytes(line).strip()
                line.clear()
                if not overflow and (command == b"stop" or command.startswith(b"approve ")):
                    try:
                        fd = os.open(control, os.O_WRONLY | os.O_NONBLOCK | os.O_CLOEXEC)
                        try:
                            os.write(fd, command + b"\n")
                        finally:
                            os.close(fd)
                    except OSError:
                        print("Private KDE is not accepting terminal commands yet.", file=sys.stderr)
                overflow = False
    except OSError:
        return


def parse_size(value):
    match = re.fullmatch(r"(\d{3,4})x(\d{3,4})", value)
    if not match:
        raise ValueError("size must be WIDTHxHEIGHT")
    width, height = map(int, match.groups())
    if width < 320 or width > 3840 or height < 320 or height > 2160 or width % 2 or height % 2:
        raise ValueError("size requires even dimensions from 320x320 through 3840x2160")
    return width, height


def private_state(directory):
    if directory.is_symlink():
        raise ValueError("state directory cannot be a symlink")
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    meta = directory.stat()
    if not directory.is_dir() or meta.st_uid != os.geteuid() or meta.st_mode & 0o077:
        raise ValueError("state directory must be private and owned by you")
    return directory.resolve()


def initialize_identity(host, state, root):
    if (state / "server.identity").is_file():
        return
    key = root / "key.pem"
    cert = root / "cert.pem"
    key_der = root / "key.der"
    cert_der = root / "cert.der"
    subprocess.run(["openssl", "req", "-new", "-newkey", "rsa:2048", "-x509", "-sha256",
                    "-nodes", "-days", "825", "-subj", "/CN=Aphelion Headless",
                    "-keyout", key, "-out", cert], check=True, timeout=20, stderr=subprocess.DEVNULL)
    subprocess.run(["openssl", "x509", "-in", cert, "-outform", "DER", "-out", cert_der],
                   check=True, timeout=10)
    subprocess.run(["openssl", "pkcs8", "-topk8", "-nocrypt", "-in", key, "-outform", "DER",
                    "-out", key_der], check=True, timeout=10)
    subprocess.run([host, "init", state, cert_der, key_der], check=True, timeout=10)
    for path in (key, cert, key_der, cert_der):
        path.unlink()


def main():
    if len(sys.argv) == 3 and sys.argv[1] == "--internal" and sys.argv[2] in ("session", "desktop"):
        return internal(sys.argv[2])
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tailscale", action="store_true")
    parser.add_argument("--view-only", action="store_true")
    parser.add_argument("--phrase-pair", action="store_true")
    parser.add_argument("--audio", action="store_true", help="stream the private KDE stereo output")
    parser.add_argument("--probe-zero-copy", action="store_true",
                        help="test private KDE DMA-BUF import without opening host ports")
    parser.add_argument("--gpu-capture", action="store_true",
                        help="require GPU-resident DMA-BUF capture with NVENC (private KDE only)")
    parser.add_argument("--encoder", choices=("gst-nvenc", "gst-x264"), default="gst-nvenc")
    parser.add_argument("--size", default="1280x720")
    parser.add_argument("--http", type=int, default=48989)
    parser.add_argument("--https", type=int, default=48984)
    parser.add_argument("--state", type=Path, default=Path.home() / ".local/state/aphelion-headless")
    parser.add_argument("--host", type=Path, default=REPO / "target/debug/aphelion-video-host")
    parser.add_argument("application", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if os.geteuid() == 0:
        raise ValueError("run private KDE as your normal user, not root")
    if args.gpu_capture and (args.probe_zero_copy or args.encoder != "gst-nvenc"):
        parser.error("--gpu-capture is for streaming with gst-nvenc; use --probe-zero-copy separately")
    if args.probe_zero_copy and (args.tailscale or args.phrase_pair or args.audio or args.encoder != "gst-nvenc"):
        raise ValueError("the NVENC probe cannot open host ports, enable pairing, or run audio")
    application = args.application[1:] if args.application[:1] == ["--"] else args.application
    required = PROGRAMS + (("pipewire-pulse", "pactl") if args.audio else ())
    if args.probe_zero_copy and not application:
        required += ("konsole",)
    missing = [p for p in required if shutil.which(p) is None]
    if missing:
        raise RuntimeError("missing headless programs: " + ", ".join(missing) + " (nothing was installed)")
    if not all(0 <= p <= 65535 for p in (args.http, args.https)) or (args.http == args.https != 0):
        raise ValueError("invalid or conflicting port numbers")
    size = parse_size(args.size)
    ip = "127.0.0.1"
    if args.tailscale:
        if args.http == 0 or args.https == 0:
            raise ValueError("Tailscale mode requires nonzero ports")
        ip = subprocess.check_output(["tailscale", "ip", "-4"], timeout=10, text=True).strip()
        if ipaddress.ip_address(ip) not in ipaddress.ip_network("100.64.0.0/10"):
            raise ValueError("expected the local Tailscale IPv4 address")
    host = args.host.resolve(strict=True)
    if not host.is_file() or not os.access(host, os.X_OK):
        raise ValueError("specified Aphelion host is not executable")
    state = None if args.probe_zero_copy else private_state(args.state)
    with (open(state / "launcher.lock", "a+b") if state else nullcontext()) as lock:
        if lock is not None:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with tempfile.TemporaryDirectory(prefix="aphelion-kde.") as tmp:
            root = Path(tmp)
            if state is not None:
                initialize_identity(host, state, root)
            os.mkfifo(root / "control", 0o600)
            desktop_entry(root, host, args.view_only or args.probe_zero_copy)
            if args.probe_zero_copy:
                host_args = [str(host), "probe-kde-dmabuf-nvenc"]
                if not application:
                    # KWin subscribes to changes. A visibly changing window keeps the
                    # probe reproducible without automating the user's actual desktop.
                    paint = "import time\nfor n in range(800):\n    print('Aphelion hardware probe', n, flush=True)\n    time.sleep(0.05)"
                    application = ["konsole", "--separate", "-e", sys.executable, "-u", "-c", paint]
            else:
                host_args = [str(host), "serve-kde", str(state), ip, str(args.http), str(args.https),
                             f"--encoder={args.encoder}"]
                if not args.view_only:
                    host_args.append("--input")
                if args.phrase_pair:
                    host_args.append("--phrase-pair")
                if args.audio:
                    host_args.append("--kde-audio")
                if args.gpu_capture:
                    host_args.append("--gpu-capture")
            (root / "launch.json").write_text(json.dumps(dict(size=size, host_args=host_args,
                application=application, audio=args.audio)), encoding="utf-8")
            if args.tailscale:
                print(f"Add PC in Moonlight: {ip}:{args.http}", flush=True)
            if args.phrase_pair and sys.stdout.isatty():
                print("Aphelion's six-word pairing phrase:", flush=True)
                subprocess.run([host, "pair-phrase", state], check=True, timeout=10)
            print("Starting a private KDE desktop. To exit, type stop or press Ctrl+C.", flush=True)
            thread = threading.Thread(target=relay_console, args=(root / "control",), daemon=True)
            thread.start()
            stage = ["dbus-run-session", "--", sys.executable, str(Path(__file__).resolve()), "--internal", "session"]
            process = subprocess.Popen(stage, env=private_env(os.environ, root), stdin=subprocess.DEVNULL, start_new_session=True)
            try:
                return process.wait()
            finally:
                try:
                    os.killpg(process.pid, signal.SIGTERM)
                except ProcessLookupError:
                    returncode = process.poll()
                    if returncode is None:
                        raise
                try:
                    process.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    pass
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.wait(timeout=4)


if __name__ == "__main__":
    os.umask(0o077)
    def stop(signum, _frame):
        raise KeyboardInterrupt
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGHUP, stop)
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        print(f"aphelion-kde: {error}", file=sys.stderr)
        sys.exit(2)
