#!/usr/bin/env python3
"""Наблюдение за каналом: держит приём с включённым декодером и показывает,
что поймано.

    python3 tools/monitor-channel.py 144800000 aprs 600
    python3 tools/monitor-channel.py 1090000000 adsb 600

Частота в герцах, декодер (aprs, pocsag, adsb), сколько секунд держать.
"""

import asyncio
import json
import sys
import time
import urllib.request

import websockets

BASE = "http://127.0.0.1:8073"
MODES = {"aprs": "NFM", "pocsag": "NFM", "adsb": "AM", "ft8": "USB"}


def api(path: str, payload: dict | None = None):
    req = urllib.request.Request(
        BASE + path,
        data=json.dumps(payload).encode() if payload is not None else None,
        headers={"content-type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=20) as r:
        return json.load(r)


async def main(hz: int, kind: str, seconds: int) -> int:
    mode = MODES.get(kind, "NFM")
    res = api("/api/tune", {"center_hz": hz})
    if not res.get("ok"):
        print("настройка не прошла:", res)
        return 1
    print(f"на {hz/1e6:.3f} МГц, режим {mode}, декодер {kind}, держим {seconds} с")

    seen = set()
    end = time.time() + seconds
    while time.time() < end:
        try:
            async with websockets.connect(f"{BASE.replace('http','ws')}/ws", max_size=None) as ws:
                await ws.send(json.dumps({"cmd": "audio", "on": True, "mode": mode, "offset_hz": 0}))
                if kind != "adsb":
                    await ws.send(json.dumps({"cmd": "decoder", "kind": kind, "on": True}))

                while time.time() < end:
                    try:
                        await asyncio.wait_for(ws.recv(), timeout=2.0)
                    except asyncio.TimeoutError:
                        pass
                    try:
                        path = "/api/aircraft" if kind == "adsb" else "/api/heard"
                        for item in api(path):
                            key = json.dumps(item, sort_keys=True, ensure_ascii=False)
                            if key in seen:
                                continue
                            seen.add(key)
                            stamp = time.strftime("%H:%M:%S")
                            if kind == "adsb":
                                print(f"[{stamp}] борт {item.get('icao')} {item.get('callsign') or ''} "
                                      f"выс {item.get('alt_ft')} скорость {item.get('speed_kt')}")
                            else:
                                text = item.get("text") or item.get("id") or "без текста"
                                print(f"[{stamp}] {text}")
                    except Exception:  # noqa: BLE001
                        pass
        except Exception as e:  # noqa: BLE001
            # сервер мог перезапуститься — ждём и подключаемся снова
            print(f"связь оборвалась ({type(e).__name__}), переподключаюсь")
            await asyncio.sleep(2)
            continue
        break

    print(f"итого поймано: {len(seen)}")
    return 0 if seen else 2


if __name__ == "__main__":
    if len(sys.argv) < 3:
        print(__doc__)
        sys.exit(1)
    sys.exit(asyncio.run(main(int(sys.argv[1]), sys.argv[2], int(sys.argv[3]) if len(sys.argv) > 3 else 300)))
