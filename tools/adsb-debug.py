#!/usr/bin/env python3
"""Отладка демодулятора ADS-B на синтезированном сигнале: быстро и без сборки."""
import math
import numpy as np

RATE = 2_400_000.0
US = RATE / 1e6
MSG = bytes.fromhex("8D4840D6202CC371C32CE0576098")


def synth(msg: bytes, noise: float = 12.0) -> np.ndarray:
    n = int(150 * US)
    amp = np.zeros(n)
    bars = [0.0, 1.0, 3.5, 4.5]

    def mark(start_us):
        length = int(0.5 * US)
        s = int(round(start_us * US))
        for k in range(length):
            if s + k < n:
                w = math.sin((k + 0.5) / length * math.pi)
                amp[s + k] = max(amp[s + k], w)

    for b in bars:
        mark(b)
    for bit in range(112):
        v = (msg[bit // 8] >> (7 - bit % 8)) & 1
        mark(8.0 + bit + (0.0 if v else 0.5))

    rng = np.random.default_rng(7)
    nz = rng.uniform(-0.5, 0.5, n) * noise
    i = np.clip(amp * 90 + 127.5 + nz, 0, 255).astype(np.uint8)
    q = np.clip(127.5 + nz, 0, 255).astype(np.uint8)
    iq = np.empty(n * 2, dtype=np.uint8)
    iq[0::2] = i
    iq[1::2] = q
    return iq


def mag_of(iq: np.ndarray) -> np.ndarray:
    i = iq[0::2].astype(np.float32) - 127.5
    q = iq[1::2].astype(np.float32) - 127.5
    return np.sqrt(i * i + q * q)


def peak(mag, pos, tol):
    lo = max(0, int(pos - tol))
    hi = min(len(mag) - 1, int(pos + tol))
    return float(mag[lo:hi + 1].max()) if hi >= lo else 0.0


def crc_ok(bits):
    crc = 0
    for b in bits:
        top = (crc >> 23) & 1
        crc = ((crc << 1) & 0xFFFFFF) | b
        if top:
            crc ^= 0xFFF409
    return crc == 0


def detect(mag):
    sample = mag[::7]
    median = float(np.median(sample))
    high = max(median * 2.0, 2.0)
    mid = max(median * 1.35, 1.6)
    print(f"медиана {median:.1f}, high {high:.1f}, mid {mid:.1f}")

    found = []
    i = 0
    n = len(mag)
    need = int((8.0 + 112.0) * US)
    while i + need <= n:
        base = float(i)
        p0 = peak(mag, base, 0.4 * US)
        p1 = peak(mag, base + 1.0 * US, 0.35 * US)
        p2 = peak(mag, base + 3.5 * US, 0.35 * US)
        p3 = peak(mag, base + 4.5 * US, 0.35 * US)
        g0 = peak(mag, base + 2.25 * US, 0.3 * US)
        ge = peak(mag, base + 5.5 * US, 0.3 * US)
        ok = (p0 > high and p1 > high and p2 > mid and p3 > mid
              and g0 < high and ge < high)
        if i < 3:
            print(f"i={i}: p0={p0:.0f} p1={p1:.0f} p2={p2:.0f} p3={p3:.0f} "
                  f"g0={g0:.0f} ge={ge:.0f} -> {ok}")
        if not ok:
            i += 1
            continue
        start = base + 8.0 * US
        bits = []
        for b in range(112):
            begin = start + b * US
            # ищем, где внутри бита стоит импульс: в первой половине — единица
            lo = int(round(begin))
            hi = int(round(begin + US))
            if hi >= len(mag):
                bits.append(0)
                continue
            seg = mag[lo:hi]
            pos = lo + int(np.argmax(seg)) if len(seg) else lo
            # сравниваем с двумя возможными позициями импульса, а не с серединой:
            # отсчёты квантованы, и «середина» съезжает на пол-отсчёта
            pos_one = int(round(begin))
            pos_zero = int(round(begin + 0.5 * US))
            bits.append(1 if abs(pos - pos_one) <= abs(pos - pos_zero) else 0)
        expected0 = [1 if (MSG[b//8] >> (7-b%8)) & 1 else 0 for b in range(112)]
        for b in (29, 48, 54):
            begin = start + b * US
            lo1, hi1 = max(0,int(begin+0.25*US-0.25*US)), min(len(mag)-1,int(begin+0.25*US+0.25*US))
            lo2, hi2 = max(0,int(begin+0.75*US-0.25*US)), min(len(mag)-1,int(begin+0.75*US+0.25*US))
            print(f"  бит {b}: окна [{lo1},{hi1}] и [{lo2},{hi2}], "
                  f"значения {[int(v) for v in mag[lo1:hi2+2]]}, "
                  f"ожидалось {expected0[b]}")
        i = int(start) + int(112 * US)
        expected = [1 if (MSG[b//8] >> (7-b%8)) & 1 else 0 for b in range(112)]
        diff = [b for b in range(112) if bits[b] != expected[b]]
        print(f"  бит получено, расхождений {len(diff)}: первые {diff[:10]}")
        print(f"  начало: получено {''.join(map(str,bits[:16]))} ожидалось {''.join(map(str,expected[:16]))}")
        if crc_ok(bits):
            df = int("".join(map(str, bits[:5])), 2)
            icao = int("".join(map(str, bits[8:32])), 2)
            found.append((df, icao))
    return found


iq = synth(MSG)
mag = mag_of(iq)
print("профиль первых 30:", [int(v) for v in mag[:30]])
res = detect(mag)
print("разобрано:", [(f"DF{d}", f"{a:06X}") for d, a in res])
