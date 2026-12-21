"""Supervise one isolated Uvicorn process per selected Chromium bank."""

import os
import signal
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack
from http.client import HTTPConnection
from pathlib import Path
from threading import Event


ROOT = Path(__file__).parent


def routes() -> dict[str, int]:
    # The checkout configures the Rust app. Compare it with the immutable
    # copy in this image before assigning any directory, UID or socket.
    bundled = dict(line.split("=", 1) for line in (ROOT / "browser.env").read_text().splitlines())
    configured = {key: value for key, value in os.environ.items() if key.endswith("_AUTH_URL")}
    if configured != bundled:
        raise SystemExit("Browser route mismatch. Use the image matching this checkout.")
    ports = {}
    for key, url in bundled.items():
        bank = key.removesuffix("_AUTH_URL").lower().replace("_", "-")
        ports[bank] = int(url.removeprefix("http://browser:"))
    return ports


def worker(bank: str, fd: int) -> None:
    # The supervisor drops groups and changes UID before this interpreter
    # starts. Temporary profiles and any debug files belong to that UID.
    if os.getuid() != routes()[bank] or os.getuid() == 0:
        raise SystemExit("Incorrect worker identity")
    home = tempfile.mkdtemp(dir="/tmp")
    os.environ.update(HOME=home, TMPDIR=home)
    import uvicorn

    uvicorn.run("main:app", app_dir=str(ROOT / bank), fd=fd, access_log=False,
                timeout_keep_alive=65 if bank == "tr" else 5)


def supervise(ports: dict[str, int], selected: set[str]) -> None:
    stop = Event()
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, lambda *_: stop.set())
    with ExitStack() as stack:
        sockets = {}
        # Reserve even disabled ports before launching any connector. A
        # worker must never be able to impersonate a neighbour on its URL.
        for bank, port in ports.items():
            sock = stack.enter_context(socket.socket())
            sock.bind(("0.0.0.0", port))
            sockets[bank] = sock

        children = {}
        try:
            for bank in sorted(selected):
                fd = sockets[bank].fileno()
                uid = ports[bank]
                children[bank] = subprocess.Popen(
                    [sys.executable, "-I", __file__, "worker", bank, str(fd)],
                    pass_fds=(fd,), user=uid, group=uid, extra_groups=[], umask=0o077,
                )
            while not stop.wait(0.5):
                for bank, child in children.items():
                    if child.poll() is not None:
                        # Let Docker restart the group rather than silently
                        # leaving a selected bank without a worker.
                        raise SystemExit(f"{bank} worker exited")
        finally:
            for child in children.values():
                child.terminate()
            deadline = time.monotonic() + 7
            for child in children.values():
                try:
                    child.wait(timeout=max(0, deadline - time.monotonic()))
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()


def main() -> None:
    ports = routes()
    selected = set(os.environ.get("PICSOU_BROWSER_BANKS", "").split(","))
    if not selected <= ports.keys() or not os.environ.get("APP_SIDECAR_API_KEY", "").strip():
        raise SystemExit("Missing key or invalid browser selection")
    if sys.argv[1:] == ["health"]:
        for bank in selected:
            conn = HTTPConnection("127.0.0.1", ports[bank], timeout=2)
            try:
                conn.request("GET", "/health")
                if conn.getresponse().status != 200:
                    raise SystemExit(f"{bank} is unavailable")
            finally:
                conn.close()
    elif len(sys.argv) == 4 and sys.argv[1] == "worker":
        worker(sys.argv[2], int(sys.argv[3]))
    else:
        supervise(ports, selected)


if __name__ == "__main__":
    main()
