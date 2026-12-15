#!/usr/bin/env python3
"""Проверка приёма на нескольких частотах сразу.

Для каждой частоты: ставим её через API, считаем кадры спектра, пакеты звука
и средний уровень звука. Нужен запущенный сервер и подключённый прибор.

    python3 tools/check-frequencies.py
"""

import asyncio
import json
import math
import struct
import sys
import time
import urllib.request

import websockets

BASE = "http://127.0.0.1:8073"

# частота в Гц, режим, что ожидаем услышать
POINTS = [
    (500_000, "AM", "ДВ, вещание"),
    (7_074_000, "USB", "40 м, FT8"),
    (14_074_000, "USB", "20 м, FT8"),
    (100_000_000, "WFM", "вещание"),
    (145_500_000, "NFM", "двойка"),
    (433_920_000, "NFM", "ISM"),
    (1_090_000_000, "AM", "ADS-B"),
]


def tune(hz: int) -> dict:
    req = urllib.request.Request(
        f"{BASE}/api/tune",
        data=json.dumps({"center_hz": hz}).encode(),
        headers={"content-type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            return json.load(r)
    except Exception as e:  # noqa: BLE001
        return {"ok": False, "reason": str(e)}


async def measure(mode: str, seconds: float = 3.0) -> tuple[int, int, float]:
    async with websockets.connect("ws://127.0.0.1:8073/ws", max_size=None) as ws:
        await ws.send(json.dumps({"cmd": "audio", "on": True, "mode": mode, "offset_hz": 0}))
        frames = audio = 0
        levels = []
        end = time.time() + seconds
        while time.time() < end:
            try:
                msg = await asyncio.wait_for(ws.recv(), timeout=1.5)
            except asyncio.TimeoutError:
                break
            if not isinstance(msg, bytes) or not msg:
                continue
            if msg[0] == 1:
                frames += 1
            elif msg[0] == 2:
                audio += 1
                n = struct.unpack_from("<H", msg, 5)[0]
                samples = struct.unpack_from("<%dh" % n, msg, 8)
                levels.append(math.sqrt(sum(v * v for v in samples) / max(1, n)) / 32768)
        await ws.send(json.dumps({"cmd": "audio", "on": False, "mode": mode, "offset_hz": 0}))
        avg = sum(levels) / len(levels) if levels else 0.0
        return frames, audio, avg


async def main() -> int:
    print(f"{'частота':>12} {'режим':>6} {'настройка':>10} {'кадры':>7} {'звук':>6} {'уровень':>8}  что это")
    bad = 0
    for hz, mode, what in POINTS:
        res = tune(hz)
        ok = "да" if res.get("ok") else "НЕТ"
        if not res.get("ok"):
            bad += 1
            print(f"{hz/1e6:>10.3f}М {mode:>6} {ok:>10} {'-':>7} {'-':>6} {'-':>8}  {what}: {res.get('reason','')}")
            continue
        await asyncio.sleep(1.5)
        frames, audio, level = await measure(mode)
        if frames == 0:
            bad += 1
        print(f"{hz/1e6:>10.3f}М {mode:>6} {ok:>10} {frames:>7} {audio:>6} {level:>8.3f}  {what}")
    print(f"\nточек без кадров: {bad} из {len(POINTS)}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
