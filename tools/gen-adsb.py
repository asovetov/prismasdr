#!/usr/bin/env python3
"""Генератор сигнала ADS-B (1090ES) в формате, который едят rtl_sdr и dump1090.

Сделан независимо от кода приёмника: кадр собирается по спецификации, затем
модулируется импульсно-позиционным кодом. Нужен, чтобы проверять наш
демодулятор на сигнале, которого он не видел.

    python3 tools/gen-adsb.py /tmp/adsb-ref.iq

Пишет беззнаковые IQ (по байту на компоненту), 2,0 Мвыб/с — родная ставка
dump1090. Кадр: позывной R1ABC, борт 0x4CA1FA, высота 35000 футов.
"""

import struct
import sys

RATE = 2_000_000
SAMPLES_PER_US = RATE // 1_000_000
TOTAL_BITS = 112
PREAMBLE_US = 8.0


def crc24(bits: int, length: int) -> int:
    """CRC-24 по полиному 0xFFF409, как в Mode S."""
    poly = 0xFFF409
    crc = 0
    for i in range(length):
        bit = (bits >> (length - 1 - i)) & 1
        top = (crc >> 23) & 1
        crc = ((crc << 1) & 0xFFFFFF)
        if top ^ bit:
            crc ^= poly
    return crc & 0xFFFFFF


def encode_callsign(callsign: str) -> int:
    """Позывной в 48 бит: по шесть бит на знак, таблица из спецификации."""
    alphabet = "#ABCDEFGHIJKLMNOPQRSTUVWXYZ#####_###############0123456789######"
    value = 0
    text = callsign.upper().ljust(8)[:8]
    for ch in text:
        idx = alphabet.find(ch)
        value = (value << 6) | (idx if idx >= 0 else 32)
    return value


def build_identification(icao: int, callsign: str, category: int = 0) -> int:
    """DF17, тип 4: опознавание."""
    df_ca = (17 << 3) | 5
    me = (4 << 3) | category
    me = (me << 48) | encode_callsign(callsign)
    first88 = (df_ca << 80) | (icao << 56) | me
    parity = crc24(first88, 88)
    return (first88 << 24) | parity


def build_altitude(icao: int, alt_ft: int) -> int:
    """DF17, тип 11: барометрическая высота, без координат."""
    df_ca = (17 << 3) | 5
    tc = 11
    n = max(0, min(0x7FF, (alt_ft + 1000) // 25))
    me = (tc << 51) | (n << 36)
    first88 = (df_ca << 80) | (icao << 56) | me
    parity = crc24(first88, 88)
    return (first88 << 24) | parity


def modulate(frame: int, rate: int = RATE) -> bytes:
    """Импульсно-позиционная модуляция: преамбула и 112 бит по микросекунде."""
    sps = rate // 1_000_000  # отсчётов в микросекунде
    out = bytearray()

    def pulse(duration_us: float) -> None:
        count = int(round(duration_us * sps))
        for _ in range(count):
            out.extend((200, 127))  # I в максимуме, Q по нулю

    def silence(duration_us: float) -> None:
        count = int(round(duration_us * sps))
        for _ in range(count):
            out.extend((127, 127))

    # преамбула: импульсы 0–0,5, 1–1,5, 3,5–4 и 4,5–5 мкс
    pulse(0.5)
    silence(0.5)
    pulse(0.5)
    silence(2.0)
    pulse(0.5)
    silence(0.5)
    pulse(0.5)
    silence(3.0)

    # биты: единица — импульс в начале, ноль — в середине
    for i in range(TOTAL_BITS):
        bit = (frame >> (TOTAL_BITS - 1 - i)) & 1
        if bit:
            pulse(0.5)
            silence(0.5)
        else:
            silence(0.5)
            pulse(0.5)

    # хвост, чтобы приёмник успел отдать последний отсчёт
    silence(20.0)
    return bytes(out)


def main(path: str) -> int:
    frames = [
        build_identification(0x4CA1FA, "R1ABC"),
        build_altitude(0x4CA1FA, 35000),
    ]
    data = bytearray()
    # тишина в начале: dump1090 ловит окно и не любит, когда файл начинается
    # с самого импульса
    data.extend(bytes([127, 127]) * (RATE // 1000))
    for _ in range(10):
        for f in frames:
            data.extend(modulate(f))

    with open(path, "wb") as fh:
        fh.write(data)

    print(f"записано {len(data)} байт ({len(data)//2} отсчётов) в {path}")
    for f in frames:
        print(f"  кадр {f:028X}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1] if len(sys.argv) > 1 else "/tmp/adsb-ref.iq"))
