"""Measure the fixture tone in a decoded sample window or an x86Sim output stream."""

import math
import socket
import struct
from time import monotonic


def _tone_amplitude(samples, rate, hz):
    step = math.tau * hz / rate
    real = sum(x * math.cos(i * step) for i, x in enumerate(samples))
    imag = sum(x * math.sin(i * step) for i, x in enumerate(samples))
    return 2 * math.hypot(real, imag) / len(samples)


def matches_tone(samples, rate):
    return _tone_amplitude(samples, rate, 733) > max(0.03, 8 * _tone_amplitude(samples, rate, 487))


def capture_playback(tap_path, play, *, timeout=12):
    # Subscribe before clicking Play. The tap publishes output only, as float32 frames.
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as tap:
        tap.settimeout(3)
        tap.connect(str(tap_path))
        play()
        deadline = monotonic() + timeout
        streams = {}
        streams_opened = 0
        stream_rates = []
        audio_frames = 0
        pcm_bytes = 0
        max_rms = 0.0
        peaks = {366: 0.0, 487: 0.0, 733: 0.0, 1466: 0.0}

        def stats_summary():
            return (
                f"streams={len(streams)}, streams_opened={streams_opened}, "
                f"rates={stream_rates[-4:]}, audio_frames={audio_frames}, pcm_bytes={pcm_bytes}, "
                f"max_rms={max_rms:.4f}, peak_733={peaks[733]:.4f}, peak_1466={peaks[1466]:.4f}, "
                f"peak_366={peaks[366]:.4f}, peak_487={peaks[487]:.4f}"
            )

        def read_exact(size):
            data = bytearray()
            while len(data) < size:
                remaining = deadline - monotonic()
                if remaining <= 0:
                    raise AssertionError(f"Timed out reading playback ({stats_summary()})")
                tap.settimeout(remaining)
                try:
                    chunk = tap.recv(size - len(data))
                except TimeoutError:
                    raise AssertionError(f"Timed out reading playback ({stats_summary()})") from None
                if not chunk:
                    raise AssertionError(f"Playback tap closed ({stats_summary()})")
                data.extend(chunk)
            return data

        while monotonic() < deadline:
            op, stream_id, size = struct.unpack("<BII", read_exact(9))
            if size > 65536:
                raise AssertionError("Unexpected playback tap frame size")
            data = read_exact(size)
            if op == 1:
                rate, channels = struct.unpack("<II", data)
                if rate in (44100, 48000) and channels in (1, 2):
                    streams[stream_id] = (rate, channels, [])
                    streams_opened += 1
                    stream_rates.append((rate, channels))
            elif op == 3:
                streams.pop(stream_id, None)
            elif op == 2 and stream_id in streams:
                audio_frames += 1
                pcm_bytes += len(data)
                rate, channels, samples = streams[stream_id]
                samples.extend(x[0] for x in struct.iter_unpack("<" + "f" * channels, data))
                window = rate // 4
                while len(samples) >= window:
                    chunk_samples = samples[:window]
                    rms = math.sqrt(sum(x * x for x in chunk_samples) / window)
                    if rms > max_rms:
                        max_rms = rms
                    for hz in peaks:
                        amp = _tone_amplitude(chunk_samples, rate, hz)
                        if amp > peaks[hz]:
                            peaks[hz] = amp
                    if matches_tone(chunk_samples, rate):
                        return True
                    del samples[:window]
    raise AssertionError(f"Recorded message playback did not reproduce the injected tone ({stats_summary()})")
