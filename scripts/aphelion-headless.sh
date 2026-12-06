#!/usr/bin/env bash
# Start a separate, user-owned X11 screen and publish only that screen.
set -euo pipefail
umask 077

die() { printf 'aphelion-headless: %s\n' "$*" >&2; exit 1; }
usage() {
    cat <<'EOF'
Usage: bash scripts/aphelion-headless.sh [options] [-- APPLICATION [ARG...]]
  --phrase-pair         Enable the six-word Syzygy Pair flow with an Aphelion-only phrase.
  --test-pattern        Publish color bars without starting a virtual desktop.
  --tailscale           Bind only to this host's Tailscale IPv4 (default: loopback).
  --state DIRECTORY     Dedicated host identity/state (default: ~/.local/state/aphelion-headless).
  --host PATH           aphelion-video-host binary (default: target/debug/aphelion-video-host).
  --display :NUMBER     New private X11 display number (default: :83; fails if occupied).
  --size WIDTHxHEIGHT   Match the Moonlight resolution (default: 1280x720).
  --fps FPS             Match the Moonlight frame rate (default: 60).
  --http PORT           Manual Moonlight connection port (default: 48989).
  --https PORT          Separate TLS port (default: 48984).
  --nvenc               Use the existing FFmpeg/NVENC path (default: software FFmpeg).
  --gst-nvenc           Opt in to GStreamer capture and NVENC with an encoded-only pipe.
  --gst-x264            Opt in to GStreamer capture and x264 with an encoded-only pipe.
Video only: no remote input, audio, or capture of the existing KDE desktop.
EOF
}

# Use a distinct session bus so portal, PipeWire and WirePlumber cannot use the
# existing user's session service graph. The entry point still takes terminal stdin.
if [[ "${1:-}" == --help || "${1:-}" == -h ]]; then usage; exit 0; fi
for c in dbus-run-session bash; do command -v "$c" >/dev/null || die "missing command: $c"; done
if [[ "${APHELION_HEADLESS_PRIVATE_BUS:-}" != 1 ]]; then
    export APHELION_HEADLESS_PRIVATE_BUS=1
    exec dbus-run-session -- bash "${BASH_SOURCE[0]}" "$@"
fi
unset APHELION_HEADLESS_PRIVATE_BUS

repo="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)"
host="$repo/target/debug/aphelion-video-host"
state="${HOME:?}/.local/state/aphelion-headless"
display=:83 size=1280x720 fps=60 http=48989 https=48984 ip=127.0.0.1
tailnet=0
pattern=0
phrase_pair=0
pair_flags=()
app_pid=
encoder=()
app=()
while (($#)); do
    case "$1" in
        --phrase-pair) phrase_pair=1; pair_flags=(--phrase-pair); shift ;;
        --test-pattern) pattern=1; shift ;;
        --tailscale) tailnet=1; shift ;;
        --nvenc|--gst-nvenc|--gst-x264)
            (("${#encoder[@]}" == 0)) || die "choose exactly one encoder"
            encoder=("--encoder=${1#--}")
            shift ;;

        --) shift; (($#)) || die "missing application after --"; app=("$@"); break ;;
        --state|--host|--display|--size|--fps|--http|--https)
            (($# >= 2)) || die "missing argument for $1"
            case "$1" in
                --state) state=$2 ;;
                --host) host=$2 ;;
                --display) display=$2 ;;
                --size) size=$2 ;;
                --fps) fps=$2 ;;
                --http) http=$2 ;;
                --https) https=$2 ;;
            esac
            shift 2 ;;
        *) die "unknown argument: $1" ;;
    esac
done
direct_xvfb=0
if ((!pattern)) && [[ "${encoder[0]:-}" == --encoder=gst-* ]]; then direct_xvfb=1; fi
[[ "$display" =~ ^:([1-9][0-9]{1,3})$ ]] || die "display must be a dedicated local number from :10 through :9999"
display_num=${display#:}
[[ "$size" =~ ^([1-9][0-9]{2,3})x([1-9][0-9]{2,3})$ ]] || die "invalid --size"
width=${BASH_REMATCH[1]} height=${BASH_REMATCH[2]}
((width <= 3840 && height <= 2160 && width % 2 == 0 && height % 2 == 0)) || die "use even dimensions at most 3840x2160"
[[ "$fps" =~ ^[1-9][0-9]{0,2}$ ]] && ((fps <= 120)) || die "FPS must be 1–120"
for port in "$http" "$https"; do
    [[ "$port" =~ ^(0|[1-9][0-9]{0,4})$ ]] && ((port <= 65535)) || die "invalid port: $port"
done
[[ "$http" != "$https" || "$http" == 0 ]] || die "HTTP and HTTPS ports must differ"
[[ -x "$host" ]] || die "missing host binary: $host (build aphelion-video-host first)"
commands=(gst-launch-1.0 gst-inspect-1.0 openssl timeout flock)
elements=()
if ((!direct_xvfb)); then
    commands+=(pipewire wireplumber pw-dump jq)
    elements+=(pipewiresink)
fi
for c in "${commands[@]}"; do
    command -v "$c" >/dev/null || die "missing command: $c (nothing was installed)"
done
if ((pattern)); then
    (("${#app[@]}" == 0)) || die "an application needs the virtual screen, not --test-pattern"
    elements+=(videotestsrc)
else
    for c in Xvfb xauth xdpyinfo; do command -v "$c" >/dev/null || die "missing command: $c (nothing was installed; try --test-pattern)"; done
    elements+=(ximagesrc videoconvert)
fi
for e in "${elements[@]}"; do
    gst-inspect-1.0 "$e" >/dev/null 2>&1 || die "missing GStreamer element: $e"
done
if ((tailnet)); then
    command -v tailscale >/dev/null || die "Tailscale is not installed"
    ip="$(tailscale ip -4)" || die "Tailscale is not connected"
    [[ "$ip" =~ ^100\.(6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\.[0-9]{1,3}\.[0-9]{1,3}$ ]] || die "expected one local Tailscale IPv4 address"
    ((http != 0 && https != 0)) || die "Tailscale mode needs explicit nonzero ports"
fi

if ((!pattern)); then
    [[ ! -e "/tmp/.X${display_num}-lock" && ! -S "/tmp/.X11-unix/X$display_num" ]] || die "$display belongs to another X server; choose a different --display"
fi
[[ ! -L "$state" ]] || die "state directory must not be a symlink"
mkdir -p -- "$state"
[[ -d "$state" && -O "$state" && "$(stat -c %a -- "$state")" == 700 ]] || die "state directory must be owned by you and have mode 700"
state="$(cd -- "$state" && pwd -P)"
exec 8>"$state/launcher.lock"
flock -n 8 || die "this headless identity is already in use"

work="$(mktemp -d)"
pids=()
cleanup() {
    local rc=$?
    trap - EXIT
    if [[ -n "$app_pid" ]]; then pids+=("$app_pid"); fi
    if (("${#pids[@]}")); then
        kill -TERM "${pids[@]}" 2>/dev/null || :
        for _ in {1..25}; do
            local live=0
            for pid in "${pids[@]}"; do kill -0 "$pid" 2>/dev/null && live=1; done
            ((live)) || break
            sleep .08
        done
        kill -KILL "${pids[@]}" 2>/dev/null || :
        wait "${pids[@]}" 2>/dev/null || :
    fi
    if ((rc)); then
        for f in "$work"/{xvfb,pipewire,wireplumber,source}.log; do
            [[ ! -s "$f" ]] || { printf '== %s ==\n' "${f##*/}" >&2; tail -n 10 "$f" >&2; }
        done
    fi
    rm -rf -- "$work"
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' HUP TERM

if [[ ! -f "$state/server.identity" ]]; then
    openssl req -new -newkey rsa:2048 -x509 -sha256 -nodes -days 825 -subj '/CN=Aphelion Headless' \
        -keyout "$work/key.pem" -out "$work/cert.pem" >/dev/null 2>&1
    openssl x509 -in "$work/cert.pem" -outform DER -out "$work/cert.der"
    openssl pkcs8 -topk8 -nocrypt -in "$work/key.pem" -outform DER -out "$work/key.der"
    "$host" init "$state" "$work/cert.der" "$work/key.der" 8>&-
    rm -f -- "$work"/{key,cert}.{pem,der}
fi

if ((!pattern)); then
    auth="$work/Xauthority"
    : >"$auth"
    xauth -f "$auth" add "$display" MIT-MAGIC-COOKIE-1 "$(openssl rand -hex 16)"
    # Do not pass the real display and its authorization to the capture graph.
    export DISPLAY="$display" XAUTHORITY="$auth" XDG_SESSION_TYPE=x11
    unset WAYLAND_DISPLAY
    Xvfb "$display" -screen 0 "${size}x24" -noreset -nolisten tcp -auth "$auth" 8>&- >"$work/xvfb.log" 2>&1 &
    xvfb=$!
    pids+=("$xvfb")
    ready=0
    for _ in {1..100}; do
        kill -0 "$xvfb" 2>/dev/null || die "private X server exited"
        if timeout 1 xdpyinfo >/dev/null 2>&1; then ready=1; break; fi
        sleep .05
    done
    ((ready)) || die "private X server did not become ready"
    # The optional app sees the private display, not the physical KDE session.
    if (("${#app[@]}")); then
        "${app[@]}" </dev/null 8>&- &
        app_pid=$!
    fi
fi

if ((direct_xvfb)); then
    printf 'Capture: direct Xvfb (no PipeWire relay)\n'
    host_args=(serve-xvfb "$state" "$ip" "$http" "$https" "$display")
else
    mkdir -m 700 -- "$work"/{runtime,config,cache,pw-state}
    export XDG_RUNTIME_DIR="$work/runtime" XDG_CONFIG_HOME="$work/config"
    export XDG_CACHE_HOME="$work/cache" XDG_STATE_HOME="$work/pw-state"
    unset PIPEWIRE_REMOTE PIPEWIRE_RUNTIME_DIR PIPEWIRE_CONFIG_DIR
    pipewire 8>&- >"$work/pipewire.log" 2>&1 &
    pw=$!
    pids+=("$pw")
    for _ in {1..100}; do
        [[ ! -S "$XDG_RUNTIME_DIR/pipewire-0" ]] || break
        kill -0 "$pw" 2>/dev/null || die "private PipeWire server exited"
        sleep .05
    done
    [[ -S "$XDG_RUNTIME_DIR/pipewire-0" ]] || die "private PipeWire server did not become ready"
    wireplumber 8>&- >"$work/wireplumber.log" 2>&1 &
    wp=$!
    pids+=("$wp")
    if ((pattern)); then
        source_args=(videotestsrc is-live=true pattern=smpte)
    else
        export GST_XINITTHREADS=1
        source_args=(ximagesrc "display-name=$display" show-pointer=false use-damage=false '!' videoconvert)
    fi
    gst-launch-1.0 -q "${source_args[@]}" '!' \
        "video/x-raw,format=BGRA,width=$width,height=$height,framerate=$fps/1" '!' \
        pipewiresink mode=provide 'stream-properties=props,node.name=aphelion-headless,media.class=Video/Source' \
        8>&- >"$work/source.log" 2>&1 &
    source=$!
    pids+=("$source")
    node=
    for _ in {1..100}; do
        kill -0 "$source" 2>/dev/null || die "private video source exited"
        node="$(timeout 1 pw-dump 2>/dev/null | jq -er 'map(select(.type=="PipeWire:Interface:Node" and .info.props["node.name"]=="aphelion-headless")) | if length==1 then .[0].id else empty end' || true)"
        [[ "$node" =~ ^[1-9][0-9]*$ ]] && break
        sleep .05
    done
    [[ "$node" =~ ^[1-9][0-9]*$ ]] || die "did not find the private virtual-screen video source"
    host_args=(serve "$state" "$ip" "$http" "$https" "$node")
fi

if ((pattern)); then
    printf 'Test color bars (%s at %s FPS). No desktop is captured.\n' "$size" "$fps"
else
    if ((direct_xvfb)); then
        printf 'Virtual screen %s (%s); output follows the client profile.\n' "$display" "$size"
    else
        printf 'Virtual screen %s (%s at %s FPS). Only the private display will be shared.\n' "$display" "$size" "$fps"
    fi
fi
if ((tailnet)); then printf 'Add PC in Moonlight: %s:%s\n' "$ip" "$http"; fi
if ((phrase_pair)); then
    if [[ -t 1 ]]; then
        printf 'Choose Syzygy Pair in Moonlight and enter this Aphelion phrase:\n'
        "$host" pair-phrase "$state" 8>&-
    else
        printf 'Phrase pairing enabled. Read the secret from an interactive terminal with: %q pair-phrase %q\n' "$host" "$state"
    fi
fi
printf 'Legacy PIN: approve ID PIN when the host prints PAIR ID. To exit: stop\n'
exec 9<&0
"$host" "${host_args[@]}" "${encoder[@]}" "${pair_flags[@]}" <&9 8>&- 9<&- &
host_pid=$!
exec 9<&-
pids=("$host_pid" "${pids[@]}")
finished=
if wait -n -p finished "${pids[@]}"; then rc=0; else rc=$?; fi
[[ "${finished:-}" == "$host_pid" ]] || die "a headless session component stopped (PID ${finished:-unknown}, exit $rc)"
exit "$rc"
