#!/usr/bin/env python3
"""Print one read-only SatNOGS station diagnostics snapshot."""
import argparse
import datetime as dt
import json
from pathlib import Path
import re
import socket
import subprocess
import time


def journal_evidence(unit):
    result = subprocess.run(
        ["journalctl", "-q", "-u", unit, "--since", "24 hours ago", "-n", "2000", "-o", "json"],
        capture_output=True, text=True, timeout=10, check=False,
    )
    fetches = {}
    upload = None
    for line in result.stdout.splitlines():
        try:
            entry = json.loads(line)
            message = entry.get("MESSAGE")
            if not isinstance(message, str):
                continue
            stamp = int(entry["__REALTIME_TIMESTAMP"]) / 1_000_000
            seen = dt.datetime.fromtimestamp(stamp, dt.timezone.utc).isoformat(timespec="seconds")
            match = re.search(r"\bAdding new job: (\d+)\b", message)
            if match:
                fetches[match.group(1)] = seen
            match = re.search(r"Trying to PUT observation data for id: (\d+)", message)
            if match:
                upload = (match.group(1), seen, "attempt")
            match = re.search(r"Upload of .* for observation (\d+) failed", message)
            if match:
                upload = (match.group(1), seen, "failed")
            if upload and "Upload successful." in message:
                upload = (upload[0], seen, "success")
        except (ValueError, KeyError, TypeError):
            continue
    return fetches, upload


def rotator_position(port):
    try:
        with socket.create_connection(("127.0.0.1", port), timeout=1) as remote:
            remote.sendall(b"p\n")
            with remote.makefile("r") as reply:
                azimuth = float(reply.readline(64))
                elevation = float(reply.readline(64))
        if 0.0 <= azimuth <= 720.0 and -90.0 <= elevation <= 180.0:
            return azimuth, elevation
    except (OSError, ValueError):
        pass
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--unit", default="satnogs-client.service")
    parser.add_argument("--data-path", type=Path, required=True, help="Station SATNOGS_OUTPUT_PATH")
    parser.add_argument("--rotctld-port", type=int, default=4533)
    args = parser.parse_args()
    if not 0 <= args.rotctld_port <= 65535:
        parser.error("--rotctld-port must be between 0 and 65535")
    state = subprocess.run(
        ["systemctl", "is-active", "--", args.unit],
        capture_output=True, text=True, timeout=10, check=False,
    ).stdout.strip() or "unknown"
    print(f"Client service         {state}")
    fetches, upload = journal_evidence(args.unit)
    if not fetches:
        print("Job fetch evidence     unavailable")
    for observation, seen in list(fetches.items())[-12:]:
        print(f"Fetched #{observation} {seen}")
    if upload:
        print(f"Upload {upload[2]} #{upload[0]} {upload[1]}")
    point = rotator_position(args.rotctld_port) if args.rotctld_port else None
    if point:
        print(f"Rotator measured {point[0]:.3f} {point[1]:.3f}")
    else:
        print("Rotator measurement    unavailable")
    try:
        pending = {}
        receiving = set()
        cutoff = time.time() - 90
        for path in args.data_path.iterdir():
            info = path.stat() if path.is_file() else None
            if info is None:
                continue
            match = re.match(r"receiving_(?:satnogs|waterfall|data)_(\d+)_", path.name)
            if match and info.st_mtime >= cutoff:
                receiving.add(match.group(1))
            match = re.match(r"(satnogs|waterfall|data)_(\d+)_", path.name)
            if info.st_size > 0 and match:
                key = (match.group(2), match.group(1))
                pending[key] = pending.get(key, 0) + 1
        print(f"Receiving observation  {', '.join(sorted(receiving)) or 'none detected'}")
        print(f"Pending upload files   {sum(pending.values())}")
        for (observation, kind), count in sorted(pending.items())[-12:]:
            print(f"Upload pending #{observation} {kind} ×{count}")
    except OSError:
        print("Receiving / uploads    unknown (data path unreadable)")


if __name__ == "__main__":
    main()
