#!/usr/bin/env python3
"""Поиск правильной сетки битов на живой записи ADS-B.

Перебираем смещение кадра и способ среза бита, считаем CRC-24 и смотрим,
при каких настройках появляются настоящие сообщения.
"""
import numpy as np

POLY = 0xFFF409


def crc24(bits14: bytes) -> bool:
    data = int.from_bytes(bits14, "big")
    reg = data << 24
    for _ in range(112):
        if reg & (1 << 135):
            reg ^= (POLY << 112)
        reg <<= 1
    return (reg & ((1 << 136) - 1)) == 0


def crc_ok(b14: bytes) -> bool:
    """CRC-24 Mode S: делим сообщение на полином, остаток должен быть нулевым."""
    msg = int.from_bytes(b14, "big") >> 24
    crcv = int.from_bytes(b14, "big") & 0xFFFFFF
    reg = msg << 24 | crcv
    n = 112
    for i in range(n - 24):
        if reg & (1 << (n - 1 - i)):
            reg ^= POLY << (n - 1 - i - 23)
            reg &= (1 << n) - 1
    return reg == 0


data = np.load("/tmp/adsb-iq.npy")
i = data[0::2].astype(np.float32) - 127.5
q = data[1::2].astype(np.float32) - 127.5
mag = np.sqrt(i * i + q * q)
print("шум:", np.median(mag[::7]), "макс:", mag.max())

us = 2.4
noise = np.median(mag[::7])
high = max(noise * 2.0, 2.0)
mid = max(noise * 1.35, 1.6)


def peak(pos, tol):
    lo = max(0, int(pos - tol))
    hi = min(len(mag) - 1, int(pos + tol))
    return mag[lo:hi + 1].max() if hi >= lo else 0.0


# ищем кандидатов и проверяем при разных способах среза
found = []
pos = 0
need = int((8 + 112 * 0.5) * us)
while pos + need < len(mag) and len(found) < 400:
    p0 = peak(pos, 0.4 * us)
    p1 = peak(pos + 1.0 * us, 0.35 * us)
    p2 = peak(pos + 3.5 * us, 0.35 * us)
    p3 = peak(pos + 4.5 * us, 0.35 * us)
    g0 = peak(pos + 2.25 * us, 0.3 * us)
    ge = peak(pos + 5.5 * us, 0.3 * us)
    if p0 > high and p1 > high and p2 > mid and p3 > mid and g0 < high and ge < high:
        found.append(pos)
        pos += int(112 * 0.5 * us)
    else:
        pos += 1
print("кандидатов:", len(found))


def val(pos):
    x = int(np.floor(pos))
    if x + 1 >= len(mag):
        return float(mag[-1])
    f = pos - x
    return float(mag[x] * (1 - f) + mag[x + 1] * f)


def bits_of(base, method):
    bits = []
    start = base + 8.0 * us
    for b in range(112):
        begin = start + b * 0.5 * us
        if method == "halves":
            half = 0.25 * us
            e1 = sum(val(begin + half * (k + 0.5) / 4) for k in range(4))
            e2 = sum(val(begin + half + half * (k + 0.5) / 4) for k in range(4))
            bits.append(1 if e1 > e2 else 0)
        elif method == "argmax":
            lo, hi = int(round(begin)), int(round(begin + 0.5 * us))
            seg = mag[lo:hi + 1]
            if len(seg) == 0:
                bits.append(0)
                continue
            best = lo + int(np.argmax(seg))
            d1 = abs(best - round(begin))
            d0 = abs(best - round(begin + 0.25 * us))
            bits.append(1 if d1 <= d0 else 0)
        elif method == "thresh":
            # порог: если в первой половине пик выше, чем во второй
            e1 = peak(begin, 0.12 * us)
            e2 = peak(begin + 0.25 * us, 0.12 * us)
            bits.append(1 if e1 > e2 else 0)
    return bits


def to_bytes(bits):
    out = bytearray()
    for k in range(0, 112, 8):
        v = 0
        for bit in bits[k:k + 8]:
            v = (v << 1) | bit
        out.append(v)
    return out


for method in ("halves", "argmax", "thresh"):
    hits = 0
    sample = None
    for base in found[:400]:
        b = to_bytes(bits_of(base, method))
        if crc_ok(b):
            hits += 1
            if sample is None:
                sample = b
                base_ok = base
    print(f"{method}: годных кадров {hits}")
    if sample:
        print("   например:", " ".join(f"{x:02X}" for x in sample), "base", base_ok)
