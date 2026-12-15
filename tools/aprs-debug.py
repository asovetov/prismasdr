#!/usr/bin/env python3
"""Отладка APRS: сборка кадра, модуляция AFSK, демодуляция — где рвётся."""
import numpy as np

RATE = 48000.0
SPB = int(RATE / 1200)

def crc16(data: bytes) -> int:
    crc = 0xFFFF
    for b in data:
        crc ^= b
        for _ in range(8):
            crc = (crc >> 1) ^ 0x8408 if crc & 1 else crc >> 1
    return crc ^ 0xFFFF

def addr(call, ssid, last):
    name = call.ljust(6)[:6]
    out = [(ord(c) << 1) & 0xFF for c in name]
    out.append(0x60 | (ssid << 1) | (1 if last else 0))
    return out

def build(src, dst, info):
    body = bytes(addr(dst, 0, False) + addr(src, 9, True) + [0x03, 0xF0]) + info.encode()
    fcs = crc16(body)
    return body + bytes([fcs & 0xFF, fcs >> 8])

def to_bits(packet):
    bits = [0, 1, 1, 1, 1, 1, 1, 0]
    ones = 0
    for b in packet:
        for k in range(7, -1, -1):
            bit = (b >> k) & 1
            bits.append(bit)
            if bit:
                ones += 1
                if ones == 5:
                    bits.append(0)
                    ones = 0
            else:
                ones = 0
    bits += [0, 1, 1, 1, 1, 1, 1, 0]
    return bits

def modulate(bits):
    audio = []
    tone = 1200.0
    for bit in bits:
        if bit == 0:
            tone = 2200.0 if tone == 1200.0 else 1200.0
        n = SPB
        for k in range(n):
            audio.append(0.8 * np.sin(2 * np.pi * tone * k / RATE))
    return np.array(audio, dtype=np.float32)

def demodulate(audio):
    bits = []
    prev = None
    idx = 0
    while idx + SPB <= len(audio):
        seg = audio[idx:idx + SPB]
        t = np.arange(SPB) / RATE
        e1200 = np.sum(seg * np.cos(2 * np.pi * 1200 * t)) ** 2 + np.sum(seg * np.sin(2 * np.pi * 1200 * t)) ** 2
        e2200 = np.sum(seg * np.cos(2 * np.pi * 2200 * t)) ** 2 + np.sum(seg * np.sin(2 * np.pi * 2200 * t)) ** 2
        tone_high = e2200 > e1200
        if prev is not None:
            bits.append(1 if tone_high == prev else 0)
        prev = tone_high
        idx += SPB
    return bits

info = "!5956.32N/03018.65E>Привет"
packet = build("R1ABC", "APRS", info)
bits = to_bits(packet)
audio = modulate(bits)
got = demodulate(audio)

print(f"бит отправлено {len(bits)}, принято {len(got)}")
def as_str(bs):
    return "".join(str(b) for b in bs[8:40])
print("отправлено:", as_str(bits))
print("принято:   ", as_str(got))
diff = [i for i, (a, b) in enumerate(zip(bits[1:], got)) if a != b]
print(f"расхождений {len(diff)}, первые {diff[:12]}")

# ищем флаги
flags = [i for i in range(len(got) - 7) if got[i:i+8] == [0,1,1,1,1,1,1,0]]
print("флаги в принятом:", flags[:6])
