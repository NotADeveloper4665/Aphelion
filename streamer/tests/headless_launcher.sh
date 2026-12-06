#!/usr/bin/env bash
# Test the documented headless launcher through a pinned stock Moonlight client.
set -euo pipefail
[[ "${GITHUB_ACTIONS:-}" == true && $# == 2 ]] || exit 2
client=$1 mode=$2
soak=${APHELION_TEST_SOAK_SECONDS:-0}
[[ "$soak" =~ ^(0|[1-9][0-9]{0,3})$ ]] || exit 2
if ((soak)); then
    [[ "$mode" == kde-audio && "${APHELION_TEST_KDE_GPU_CAPTURE:-0}" == 1 ]] || exit 2
    ((soak >= 10 && soak <= 3600)) || exit 2
fi
[[ "$mode" == pattern || "$mode" == virtual || "$mode" == pattern-720p-remote || "$mode" == gst-encoded-720p || "$mode" == gst-encoded-xvfb || "$mode" == kde || "$mode" == kde-audio ]] || exit 2
dir="$(mktemp -d "${RUNNER_TEMP:?}/aphelion-headless.XXXXXX")"
launcher=
gpu_monitor=
cleanup() {
    local rc=$?
    trap - EXIT
    if [[ -n "$launcher" ]]; then
        printf 'stop\n' >&9 || :
        wait "$launcher" 2>/dev/null || :
    fi
    if [[ -n "$gpu_monitor" ]]; then
        touch "$dir/stop-gpu-monitor"
        wait "$gpu_monitor" 2>/dev/null || :
    fi
    if ((rc)); then
        for f in "$dir"/{host,launch,client,gpu-vram}.log; do
            [[ ! -f "$f" ]] || { printf '== %s ==\n' "${f##*/}"; tail -n 50 "$f"; }
        done
    fi
    rm -rf -- "$dir"
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 124' INT TERM
fixtures="$PWD/streamer/tests/fixtures"
state="$dir/state"
mkfifo "$dir/stdin"
exec 9<>"$dir/stdin"
width=640 height=360 client_mode=--video-only virtual=0
if [[ "$mode" == pattern-720p-remote || "$mode" == gst-encoded-720p || "$mode" == gst-encoded-xvfb || "$mode" == kde || "$mode" == kde-audio ]]; then
    width=1280 height=720 client_mode=--720p-remote
fi
canvas="${width}x${height}"
if [[ "$mode" == gst-encoded-xvfb ]]; then canvas=960x540; fi
args=(--state "$state" --size "$canvas" --fps 60 --http 0 --https 0)
if [[ "$mode" == gst-encoded-720p || "$mode" == gst-encoded-xvfb ]]; then args+=(--gst-x264); fi
if [[ "$mode" == virtual || "$mode" == gst-encoded-xvfb ]]; then virtual=1; fi
if ((!virtual)); then
    args+=(--test-pattern)
else
    args+=(--display :83 -- bash -c 'xsetroot -solid white && touch "$1"' _ "$dir/painted")
fi
bash -n scripts/aphelion-headless.sh
if [[ "$mode" == kde || "$mode" == kde-audio ]]; then
    kde_encoder=${APHELION_TEST_KDE_ENCODER:-gst-x264}
    case "$kde_encoder" in
        gst-x264|gst-nvenc) ;;
        *) echo 'Unsupported KDE test encoder'; exit 2 ;;
    esac
    gpu_capture=${APHELION_TEST_KDE_GPU_CAPTURE:-0}
    [[ "$gpu_capture" == 0 || ( "$gpu_capture" == 1 && "$kde_encoder" == gst-nvenc ) ]] || exit 2
    kde_args=(--state "$state" --size 1280x720 --http 0 --https 0 --encoder "$kde_encoder")
    if [[ "$gpu_capture" == 1 ]]; then kde_args+=(--gpu-capture); fi
    app=(xmessage -center -geometry 520x220 -bg white -fg black "Aphelion private KDE")
    if [[ "$mode" == kde-audio ]]; then
        kde_args+=(--audio)
        client_mode=--720p-remote-audio
        tone_seconds=30
        if ((soak)); then tone_seconds=$((soak + 75)); fi
        ffmpeg -nostdin -v error -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=$tone_seconds" -ac 2 "$dir/tone.wav"
        app=(bash -c 'paplay --device=aphelion_kde "$1" & exec xmessage -center -geometry 520x220 -bg white -fg black "Aphelion private KDE audio"' _ "$dir/tone.wav")
    fi
    python3 scripts/aphelion-kde.py "${kde_args[@]}" -- "${app[@]}" <&9 9<&- >"$dir/host.log" 2>&1 &
else
    bash scripts/aphelion-headless.sh "${args[@]}" <&9 9<&- >"$dir/host.log" 2>&1 &
fi
launcher=$!
https=
for _ in {1..800}; do
    https="$(sed -n 's/^READY http=127[.]0[.]0[.]1:[0-9]* https=\(127[.]0[.]0[.]1:[0-9]*\)$/\1/p' "$dir/host.log" | head -1)"
    [[ -z "$https" ]] || break
    kill -0 "$launcher" 2>/dev/null || break
    sleep .05
done
[[ -n "$https" ]]
if [[ "$mode" == gst-encoded-xvfb ]]; then
    grep -Fxq 'Capture: direct Xvfb (no PipeWire relay)' "$dir/host.log"
fi
if ((virtual)); then
    [[ -f "$dir/painted" && -S /tmp/.X11-unix/X83 ]]
    if DISPLAY=:83 XAUTHORITY=/dev/null timeout 2 xdpyinfo >/dev/null 2>&1; then
        echo 'Private virtual display accepted an unauthenticated X11 connection'
        exit 1
    fi
fi
python3 - "$state" "$fixtures/client-cert.der" "$dir/server.der" <<'PY'
import hashlib
import pathlib
import sys
store = pathlib.Path(sys.argv[1])
cert = pathlib.Path(sys.argv[2]).read_bytes()
pathlib.Path(sys.argv[3]).write_bytes(bytes.fromhex((store / "server.identity").read_text().splitlines()[1]))
client_id = b"ci-headless-launcher"
name = b"Hosted Moonlight"
filename = store / "clients" / (hashlib.sha256(client_id).hexdigest() + ".client")
with filename.open("x", encoding="ascii") as output:
    filename.chmod(0o600)
    output.write(f"APHELION-MOONLIGHT-CLIENT 1\n{client_id.hex()}\n{name.hex()}\n{cert.hex()}\n")
PY
openssl x509 -inform DER -in "$fixtures/client-cert.der" -out "$dir/client.pem"
openssl pkey -inform DER -in "$fixtures/client-key.der" -out "$dir/client-key.pem"
pin="sha256//$(openssl x509 -inform DER -in "$dir/server.der" -pubkey -noout | openssl pkey -pubin -outform DER | openssl dgst -sha256 -binary | openssl base64 -A)"
rikey="$(printf '31%.0s' {1..16})"
url="https://$https/launch?appid=1&rikey=$rikey&rikeyid=-2&uniqueid=ci-headless-launcher"
if curl -fsSk --max-time 5 --pinnedpubkey "$pin" "$url" >"$dir/no-cert.xml" 2>/dev/null \
        && grep -q '<gamesession>1</gamesession>' "$dir/no-cert.xml"; then
    echo 'Headless launcher allowed an unpaired launch'
    exit 1
fi
curl -fsSk --max-time 5 --pinnedpubkey "$pin" --cert "$dir/client.pem" --key "$dir/client-key.pem" "$url" >"$dir/launch.log"
rtsp="$(sed -n 's|.*<sessionUrl0>\(rtspenc://127[.]0[.]0[.]1:[1-9][0-9]*\)</sessionUrl0>.*|\1|p' "$dir/launch.log")"
[[ -n "$rtsp" ]]
client_args=("$rtsp" "$dir/start.h264" "$dir/recovery.h264" "$client_mode")
if ((soak)); then
    client_args+=("$soak")
    python3 streamer/tests/kde_gpu_vram.py "$launcher" "$soak" "$dir/stop-gpu-monitor" >"$dir/gpu-vram.log" 2>&1 &
    gpu_monitor=$!
fi
"$client" "${client_args[@]}" >"$dir/client.log" 2>&1
ffmpeg -nostdin -v error -xerror -f h264 -i "$dir/start.h264" -frames:v 1 -pix_fmt gray -f rawvideo "$dir/decoded.gray"
python3 - "$dir/decoded.gray" "$mode" "$width" "$height" <<'PY'
from pathlib import Path
import sys
data = Path(sys.argv[1]).read_bytes()
w, h = map(int, sys.argv[3:5])
assert len(data) == w * h
if sys.argv[2] in {"virtual", "gst-encoded-xvfb"}:
    assert min(data) >= 230, "decoded capture did not match the white Xvfb desktop"
elif sys.argv[2] in {"kde", "kde-audio"}:
    assert min(data) < 120 and max(data) > 190, "no rendered KDE or application pixels"
else:
    upper = data[(h // 4) * w:(h // 4 + 1) * w]
    assert max(upper) - min(upper) > 100, "decoded source did not contain the expected luminance bars"
PY
printf 'stop\n' >&9
wait "$launcher"
launcher=
if [[ -n "$gpu_monitor" ]]; then
    touch "$dir/stop-gpu-monitor"
    wait "$gpu_monitor"
    gpu_monitor=
    cat "$dir/gpu-vram.log"
fi
if ((virtual)); then [[ ! -S /tmp/.X11-unix/X83 ]]; fi
if [[ "${APHELION_FRAME_TIMING:-0}" == 1 ]]; then
    python3 streamer/tests/frame_timing_summary.py "$dir/host.log" "$dir/client.log" 60
fi
grep -E '^(Stock Moonlight (delivered|received)|Soak )' "$dir/client.log"
if [[ "$mode" == kde-audio ]]; then
    grep -Fxq 'Audio: private KDE stereo output (no host microphone)' "$dir/host.log"
    grep -Fx 'Stock Moonlight decoded the private KDE 440 Hz audio tone.' "$dir/client.log"
fi
if [[ "$mode" == kde || "$mode" == kde-audio ]] && [[ "$gpu_capture" == 1 ]]; then
    grep -Fx 'GPU capture verified: DMA-BUF imported, CUDA/GL registered, NVENC produced H.264' "$dir/host.log"
    if grep -Ei 'system.memory copy|CPU.copy fallback|worker stopped|no encoded H.264 access unit' "$dir/host.log"; then
        echo 'The opt-in GPU stream failed its no-fallback or idle-frame check'
        exit 1
    fi
fi
echo "Verified the headless $mode source with the stock Moonlight client and clean teardown."
