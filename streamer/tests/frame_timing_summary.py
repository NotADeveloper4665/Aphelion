"""Compare bounded host access-unit/UDP timing with the Moonlight callback cadence."""

import math
import statistics
import sys
from pathlib import Path


def read_rows(path, tag, columns):
    rows = {}
    for line in Path(path).read_text(errors="replace").splitlines():
        values = line.split()
        if len(values) == columns + 1 and values[0] == tag:
            frame, *record = map(int, values[1:])
            if frame in rows:
                raise RuntimeError(f"repeated frame {frame} in diagnostic trace")
            rows[frame] = record
    return rows


def p95(values):
    return sorted(values)[math.ceil(.95 * len(values)) - 1]


FIRST_PACKET_STAGES = ("pre-packetize", "packetize", "pre-syscall", "send-syscall")


def first_packet_spans(host, handoff, first_packet):
    """Use one clock and keep the split additive per frame."""
    spans = {}
    for frame in host.keys() & handoff.keys() & first_packet.keys():
        dequeue = handoff[frame][0]
        begin, end, call = first_packet[frame]
        first = host[frame][2]
        if 0 < dequeue <= begin <= end <= call <= first:
            spans[frame] = (begin - dequeue, end - begin, call - end, first - call)
    return spans


def print_first_packet_breakdown(spans, pairs, late_send):
    frames = [b for _, b in pairs if b in spans]
    if not frames:
        return
    print(f"FRAME_TIMING first-packet split: {len(frames)} frames; " +
          "; ".join(f"{name} p95={p95([spans[b][i] for b in frames])/1000:.3f} ms"
                    for i, name in enumerate(FIRST_PACKET_STAGES)))
    deltas = [tuple(y - x for x, y in zip(spans[a], spans[b]))
              for a, b in late_send if a in spans and b in spans]
    if deltas:
        print(f"FRAME_TIMING first-packet delta on late gaps: {len(deltas)} pairs; " +
              "; ".join(f"{name} signed-median={statistics.median([d[i] for d in deltas])/1000:.3f} ms "
                        f"largest-increase={max(0, max(d[i] for d in deltas))/1000:.3f} ms"
                        for i, name in enumerate(FIRST_PACKET_STAGES)) +
              f"; total-post-dequeue signed-median={statistics.median(map(sum, deltas))/1000:.3f} ms")


def main(host_log, client_log, fps):
    host = read_rows(host_log, "APHELION_FRAME_TIMING", 7)
    client = read_rows(client_log, "APHELION_CLIENT_TIMING", 2)
    common = sorted(host.keys() & client.keys())[12:]
    pairs = [(a, b) for a, b in zip(common, common[1:]) if b == a + 1 and host[a][1] and host[b][1]]
    if len(pairs) < 120:
        raise RuntimeError(f"insufficient correlated host/client frame timings: {len(pairs)}")
    target = 1_000_000 / fps
    stages = [
        ("encoded-ready", [host[b][1] - host[a][1] for a, b in pairs]),
        ("first-UDP-send", [host[b][2] - host[a][2] for a, b in pairs]),
        ("client-frame-ready", [client[b][0] - client[a][0] for a, b in pairs]),
    ]
    print(f"FRAME_TIMING {len(pairs)} consecutive pairs at {fps} fps")
    for name, deltas in stages:
        late = sum(d > target + 4000 for d in deltas)
        jitter = p95([abs(d - target) for d in deltas])
        print(f"FRAME_TIMING {name}: median gap={statistics.median(deltas)/1000:.2f} ms "
              f"p95 absolute deviation={jitter/1000:.2f} ms gaps over target+4ms={late}")
    late_send = [(a, b) for a, b in pairs if host[b][2]-host[a][2] > target + 4000]
    late_ready = sum(host[b][1]-host[a][1] > target + 4000 for a, b in late_send)
    prior_send_busy = sum(host[a][3] > host[b][1] for a, b in late_send
                          if host[b][1]-host[a][1] <= target + 4000)
    print(f"FRAME_TIMING late-send breakdown: late-ready={late_ready} "
          f"prior-send-still-active={prior_send_busy} "
          f"other={len(late_send)-late_ready-prior_send_busy}")
    print(f"FRAME_TIMING ready-to-first-UDP p95={p95([host[b][2]-host[b][1] for _, b in pairs])/1000:.2f} ms")
    handoff = read_rows(host_log, "APHELION_ENCODED_HANDOFF", 3)
    first_packet = read_rows(host_log, "APHELION_FIRST_PACKET", 4)
    spans = first_packet_spans(host, handoff, first_packet)
    print_first_packet_breakdown(spans, pairs, late_send)
    cpu = read_rows(host_log, "APHELION_PACKET_CPU", 2)
    observed = [(a, b) for a, b in late_send if all(f in spans and f in cpu for f in (a, b))]
    if observed:
        deltas = []
        for a, b in observed:
            elapsed_delta = spans[b][1] - spans[a][1]
            cpu_delta = cpu[b][0] - cpu[a][0]
            deltas.append((elapsed_delta, cpu_delta, elapsed_delta - cpu_delta))
        medians = [statistics.median(x)/1000 for x in zip(*deltas)]
        print(f"FRAME_TIMING packetize CPU split on late gaps: {len(deltas)} pairs; "
              f"wall signed-median={medians[0]:.3f} ms; thread-CPU signed-median={medians[1]:.3f} ms; "
              f"wall-minus-CPU signed-median={medians[2]:.3f} ms")
    matched = {b for _, b in pairs if b in handoff and host[b][1] <= handoff[b][0] <= host[b][2]}
    if matched:
        returned = [b for b in matched if handoff[b][1] >= host[b][1]]
        print(f"FRAME_TIMING encoded handoff: {len(matched)} frames, "
              f"pre-send-to-dequeue p95={p95([handoff[b][0] - host[b][1] for b in matched])/1000:.2f} ms; "
              f"dequeue-to-first-UDP p95={p95([host[b][2] - handoff[b][0] for b in matched])/1000:.2f} ms")
        if returned:
            before_return = sum(handoff[b][0] < handoff[b][1] for b in returned)
            print(f"FRAME_TIMING producer send-call p95={p95([handoff[b][1] - host[b][1] for b in returned])/1000:.2f} ms; "
                  f"dequeue-before-send-return={before_return}/{len(returned)} (not queue residence)")
        observed = [(a,b) for a,b in late_send if a in matched and b in matched]
        pre = sum(handoff[b][0]-host[b][1] > handoff[a][0]-host[a][1] for a,b in observed)
        post = sum(host[b][2]-handoff[b][0] > host[a][2]-handoff[a][0] for a,b in observed)
        print(f"FRAME_TIMING late sends with increased delay: pre-dequeue={pre}, "
              f"post-dequeue={post}, matched={len(observed)} (counts may overlap)")
    print(f"FRAME_TIMING packetization p95={p95([host[b][4] for _, b in pairs])/1000:.2f} ms; "
          f"first-to-last UDP send p95={p95([host[b][3]-host[b][2] for _, b in pairs])/1000:.2f} ms")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2], int(sys.argv[3]))
