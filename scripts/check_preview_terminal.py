#!/usr/bin/env python3
"""Check Ctrl-C on a direct controlling PTY with disposable preview data."""

import argparse
import os
import pty
import select
import signal
import tempfile
import time
from pathlib import Path


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", nargs="?", default="target/debug/acp-local-ide-dev")
    binary = str(Path(parser.parse_args().binary).resolve(strict=True))
    with tempfile.TemporaryDirectory(prefix="acp-preview-pty-") as directory:
        data = Path(directory) / "data"
        pid, terminal = pty.fork()
        if pid == 0:
            os.execl(
                binary,
                binary,
                "--experimental",
                "--data-dir",
                str(data),
                "--no-browser",
            )
        try:
            output = b""
            deadline = time.monotonic() + 10
            while b"Development preview is running on 127.0.0.1:" not in output:
                if time.monotonic() >= deadline:
                    raise RuntimeError("preview did not become ready")
                if select.select([terminal], [], [], 0.1)[0]:
                    output += os.read(terminal, 4096)
            if not (data / "instance.lock").exists():
                raise RuntimeError("instance lock was not acquired")
            os.write(terminal, b"\x03")
            deadline = time.monotonic() + 10
            while True:
                waited, status = os.waitpid(pid, os.WNOHANG)
                if waited:
                    break
                if time.monotonic() >= deadline:
                    raise RuntimeError("terminal Ctrl-C did not stop the preview")
                time.sleep(0.02)
            pid = None
            if not os.WIFEXITED(status) or os.WEXITSTATUS(status) != 0:
                raise RuntimeError(f"preview exited with status {status}")
            if (data / "instance.lock").exists():
                raise RuntimeError("instance lock remained after shutdown")
            print("Direct PTY Ctrl-C: normal exit and instance lock released.")
        finally:
            os.close(terminal)
            if pid is not None:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)


if __name__ == "__main__":
    main()
