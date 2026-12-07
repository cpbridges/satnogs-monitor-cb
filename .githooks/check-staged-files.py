#!/usr/bin/env python3
"""Check staged additions and edits using only paths and index contents."""

import os
import re
import subprocess
import sys
from pathlib import PurePosixPath

MAX_BYTES = 5 * 1024 * 1024
LOCAL_DIRS = {".ssh", ".aws", "live", "diagnostics", "recordings", "station-config"}
LOCAL_NAMES = {"start-station-2433.sh", "id_rsa", "id_ecdsa", "id_ed25519"}
LOCAL_SUFFIXES = (".local.toml", ".local.env", ".key", ".p12", ".pfx", ".cast", ".dat", ".log")
PRIVATE_KEY = re.compile(rb"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----")


def git(*args):
    return subprocess.check_output(("git", *args))


def protected_path(path):
    parts = PurePosixPath(path.lower()).parts
    basename = parts[-1]
    return (
        any(part in LOCAL_DIRS for part in parts[:-1])
        or basename in LOCAL_NAMES
        or (basename.startswith(".env.") and basename != ".env.example")
        or basename == ".env"
        or basename.endswith(LOCAL_SUFFIXES)
    )


def main():
    staged = git("diff", "--cached", "--name-only", "--no-renames", "--diff-filter=ACMRT", "-z")
    failed = False
    for raw in filter(None, staged.split(b"\0")):
        path = os.fsdecode(raw)
        if protected_path(path):
            reason = "local configuration, credentials, or runtime artifact"
        else:
            entry = git("ls-files", "--stage", "-z", "--", ":(literal)" + path)
            if entry.startswith(b"160000 "):
                continue
            blob = ":" + path
            if int(git("cat-file", "-s", blob)) > MAX_BYTES:
                reason = "staged file exceeds 5 MiB"
            elif PRIVATE_KEY.search(git("cat-file", "blob", blob)):
                reason = "private key marker in staged content"
            else:
                continue
        print(f"Commit blocked: {path!r}: {reason}", file=sys.stderr)
        failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
