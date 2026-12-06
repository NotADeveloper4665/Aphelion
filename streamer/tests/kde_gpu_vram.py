#!/usr/bin/env python3
"""Check per-process NVIDIA memory use of the private soak encoder only."""

import csv
import statistics
import subprocess
import sys
import time
from pathlib import Path


def query_encoder_memory(launcher):
    processes = {}
    for row in subprocess.check_output(["ps", "-eo", "pid=,ppid=,comm="], text=True, timeout=5).splitlines():
        pid, parent, name = row.split(maxsplit=2)
        processes[int(pid)] = int(parent), name
    descendants = {launcher}
    while True:
        children = {pid for pid, (parent, _) in processes.items() if parent in descendants}
        if children <= descendants:
            break
        descendants |= children
    encoders = {pid for pid in descendants if processes.get(pid, (0, ""))[1] == "gst-launch-1.0"}
    output = subprocess.check_output(
        ["nvidia-smi", "--query-compute-apps=pid,used_gpu_memory", "--format=csv,noheader,nounits"],
        text=True, timeout=5,
    )
    samples = {}
    for row in csv.reader(output.splitlines()):
        if len(row) != 2:
            continue
        pid, memory = (field.strip() for field in row)
        if pid.isdecimal() and memory.isdecimal() and int(pid) in encoders:
            samples[int(pid)] = samples.get(int(pid), 0) + int(memory)
    return samples


def monitor(launcher, duration, stop):
    interval = 10 if duration >= 120 else 2
    rows = []
    start = time.monotonic()
    next_sample = start
    while not stop.exists():
        now = time.monotonic()
        if now - start > duration + 55:
            raise RuntimeError("GPU memory monitor exceeded the test deadline")
        if now >= next_sample:
            values = query_encoder_memory(launcher)
            if len(values) > 1:
                raise RuntimeError("more than one encoder process belongs to the single stream")
            if values:
                pid, memory = next(iter(values.items()))
                if rows and pid != rows[0][1]:
                    raise RuntimeError("encoder process changed during the continuous stream")
                rows.append((now, pid, memory))
            next_sample = now + interval
        time.sleep(0.2)

    if len(rows) < 4 or rows[-1][0] - rows[0][0] < duration - 2 * interval:
        raise RuntimeError("insufficient NVIDIA per-process VRAM samples; memory stability not verified")
    if Path(f"/proc/{rows[0][1]}").exists():
        raise RuntimeError("encoder process was still present after the private desktop stopped")
    steady = rows[6:] if duration >= 120 else rows
    if len(steady) < 4:
        raise RuntimeError("insufficient post-warmup VRAM samples")
    first = statistics.median(r[2] for r in steady[:3])
    last = statistics.median(r[2] for r in steady[-3:])
    peak = max(r[2] for r in steady)
    print(f"Encoder VRAM: {len(rows)} samples, {first:g} MiB early, {last:g} MiB late, {peak} MiB peak; process exited.")
    if last > first + 16 or peak > first + 64:
        raise RuntimeError("encoder VRAM rose above the soak budget")


if __name__ == "__main__":
    try:
        monitor(int(sys.argv[1]), int(sys.argv[2]), Path(sys.argv[3]))
    except (RuntimeError, subprocess.SubprocessError) as error:
        raise SystemExit(f"Aphelion GPU soak: {error}") from error
