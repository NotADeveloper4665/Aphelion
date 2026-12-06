#!/usr/bin/env bash
# Hosted only: drive the real executable with an explicitly authorized fixture
# source on an isolated PipeWire server. Never borrow a desktop session.
set -euo pipefail
[[ "${GITHUB_ACTIONS:-}" == true && $# == 1 ]] || exit 2
client="$1"
dir="$(mktemp -d "${RUNNER_TEMP:?}/aphelion-pipewire.XXXXXX")"
pids=()
supervisor=
cleanup() {
    local result=$?
    trap - EXIT
    if [[ -n "$supervisor" ]]; then
        kill "$supervisor" 2>/dev/null || :
        wait "$supervisor" 2>/dev/null || :
    fi
    if (("${#pids[@]}")); then
        kill "${pids[@]}" 2>/dev/null || :
        wait "${pids[@]}" 2>/dev/null || :
    fi
    if ((result)); then
        for log in "$dir"/*.log; do
            [[ ! -f "$log" ]] || { echo "== ${log##*/} =="; tail -80 "$log"; }
        done
    fi
    rm -rf -- "$dir"
    exit "$result"
}
trap cleanup EXIT
trap 'exit 124' TERM INT
install -d -m 700 "$dir/runtime" "$dir/config" "$dir/cache" "$dir/state"
export XDG_RUNTIME_DIR="$dir/runtime" XDG_CONFIG_HOME="$dir/config" XDG_CACHE_HOME="$dir/cache" XDG_STATE_HOME="$dir/state"
unset PIPEWIRE_REMOTE PIPEWIRE_RUNTIME_DIR PIPEWIRE_CONFIG_DIR
pipewire >"$dir/pipewire.log" 2>&1 &
pids+=("$!")
for _ in {1..100}; do
    [[ ! -S "$XDG_RUNTIME_DIR/pipewire-0" ]] || break
    sleep .05
done
[[ -S "$XDG_RUNTIME_DIR/pipewire-0" ]]
wireplumber >"$dir/wireplumber.log" 2>&1 &
pids+=("$!")
gst-launch-1.0 -q videotestsrc is-live=true pattern=white '!' \
    'video/x-raw,format=BGRA,width=640,height=360,framerate=60/1' '!' \
    pipewiresink mode=provide 'stream-properties=props,node.name=aphelion-ci-solid-white,media.class=Video/Source' \
    >"$dir/source.log" 2>&1 &
pids+=("$!")
node=
for _ in {1..100}; do
    node="$(timeout 2 pw-dump 2>/dev/null | jq -er 'map(select(.type=="PipeWire:Interface:Node" and .info.props["node.name"]=="aphelion-ci-solid-white")) | if length==1 then .[0].id else empty end' || true)"
    [[ "$node" =~ ^[1-9][0-9]*$ ]] && break
    sleep .05
done
[[ "$node" =~ ^[1-9][0-9]*$ ]] || { echo "Private PipeWire video source was not advertised"; exit 1; }
echo "Using private PipeWire node $node"

fixtures="$PWD/streamer/tests/fixtures"
target="$PWD/target/debug"
host_state="$dir/host"
"$target/aphelion-video-host" init "$host_state" "$fixtures/server-cert.der" "$fixtures/server-key.der"
# Use the regular durable store, with only the repository's public test PKI.
# Neither the host process nor its TLS authorization has any special test mode.
python3 - "$host_state" "$fixtures/client-cert.der" <<'PY'
import hashlib
import pathlib
import sys
store = pathlib.Path(sys.argv[1])
cert = pathlib.Path(sys.argv[2]).read_bytes()
client_id = b"ci-private-pipewire"
name = b"Hosted Moonlight"
filename = store / "clients" / (hashlib.sha256(client_id).hexdigest() + ".client")
with filename.open("x", encoding="ascii") as output:
    filename.chmod(0o600)
    output.write(f"APHELION-MOONLIGHT-CLIENT 1\n{client_id.hex()}\n{name.hex()}\n{cert.hex()}\n")
PY
openssl x509 -inform DER -in "$fixtures/client-cert.der" -out "$dir/client.pem"
openssl pkey -inform DER -in "$fixtures/client-key.der" -out "$dir/client-key.pem"
pin="sha256//$(openssl x509 -inform DER -in "$fixtures/server-cert.der" -pubkey -noout | openssl pkey -pubin -outform DER | openssl dgst -sha256 -binary | openssl base64 -A)"
mkfifo "$dir/terminal"
exec 9<>"$dir/terminal"
: >"$dir/host.log"
APHELION_WORKER_KIND=native APHELION_NATIVE_ARGS="$(jq -cn --arg state "$host_state" --arg node "$node" '["serve",$state,"127.0.0.1","0","0",$node]')" \
    "$target/supervisor" --serve <&9 >"$dir/host.log" 2>&1 &
supervisor=$!
ready=
for _ in {1..160}; do
    ready="$(sed -n 's/^supervisor: start_host => //p' "$dir/host.log" | tail -1)"
    [[ -z "$ready" ]] || break
    kill -0 "$supervisor" 2>/dev/null || break
    sleep .05
done
https="$(jq -er 'select(.listeners_ready == true) | .https | select(test("^127[.]0[.]0[.]1:[1-9][0-9]*$"))' <<<"$ready")"
host_pid="$(jq -er '.process_id | select(type=="number" and .>0)' <<<"$ready")"
rikey="$(printf '31%.0s' {1..16})"
url="https://$https/launch?appid=1&rikey=$rikey&rikeyid=-2&uniqueid=ci-private-pipewire"
# Require an actual client certificate. The local TLS server is pinned to the
# exact test host key, independently of the public test certificate's CN.
if curl -fsSk --max-time 5 --pinnedpubkey "$pin" "$url" >"$dir/unauthenticated.xml" 2>/dev/null \
        && grep -q '<gamesession>1</gamesession>' "$dir/unauthenticated.xml"; then
    echo "A client without a certificate was allowed to launch"
    exit 1
fi
curl -fsSk --max-time 5 --pinnedpubkey "$pin" --cert "$dir/client.pem" --key "$dir/client-key.pem" "$url" >"$dir/launch.log"
rtsp="$(sed -n 's|.*<sessionUrl0>\(rtspenc://127[.]0[.]0[.]1:[1-9][0-9]*\)</sessionUrl0>.*|\1|p' "$dir/launch.log")"
[[ -n "$rtsp" ]]
"$client" "$rtsp" "$dir/start.h264" "$dir/recovery.h264" --video-only >"$dir/client.log" 2>&1
for frame in start recovery; do
    ffmpeg -nostdin -v error -xerror -f h264 -i "$dir/$frame.h264" \
        -frames:v 1 -pix_fmt gray -f rawvideo "$dir/$frame.gray"
done
python3 - "$dir/start.gray" "$dir/recovery.gray" <<'PY'
from pathlib import Path
import sys
for filename in sys.argv[1:]:
    data = Path(filename).read_bytes()
    assert len(data) == 640 * 360, (filename, len(data))
    assert min(data) >= 230, (filename, "decoded frame did not match the known white PipeWire source")
PY
printf 'stop\n' >&9
wait "$supervisor"
supervisor=
[[ ! -d "/proc/$host_pid" ]]
summary="$(sed -n 's/^supervisor: client session lifecycle summary => //p' "$dir/host.log" | tail -1)"
jq -e '.started_total==1 and .stopped_total==1 and .active_at_shutdown==0' <<<"$summary" >/dev/null
cat "$dir/client.log"
echo "Verified startup and recovered pixels from the real managed Linux PipeWire capture path."
