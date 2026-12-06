#!/usr/bin/env bash
# Run only on the hosted runner, in its disposable mount/network namespace.
set -euo pipefail
[[ "${GITHUB_ACTIONS:-}" == true && $EUID == 0 ]]
dir="$(mktemp -d)"
daemon= host= capture=
cleanup() {
    local result=$?
    trap - EXIT
    for pid in "$host" "$capture" "$daemon"; do
        if [[ -n "$pid" ]]; then kill "$pid" 2>/dev/null || :; wait "$pid" 2>/dev/null || :; fi
    done
    if ((result)); then
        for log in "$dir"/*.log; do
            [[ ! -f "$log" ]] || { echo "== ${log##*/} =="; cat "$log"; }
        done
    fi
    rm -rf -- "$dir"
    exit "$result"
}
trap cleanup EXIT
trap 'exit 124' TERM INT
export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"
mount -t tmpfs -o mode=0755 tmpfs /run/avahi-daemon
ip link set lo up
ip link add aphpub type veth peer name aphpeer
ip addr add 192.168.246.1/24 dev aphpub
ip addr add 192.168.246.2/24 dev aphpeer
ip link set aphpub up
ip link set aphpeer up
cat >"$dir/avahi.conf" <<'CONF'
[server]
host-name=aphelion-ci-daemon
use-ipv4=yes
use-ipv6=no
allow-interfaces=aphpub
enable-dbus=yes
[publish]
publish-addresses=no
publish-workstation=no
CONF
avahi-daemon --file="$dir/avahi.conf" --no-drop-root --no-chroot --debug >"$dir/avahi.log" 2>&1 &
daemon=$!
for _ in {1..100}; do
    [[ ! -S /run/avahi-daemon/socket ]] || break
    sleep .05
done
[[ -S /run/avahi-daemon/socket ]]
tcpdump -i aphpeer -U -w "$dir/mdns.pcap" 'udp port 5353' >"$dir/capture.log" 2>&1 &
capture=$!
for _ in {1..100}; do
    grep -q 'listening on' "$dir/capture.log" 2>/dev/null && break
    sleep .05
done
grep -q 'listening on' "$dir/capture.log"

bin="$PWD/target/debug/aphelion-video-host"
fixtures="$PWD/streamer/tests/fixtures"
"$bin" init "$dir/host" "$fixtures/server-cert.der" "$fixtures/server-key.der"
mkfifo "$dir/terminal"
exec 9<>"$dir/terminal"
start_host() {
    : >"$dir/host.log"
    "$bin" serve "$dir/host" 192.168.246.1 0 0 42 "$@" <&9 >"$dir/host.log" 2>&1 &
    host=$!
    for _ in {1..150}; do
        grep -q '^READY http=' "$dir/host.log" && return
        kill -0 "$host" 2>/dev/null || break
        sleep .05
    done
    echo 'Native host did not start'
    exit 1
}
stop_host() {
    printf 'stop\n' >&9
    wait "$host"
    host=
}
browse() {
    timeout 5 avahi-browse --resolve --parsable --terminate _nvstream._tcp
}

start_host
browse >"$dir/default.log"
if grep -q '^=' "$dir/default.log"; then echo 'Discovery advertised without opt-in'; exit 1; fi
stop_host
if "$bin" serve "$dir/host" 192.168.246.1 0 0 42 --mdns-interface=aphpeer </dev/null >"$dir/scope.log" 2>&1; then
    echo 'Discovery accepted an interface which does not own the listener address'
    exit 1
fi
grep -F 'bind address must belong to the selected' "$dir/scope.log"
start_host --mdns-interface=aphpub
publish="$(sed -n 's/^mDNS: published \([^ ]*\) on aphpub$/\1/p' "$dir/host.log")"
port="$(sed -n 's/^READY http=192[.]168[.]246[.]1:\([0-9]*\) https=.*/\1/p' "$dir/host.log")"
[[ "$publish" =~ ^aphelion-[0-9a-f]{16}$ && "$port" =~ ^[0-9]+$ ]]
browse >"$dir/resolved.log"
awk -F';' -v name="$publish" -v port="$port" '
    $1=="=" && $2=="aphpub" && $3=="IPv4" && $4==name && $5=="_nvstream._tcp" &&
    $6=="local" && $7==name ".local" && $8=="192.168.246.1" && $9==port { found=1 }
    END { exit !found }
' "$dir/resolved.log"
stop_host
browse >"$dir/stopped.log"
# A fresh browser can briefly see the cached record before it processes
# the goodbye. Assert the final browse state as well as the TTL-zero packet.
awk -F';' -v name="$publish" '
    $4==name { state=$1 }
    END { if (state!="" && state!="-") { print "Service remained advertised"; exit 1 } }
' "$dir/stopped.log"
kill -INT "$capture"
wait "$capture"
capture=
/usr/bin/python3 - "$dir/mdns.pcap" "$publish" "$port" <<'PY'
from scapy.all import DNS, IP, rdpcap
import sys

pcap, instance, port = sys.argv[1:]
service = b"_nvstream._tcp.local."
remote = instance.encode() + b"." + service
target = instance.encode() + b".local."
records = []
for packet in rdpcap(pcap):
    if IP not in packet or packet[IP].src != "192.168.246.1" or DNS not in packet or not packet[DNS].qr:
        continue
    dns = packet[DNS]
    for section in (dns.an, dns.ns, dns.ar):
        records.extend(section)
assert any(rr.type == 12 and rr.rrname == service and rr.rdata == remote and rr.ttl > 0 for rr in records), "no announcement on the peer link"
assert any(rr.type == 33 and rr.rrname == remote and rr.target == target and rr.port == int(port) and rr.ttl > 0 for rr in records), "incorrect SRV target/port"
assert any(rr.type == 1 and rr.rrname == target and rr.rdata == "192.168.246.1" and rr.ttl > 0 for rr in records), "incorrect advertised address"
assert any(rr.type == 12 and rr.rrname == service and rr.rdata == remote and rr.ttl == 0 for rr in records), "no goodbye packet on the peer link"
print("Verified the Moonlight service, resolved address and port, and wire withdrawal on the isolated peer link.")
PY
