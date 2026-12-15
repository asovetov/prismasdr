#!/usr/bin/env python3
"""Захват IQ с живого эфира на 1090 МГц и разбор настоящих сообщений ADS-B.

Нужно для проверки демодулятора на реальном сигнале: синтетика проверяет
арифметику, но не то, как сигнал выглядит после свистка.
"""
import ctypes
import sys
import numpy as np

lib = ctypes.CDLL("librtlsdr.so.0")
P = ctypes.c_void_p
lib.rtlsdr_open.argtypes = [ctypes.POINTER(P), ctypes.c_uint32]
lib.rtlsdr_set_center_freq.argtypes = [P, ctypes.c_uint32]
lib.rtlsdr_set_sample_rate.argtypes = [P, ctypes.c_uint32]
lib.rtlsdr_set_tuner_gain_mode.argtypes = [P, ctypes.c_int]
lib.rtlsdr_set_direct_sampling.argtypes = [P, ctypes.c_int]
lib.rtlsdr_set_agc_mode.argtypes = [P, ctypes.c_int]
lib.rtlsdr_set_tuner_gain.argtypes = [P, ctypes.c_int]
lib.rtlsdr_reset_buffer.argtypes = [P]
lib.rtlsdr_read_sync.argtypes = [P, ctypes.c_void_p, ctypes.c_int, ctypes.POINTER(ctypes.c_int)]
lib.rtlsdr_close.argtypes = [P]

RATE = 2_400_000
SECONDS = 4


def capture(path):
    dev = P()
    if lib.rtlsdr_open(ctypes.byref(dev), 0) != 0:
        sys.exit("свисток занят: остановите службу prismasdr")
    # свисток мог остаться в режиме прямой оцифровки после КВ: на 1090 МГц
    # это даёт тишину, потому что тюнер отключён
    lib.rtlsdr_set_direct_sampling(dev, 0)
    lib.rtlsdr_set_center_freq(dev, 1_090_000_000)
    lib.rtlsdr_set_sample_rate(dev, RATE)
    lib.rtlsdr_set_agc_mode(dev, 1)
    lib.rtlsdr_set_tuner_gain_mode(dev, 0)  # автоматика: подстраивается под эфир
    lib.rtlsdr_reset_buffer(dev)
    import time
    time.sleep(0.5)

    total = RATE * SECONDS * 2
    buf = (ctypes.c_ubyte * total)()
    got = ctypes.c_int(0)
    filled = 0
    chunk = 262_144
    view = np.frombuffer(buf, dtype=np.uint8)
    while filled + chunk < total:
        rc = lib.rtlsdr_read_sync(dev, ctypes.byref(buf, filled), chunk, ctypes.byref(got))
        if rc != 0 or got.value <= 0:
            break
        filled += got.value
    lib.rtlsdr_close(dev)
    data = view[:filled].copy()
    np.save(path, data)
    print(f"записано {filled} байт ({filled / 2 / RATE:.1f} с) в {path}")
    return data


def envelope(data):
    i = data[0::2].astype(np.float32) - 127.5
    q = data[1::2].astype(np.float32) - 127.5
    return np.sqrt(i * i + q * q)


def decode(path):
    data = np.load(path)
    mag = envelope(data)
    us = 2.4
    noise = np.median(mag[::7])
    high = max(noise * 2.0, 2.0)
    mid = max(noise * 1.35, 1.6)
    print(f"шум {noise:.1f}, порог {high:.1f}")

    def peak(pos, tol):
        lo = max(0, int(pos - tol))
        hi = min(len(mag) - 1, int(pos + tol))
        return mag[lo:hi + 1].max() if hi >= lo else 0.0

    found = 0
    hits = 0
    i = 0
    need = int((8 + 112 * 0.5) * us)
    while i + need < len(mag):
        p0 = peak(i, 0.4 * us)
        p1 = peak(i + 1.0 * us, 0.35 * us)
        p2 = peak(i + 3.5 * us, 0.35 * us)
        p3 = peak(i + 4.5 * us, 0.35 * us)
        g0 = peak(i + 2.25 * us, 0.3 * us)
        ge = peak(i + 5.5 * us, 0.3 * us)
        if not (p0 > high and p1 > high and p2 > mid and p3 > mid and g0 < high and ge < high):
            i += 1
            continue
        found += 1

        def val(pos):
            x = int(np.floor(pos))
            if x + 1 >= len(mag):
                return float(mag[-1])
            f = pos - x
            return float(mag[x] * (1 - f) + mag[x + 1] * f)

        bits = []
        start = i + 8.0 * us
        for b in range(112):
            begin = start + b * 0.5 * us
            half = 0.25 * us
            e1 = sum(val(begin + half * (k + 0.5) / 3) for k in range(3))
            e2 = sum(val(begin + half + half * (k + 0.5) / 3) for k in range(3))
            bits.append(1 if e1 > e2 else 0)

        out = bytearray()
        for k in range(0, 112, 8):
            v = 0
            for bit in bits[k:k + 8]:
                v = (v << 1) | bit
            out.append(v)

        if crc_ok(out):
            hits += 1
            df = out[0] >> 3
            print(f"  кадр DF{df} icao {out[1]:02X}{out[2]:02X}{out[3]:02X}: "
                  + " ".join(f"{x:02X}" for x in out))
        i += int(112 * 0.5 * us)
    print(f"преамбул {found}, разобрано {hits}")


def crc_ok(bits14):
    poly = 0xFFF409
    data = int.from_bytes(bytes(bits14), "big")
    msg = data >> 24
    got = data & 0xFFFFFF
    crc = 0
    for i in range(87):
        if (msg >> (86 - i)) & 1:
            crc ^= poly << (86 - i - 62) if False else 0
    # проще: побитовый сдвиг
    reg = msg << 24
    reg |= got
    for _ in range(112 - 24):
        if reg & (1 << 111):
            reg ^= (0x1FFF409 << 88)
        reg <<= 1
        reg &= (1 << 112) - 1
    return (reg >> 88) == 0


if __name__ == "__main__":
    path = "/tmp/adsb-iq.npy"
    if len(sys.argv) > 1 and sys.argv[1] == "decode":
        decode(path)
    else:
        capture(path)
        decode(path)
