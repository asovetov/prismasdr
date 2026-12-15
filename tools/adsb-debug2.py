#!/usr/bin/env python3
"""Отладка демодулятора ADS-B: синтез по стандарту и разбор того же сигнала."""
import numpy as np

RATE = 2_400_000.0
US = RATE / 1e6  # отсчётов в микросекунде


def synth(bytes14, rate=RATE, noise=12.0):
    us = rate / 1e6
    total = int((8.0 + 112 * 0.5) * us) + 16
    amp = np.zeros(total)

    def mark(pos, level=1.0, width_us=0.5):
        start = int(round(pos * us))
        length = max(1, int(round(width_us * us)))
        for k in range(length):
            s = start + k
            if 0 <= s < len(amp):
                w = np.sin((k + 0.5) / length * np.pi)
                amp[s] = max(amp[s], level * w)

    for p in (0.0, 1.0, 3.5, 4.5):
        mark(p)
    for b in range(112):
        bit = (bytes14[b // 8] >> (7 - (b % 8))) & 1
        mark(8.0 + b * 0.5 + (0.0 if bit else 0.25))

    rng = np.random.default_rng(1)
    n = rng.uniform(-0.5, 0.5, total) * noise
    i = np.clip(amp * 90.0 + 127.5 + n, 0, 255).astype(np.uint8)
    q = np.clip(127.5 + n, 0, 255).astype(np.uint8)
    return i, q


def envelope(i, q):
    return np.sqrt((i.astype(float) - 127.5) ** 2 + (q.astype(float) - 127.5) ** 2)


def preamble_at(mag, base, us):
    def peak(pos, tol):
        lo = max(0, int(pos - tol))
        hi = min(len(mag) - 1, int(pos + tol))
        return mag[lo:hi + 1].max() if hi >= lo else 0.0

    p0 = peak(base, 0.4 * us)
    p1 = peak(base + 1.0 * us, 0.35 * us)
    p2 = peak(base + 3.5 * us, 0.35 * us)
    p3 = peak(base + 4.5 * us, 0.35 * us)
    return p0, p1, p2, p3


MSG = bytes.fromhex("8D4840D6202CC371C32CE0576098")
i, q = synth(MSG, noise=0.0)
mag = envelope(i, q)

print("размах огибающей:", mag.min(), mag.max())
print("пики в первых 6 мкс:", [round(float(mag[int(k * US)]), 0) for k in range(6)])

# где стоит преамбула
for base in (0, 1, 2):
    print(f"base={base}: пики", tuple(round(float(v), 0) for v in preamble_at(mag, base, US)))

base = 0
start = base + 8.0 * US
print("длина кадра:", len(mag), "нужно:", (8 + 112 * 0.5) * US)

for method in ("peak", "halves"):
    bits = []
    for b in range(112):
        begin = start + b * 0.5 * US
        if method == "peak":
            lo, hi = int(round(begin)), max(int(round(begin)), int(round(begin + 0.5 * US)))
            seg = mag[lo:hi + 1]
            best = lo + int(np.argmax(seg)) if len(seg) else lo
            d_one = abs(best - round(begin))
            d_zero = abs(best - round(begin + 0.25 * US))
            bits.append(1 if d_one <= d_zero else 0)
        else:
            half = 0.25 * US

            def val(pos):
                x = int(np.floor(pos))
                if x + 1 >= len(mag):
                    return mag[-1]
                f = pos - x
                return mag[x] * (1 - f) + mag[x + 1] * f

            e1 = sum(val(begin + half * (k + 0.5) / 3) for k in range(3))
            e2 = sum(val(begin + half + half * (k + 0.5) / 3) for k in range(3))
            bits.append(1 if e1 > e2 else 0)

    got = bytearray()
    for k in range(0, 112, 8):
        v = 0
        for bit in bits[k:k + 8]:
            v = (v << 1) | bit
        got.append(v)
    want = list(MSG)
    print(f"\n{method}:")
    print("  получено:", " ".join(f"{x:02X}" for x in got[:14]))
    print("  надо:    ", " ".join(f"{x:02X}" for x in want))
    diff = [k for k in range(14) if got[k] != want[k]]
    print("  расходятся байты:", diff)
