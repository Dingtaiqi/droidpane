#!/usr/bin/env python3
"""Test-only adb executable. No device access."""
import os
import sys
from pathlib import Path

root = Path(os.environ["MOCK_ROOT"])
args = sys.argv[1:]
if args == ["get-serialno"]:
    # The default device changes right after selection. Every other request
    # must specify TEST explicitly, including failed calls and cleanup.
    marker = root / "selected"
    print("REPLACEMENT" if marker.exists() else "TEST")
    marker.touch()
    sys.exit(0)
if args[:2] != ["-s", "TEST"]:
    raise RuntimeError("Unexpected device selector")
args = args[2:]
with (root / "commands").open("a") as log:
    print(*args, file=log)
if args == ["get-serialno"]:
    if (root / "serial_offline").exists():
        (root / "serial_offline").unlink()
        sys.exit(1)
    print("TEST")
elif args == ["get-state"]:
    if os.environ.get("MOCK_GONE"):
        sys.exit(1)
    print("device")
elif args[:2] == ["shell", "getprop"]:
    print("36")
elif args[:2] == ["shell", "wm"]:
    print("1080x2340")
elif args == ["shell", "dumpsys", "display"]:
    print(" mDisplayInfo=DisplayInfo{displayId 17}")
elif args[:3] == ["shell", "chmod", "400"]:
    assert args[-1].endswith(".jar")
elif args[:3] == ["shell", "rm", "-f"]:
    assert args[-1].startswith("/data/local/tmp/dl-")
elif args[:2] == ["forward", "tcp:0"]:
    assert args[2].startswith("localabstract:dl-")
    port=(root / "port").read_text()
    (root / "binding").write_text("TEST tcp:"+port+" "+args[2])
    print(port)
elif args == ["forward", "--list"]:
    print((root / "binding").read_text())
elif args[:2] == ["forward", "--remove"]:
    assert args[-1].startswith("tcp:")
elif args[0] == "push":
    assert Path(args[1]).read_bytes().startswith(b"PK")
elif args[:2] == ["shell", "-T"] and args[-1] == "--debug-root":
    print(os.environ.get("MOCK_REPORT", "uid=0\n[display]\nmDisplayId=0\n[input]\nDispatchEnabled=1"))
else:
    raise RuntimeError("unexpected adb invocation " + repr(args))
