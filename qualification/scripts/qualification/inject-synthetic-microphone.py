"""Feed a synthetic 733 Hz microphone tone to a local x86Sim v0.11.0 guest."""

import math
import socket
import struct
import sys
import time


rate = 48_000
frames = 480
frame_format = struct.Struct(f"<{frames}f")
header = struct.Struct("<BII")
seconds = 95

with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as tap:
    tap.settimeout(3)
    tap.connect(sys.argv[1])
    started = time.monotonic()
    for block in range(seconds * rate // frames):
        start = block * frames
        samples = (0.35 * math.sin(math.tau * 733 * (start + index) / rate) for index in range(frames))
        tap.sendall(header.pack(4, 0, frame_format.size) + frame_format.pack(*samples))
        if block == 0:
            print("Synthetic microphone injection started with 733 Hz mono PCM", flush=True)
        deadline = started + (start + frames) / rate
        time.sleep(max(0, deadline - time.monotonic()))
    tap.sendall(header.pack(5, 0, 0))
