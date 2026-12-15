#!/usr/bin/env python3
"""Разбор захвата 1090 МГц: где импульсы, какая амплитуда, ловится ли преамбула."""
import numpy as np

raw = np.fromfile("/tmp/adsb.iq", dtype=np.uint8).astype(np.float32)
i = raw[0::2] - 127.5
q = raw[1::2] - 127.5
mag = np.sqrt(i * i + q * q)

rate = 2_400_000.0
us = rate / 1e6

print(f"отсчётов: {len(mag)} ({len(mag)/rate:.2f} с)")
print(f"огибающая: мин {mag.min():.0f}, медиана {np.median(mag):.0f}, "
      f"99% {np.percentile(mag, 99):.0f}, макс {mag.max():.0f}")

median = float(np.median(mag))
high = median * 2.0
print(f"порог: {high:.0f}, выше него {float((mag > high).mean())*100:.2f}% отсчётов")

# ищем преамбулы: импульсы 0, 1, 3.5, 4.5 мкс
idx = np.flatnonzero(mag > high)
print(f"точек выше порога: {len(idx)}")

def peak(pos, tol=0.4 * us):
    lo = max(0, int(pos - tol))
    hi = min(len(mag) - 1, int(pos + tol))
    return float(mag[lo:hi + 1].max()) if hi >= lo else 0.0

crc_poly = 0xFFF409

def crc_ok(bits):
    crc = 0
    for b in bits:
        top = (crc >> 23) & 1
        crc = ((crc << 1) & 0xFFFFFF) | b
        if top:
            crc ^= crc_poly
    return crc == 0

found = 0
checked = 0
for start in idx[:200000]:
    base = float(start)
    p0 = peak(base)
    if p0 <= high:
        continue
    p1 = peak(base + 1.0 * us)
    p2 = peak(base + 3.5 * us)
    p3 = peak(base + 4.5 * us)
    if not (p1 > high and p2 > median * 1.35 and p3 > median * 1.35):
        continue
    checked += 1
    bits = []
    msg = base + 8.0 * us
    for b in range(112):
        begin = msg + b * us
        first = peak(begin + 0.25 * us, 0.22 * us)
        second = peak(begin + 0.75 * us, 0.22 * us)
        bits.append(1 if first > second else 0)
    if bits[0:5] != [1, 0, 0, 0, 1] and bits[0] == 0:
        pass
    if not crc_ok(bits):
        continue
    df = int("".join(map(str, bits[0:5])), 2)
    icao = int("".join(map(str, bits[8:32])), 2)
    found += 1
    print(f"сообщение: DF{df} борт {icao:06X} начало {start/rate*1e3:.3f} мс")
    if found > 5:
        break

print(f"проверено кандидатов: {checked}, разобрано сообщений: {found}")
