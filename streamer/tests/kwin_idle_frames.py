#!/usr/bin/env python3
"""Prove the live GStreamer frame repeater survives an idle, open producer."""
import os
import select
import subprocess
import time

WIDTH = HEIGHT = 32
BYTES = WIDTH * HEIGHT * 3 // 2
DARK = bytes([50]) * (WIDTH * HEIGHT) + bytes([128]) * (WIDTH * HEIGHT // 2)
LIGHT = bytes([210]) * (WIDTH * HEIGHT) + bytes([128]) * (WIDTH * HEIGHT // 2)

command = [
    "gst-launch-1.0", "-q", "fdsrc", "fd=0", f"blocksize={BYTES}", "!",
    "rawvideoparse", "format=nv12", f"width={WIDTH}", f"height={HEIGHT}", "framerate=1/1", "!",
    "imagefreeze", "is-live=true", "allow-replace=true", "!",
    "video/x-raw,format=NV12,framerate=30/1", "!", "fdsink", "fd=1", "sync=false",
]
process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
try:
    def frame(deadline):
        output = bytearray()
        while len(output) < BYTES:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([process.stdout], [], [], remaining)[0]:
                raise RuntimeError("GStreamer stopped emitting while the source stayed open")
            data = os.read(process.stdout.fileno(), BYTES - len(output))
            if not data:
                raise RuntimeError("GStreamer exited before the repeated frame")
            output.extend(data)
        return bytes(output)

    process.stdin.write(DARK)
    started = time.monotonic()
    for _ in range(105):
        assert frame(started + 8) == DARK
    assert time.monotonic() - started >= 3, "repeat test never crossed the host frame deadline"
    process.stdin.write(LIGHT)
    deadline = time.monotonic() + 3
    for _ in range(60):
        output = frame(deadline)
        if output == LIGHT:
            break
        assert output == DARK
    else:
        raise AssertionError("GStreamer did not pick up replacement desktop pixels")
    assert frame(deadline) == LIGHT
    print("Verified a quiet frame stays live and a fresh frame replaces it.")
finally:
    process.terminate()
    try:
        process.wait(timeout=3)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()
