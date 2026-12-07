#!/usr/bin/env python3
"""Relay SatNOGS diagnostics and waterfall files over read-only SSH."""
import argparse
import fcntl
import json
from datetime import datetime, timezone
import os
from pathlib import Path
import shlex
import subprocess
import threading
import time
from urllib.request import urlopen


REMOTE_WATERFALL = r"""
import os
from pathlib import Path
import re
import stat
import sys
import time

root, observation, deadline = sys.argv[1:]
deadline = float(deadline)
pattern = re.compile(r"receiving_waterfall_" + re.escape(observation) + r"_.*\.dat$")
while time.time() < deadline:
    matches = []
    for path in Path(root).iterdir():
        if not pattern.fullmatch(path.name):
            continue
        try:
            info = path.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISREG(info.st_mode) and info.st_size >= 52:
            matches.append((info.st_mtime, path))
    if matches:
        path = max(matches)[1]
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        except OSError:
            continue
        source = os.fdopen(fd, "rb")
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            source.close()
            continue
        break
    time.sleep(1)
else:
    sys.exit("No in-progress waterfall found before the deadline")

with source:
    while time.time() < deadline:
        data = source.read(65536)
        if data:
            sys.stdout.buffer.write(data)
            sys.stdout.buffer.flush()
        elif not path.exists():
            break
        else:
            time.sleep(.25)
"""


def remote(ssh, *arguments, **options):
    command = shlex.join(["python3", "-B", "-", *arguments])
    return subprocess.Popen([*ssh, command], stdin=subprocess.PIPE, **options)


def diagnostics_loop(ssh, unit, data_path, rotctld_port, target, stopped):
    collector = Path(__file__).with_name("station-diagnostics.py").read_bytes()
    while not stopped.is_set():
        try:
            with remote(ssh, "--unit", unit, "--data-path", data_path,
                        f"--rotctld-port={rotctld_port}",
                        stdout=subprocess.PIPE) as process:
                try:
                    result, _ = process.communicate(collector, timeout=25)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.communicate()
                    raise
            if process.returncode or not result:
                raise RuntimeError(f"collector exited {process.returncode}")
            temporary = target.with_name(target.name + ".tmp")
            temporary.write_bytes(result)
            os.replace(temporary, target)
        except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
            print(f"Diagnostics refresh failed: {error}", flush=True)
        stopped.wait(20)


def waterfall(ssh, data_path, observation, deadline, container, archive_dir=None):
    name = f"/station-stream/receiving_waterfall_{observation}_ssh.dat"
    total = 0
    with remote(ssh, data_path, str(observation), str(deadline),
                stdout=subprocess.PIPE) as source:
        source.stdin.write(REMOTE_WATERFALL.encode())
        source.stdin.close()
        try:
            # Read a complete header before creating the file watched by the monitor.
            header = source.stdout.read(52)
            if len(header) != 52:
                raise RuntimeError(f"expected a waterfall header, received {len(header)} bytes")
            command = f"umask 077; cat > {shlex.quote(name)}"
            with subprocess.Popen(["docker", "exec", "-i", "--", container, "sh", "-c", command],
                                  stdin=subprocess.PIPE) as writer:
                with writer.stdin:
                    writer.stdin.write(header)
                    writer.stdin.flush()
                    total = len(header)
                    print(f"Relaying waterfall for observation {observation}", flush=True)
                    for data in iter(lambda: source.stdout.read1(65536), b""):
                        writer.stdin.write(data)
                        writer.stdin.flush()
                        total += len(data)
                if writer.wait() or source.wait():
                    raise RuntimeError("waterfall relay stopped with an error")
        finally:
            if source.poll() is None:
                source.terminate()
    if archive_dir is not None and total > 52:
        archive_dir.mkdir(parents=True, exist_ok=True)
        subprocess.run(["docker", "cp", f"{container}:{name}",
                        str(archive_dir / f"waterfall-{observation}.dat")], check=True)
    print(f"Relayed {total} bytes for observation {observation}", flush=True)



def active_observations(path):
    try:
        text = path.read_text()
        if time.time() - path.stat().st_mtime > 45:
            return []
    except OSError:
        return []
    for line in text.splitlines():
        if line.startswith("Receiving observation"):
            return [int(value) for value in line.split() if value.isdecimal()]
    return []


def follow_passes(ssh, data_path, container, snapshot, station, archive_dir):
    last = None
    while True:
        try:
            with urlopen(f"https://network.satnogs.org/api/jobs/?ground_station={station}", timeout=10) as response:
                jobs = json.load(response)
            known = {job["id"] for job in jobs}
            for active in active_observations(snapshot):
                if active == last or active in known:
                    continue
                with urlopen(f"https://network.satnogs.org/api/observations/{active}/", timeout=10) as response:
                    observation = json.load(response)
                if observation["ground_station"] == station:
                    jobs.append(observation)
            now = datetime.now(timezone.utc)
            upcoming = [
                (datetime.fromisoformat(job["start"].replace("Z", "+00:00")),
                 datetime.fromisoformat(job["end"].replace("Z", "+00:00")), job["id"])
                for job in jobs
                if job["id"] != last
            ]
            upcoming = [job for job in upcoming if job[1] > now]
            if upcoming:
                start, end, observation = min(upcoming)
                delay = (start - now).total_seconds()
                if delay <= 30:
                    print(f"Waiting for waterfall for observation {observation}", flush=True)
                    waterfall(ssh, data_path, observation, end.timestamp() + 120, container, archive_dir)
                    last = observation
                else:
                    time.sleep(min(delay - 30, 30))
            else:
                time.sleep(30)
        except (OSError, RuntimeError, ValueError, KeyError, subprocess.CalledProcessError) as error:
            print(f"Waterfall follow retry: {error}", flush=True)
            time.sleep(15)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host")
    parser.add_argument("--socket", type=Path, required=True)
    parser.add_argument("--station", type=int, required=True, help="SatNOGS Network station ID")
    parser.add_argument("--state-dir", type=Path, default=Path("live"))
    parser.add_argument("--rotctld-port", type=int, default=4533, help="Station localhost port, or 0 to disable")
    parser.add_argument("--unit", required=True)
    parser.add_argument("--data-path", required=True)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--observation", type=int)
    mode.add_argument("--follow", action="store_true")
    parser.add_argument("--until", type=datetime.fromisoformat)
    parser.add_argument("--container", required=True)
    args = parser.parse_args()
    if args.station <= 0 or (args.observation is not None and args.observation <= 0):
        parser.error("station and observation IDs must be positive")
    if not 0 <= args.rotctld_port <= 65535:
        parser.error("--rotctld-port must be between 0 and 65535")
    if args.host.startswith("-") or args.container.startswith("-"):
        parser.error("host and container must not start with a hyphen")
    if not args.follow and (args.until is None or args.until.tzinfo is None
                            or args.until <= datetime.now(timezone.utc)):
        parser.error("--until must be a future timezone-aware time")

    control = ["ssh", "-S", str(args.socket)]
    subprocess.run([*control, "-O", "check", args.host], check=True)
    ssh = [*control, "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8",
           "-o", "StrictHostKeyChecking=yes", "-o", "ProxyCommand=false", args.host]
    target = args.state_dir / "diagnostics" / f"{args.station}.txt"
    target.parent.mkdir(parents=True, exist_ok=True)
    archive_dir = args.state_dir / "recordings"
    with target.with_suffix(".lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            parser.error("a relay already holds the station lock in this state directory")
        stopped = threading.Event()
        diagnostics = threading.Thread(
            target=diagnostics_loop,
            args=(ssh, args.unit, args.data_path, args.rotctld_port, target, stopped),
            daemon=True,
        )
        diagnostics.start()
        try:
            if args.follow:
                follow_passes(ssh, args.data_path, args.container, target, args.station, archive_dir)
            else:
                waterfall(ssh, args.data_path, args.observation, args.until.timestamp(), args.container, archive_dir)
        finally:
            stopped.set()
            diagnostics.join()


if __name__ == "__main__":
    main()
