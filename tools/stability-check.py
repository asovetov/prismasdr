#!/usr/bin/env python3
"""Проверка устойчивости свистка: сначала без клиентов, потом с клиентом и звуком."""
import json
import os
import subprocess
import sys
import time


BIN = "/home/asovetov/proj/prismasdr/target/release/prismasdr"
LOG = "/tmp/prisma-test.log"


def device_present() -> bool:
    out = subprocess.run(["lsusb"], capture_output=True, text=True).stdout
    return "0bda:2838" in out


def wait_device(limit: float) -> bool:
    start = time.time()
    while time.time() - start < limit:
        if device_present():
            return True
        time.sleep(0.5)
    return False


def uptime_seconds(poll: float = 1.0, limit: float = 90.0) -> float:
    start = time.time()
    while time.time() - start < limit:
        if not device_present():
            return time.time() - start
        time.sleep(poll)
    return limit


def main() -> int:
    print("жду свисток…", flush=True)
    if not wait_device(300):
        print("свисток так и не появился")
        return 2

    subprocess.run(["pkill", "-x", "prismasdr"], capture_output=True)
    time.sleep(1)
    if not device_present():
        print("свисток пропал до старта сервера")
        return 2

    log = open(LOG, "w")
    srv = subprocess.Popen([BIN], stdout=log, stderr=subprocess.STDOUT)
    time.sleep(3)

    if not device_present():
        print("БЕЗ КЛИЕНТОВ: свисток отвалился в первые 3 секунды")
        srv.terminate()
        return 1

    print("фаза 1: сервер работает, клиентов нет", flush=True)
    lived = uptime_seconds(limit=60)
    print(f"БЕЗ КЛИЕНТОВ прожил: {lived:.0f} с", flush=True)

    if lived < 60:
        srv.terminate()
        print("ИТОГ: рвётся без всякой нагрузки — дело не в обработке")
        return 1

    print("фаза 2: подключаю клиента и включаю звук", flush=True)
    try:
        import asyncio
        import websockets
    except ImportError:
        print("нет модуля websockets, фазу 2 пропускаю")
        srv.terminate()
        return 0

    async def client():
        frames = 0
        audio = 0
        async with websockets.connect("ws://127.0.0.1:8073/ws", max_size=None) as ws:
            await ws.send(json.dumps({"cmd": "audio", "on": True, "mode": "WFM", "offset_hz": 0}))
            end = time.time() + 30
            while time.time() < end:
                try:
                    msg = await asyncio.wait_for(ws.recv(), timeout=2)
                except asyncio.TimeoutError:
                    break
                if isinstance(msg, bytes) and msg:
                    if msg[0] == 0x01:
                        frames += 1
                    elif msg[0] == 0x02:
                        audio += 1
        return frames, audio

    frames, audio = asyncio.run(client())
    print(f"СО ЗВУКОМ за 30 с: кадров водопада {frames}, кадров звука {audio}", flush=True)
    print(f"свисток после нагрузки: {'на месте' if device_present() else 'отвалился'}")
    srv.terminate()
    return 0


if __name__ == "__main__":
    sys.exit(main())
