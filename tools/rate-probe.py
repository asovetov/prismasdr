#!/usr/bin/env python3
"""Ищет частоту дискретизации, которую свисток держит: эталоном rtl_sdr."""
import subprocess
import sys
import time

RATES = [2_400_000, 2_048_000, 1_536_000, 1_024_000]
SECONDS = 45
FREQ = "1090000000"


def present() -> bool:
    return "0bda:2838" in subprocess.run(["lsusb"], capture_output=True, text=True).stdout


def wait_device(limit: float = 300) -> bool:
    start = time.time()
    while time.time() - start < limit:
        if present():
            return True
        time.sleep(0.5)
    return False


def test(rate: int) -> tuple[bool, float]:
    samples = str(rate * SECONDS)
    start = time.time()
    proc = subprocess.run(
        ["rtl_sdr", "-f", FREQ, "-s", str(rate), "-n", samples, "/dev/null"],
        capture_output=True,
        text=True,
        timeout=SECONDS + 40,
    )
    lived = time.time() - start
    survived = lived >= SECONDS - 2 and "Library error" not in proc.stderr
    return survived, lived


def main() -> int:
    for rate in RATES:
        if not present():
            print(f"{rate/1e6:.3f} Мвыб/с: свистка нет, жду подключения", flush=True)
            if not wait_device():
                print("свисток так и не появился")
                return 2
            time.sleep(2)
        survived, lived = test(rate)
        verdict = "держит" if survived else "сорвался"
        print(f"{rate/1e6:.3f} Мвыб/с: {verdict}, прожил {lived:.0f} с из {SECONDS}", flush=True)
        if not survived:
            if not present():
                print("  свисток ушёл с шины, жду", flush=True)
                wait_device()
                time.sleep(2)
    return 0


if __name__ == "__main__":
    sys.exit(main())
