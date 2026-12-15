#!/usr/bin/env python3
"""Записать 15 секунд звука с приёмника и прогнать через jt9.

Имя файла содержит время UTC: jt9 берёт из него метку для строк декода.
"""
import asyncio, json, struct, sys, subprocess, time, urllib.request, wave
from datetime import datetime, timezone
from pathlib import Path

import websockets

SERVER = "ws://127.0.0.1:8073/ws"


def tune(hz):
    req = urllib.request.Request(
        "http://127.0.0.1:8073/api/tune",
        data=json.dumps({"center_hz": hz}).encode(),
        headers={"content-type": "application/json"},
    )
    urllib.request.urlopen(req, timeout=5).read()


async def capture(seconds=15.0):
    pcm = []
    async with websockets.connect(SERVER, max_size=None) as ws:
        await ws.send(json.dumps({"cmd": "audio", "on": True, "mode": "USB", "offset_hz": 0}))
        await ws.send(json.dumps({"cmd": "filter", "low_hz": 200, "high_hz": 2800, "taps": 255}))
        loop = asyncio.get_running_loop()
        end = loop.time() + seconds
        while loop.time() < end:
            try:
                msg = await asyncio.wait_for(ws.recv(), timeout=2.0)
            except asyncio.TimeoutError:
                continue
            if isinstance(msg, bytes) and msg and msg[0] == 2:
                n = struct.unpack("<H", msg[5:7])[0]
                pcm.extend(struct.unpack(f"<{n}h", msg[8:8 + n * 2]))
    return pcm


def save_wav(path: Path, pcm48, rate=48000, out_rate=12000, seconds=15.0):
    step = rate // out_rate
    mono = []
    for i in range(0, len(pcm48) - step, step):
        mono.append(sum(pcm48[i:i + step]) // step)
    # jt9 ждёт ровно 15 секунд: короткий файл он отвергает с «EOF on input file»
    want = int(seconds * out_rate)
    mono = mono[:want] + [0] * max(0, want - len(mono))
    with wave.open(str(path), "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(out_rate)
        w.writeframes(struct.pack(f"<{len(mono)}h", *mono))
    return len(mono) / out_rate


def main():
    freq = int(sys.argv[1]) if len(sys.argv) > 1 else 7074000
    tune(freq)
    # ждём границу 15-секундного окна: jt9 считает время файла началом слота
    now = datetime.now(timezone.utc)
    wait = 15 - (now.second % 15) - now.microsecond / 1e6
    if wait < 2:
        wait += 15
    print(f"настроен на {freq/1e6:.3f} МГц, жду границу окна {wait:.1f} с")
    time.sleep(wait)
    pcm = asyncio.run(capture(15.2))
    print(f"получено {len(pcm)} отсчётов при 48 кГц")

    now = datetime.now(timezone.utc)
    path = Path(f"/tmp/{now.strftime('%y%m%d_%H%M%S')}.wav")
    dur = save_wav(path, pcm)
    rms = (sum(s * s for s in pcm[:48000]) / 48000) ** 0.5 if pcm else 0
    print(f"файл {path.name}, {dur:.1f} с, уровень {rms:.0f}")

    out = subprocess.run(["jt9", "-8", str(path)], capture_output=True, text=True, timeout=180)
    lines = [l for l in (out.stdout or "").split("\n") if l.strip()]
    print(f"jt9 вернул {len(lines)} строк")
    for l in lines[:15]:
        print("  ", l)
    if out.returncode:
        print("код", out.returncode, out.stderr[:200])


if __name__ == "__main__":
    main()
