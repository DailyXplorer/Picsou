"""One supervisor for selected adapters, with a private identity per bank."""

import os
import signal
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
from http.client import HTTPConnection
from pathlib import Path
from threading import Event, Thread


ROOT = Path(__file__).parent


@dataclass(frozen=True)
class Adapter:
    bank: str
    port: int
    base: str

    @property
    def python(self) -> str:
        if self.base == "camoufox":
            return "/opt/fox/bin/python"
        if self.base == "chromium" and Path("/opt/chrome/bin/python").exists():
            return "/opt/chrome/bin/python"
        return sys.executable

    @property
    def uid(self) -> int:
        # Keep the same owner contract as the dedicated Revolut image.
        return 999 if self.bank == "revolut" else self.port


def routes() -> dict[str, Adapter]:
    # The checkout configures the Rust app. Compare it with the immutable
    # copy in this image before assigning any directory, UID or socket.
    bundled = {}
    adapters = {}
    for file in ("browser.env", "firefox.env"):
        if file == "firefox.env" and not (ROOT / file).exists():
            continue
        for line in (ROOT / file).read_text().splitlines():
            key, url = line.split("=", 1)
            bank = key.removesuffix("_AUTH_URL").lower().replace("_", "-")
            base = "chromium" if file == "browser.env" else "camoufox"
            if bank == "amex":
                base = "python"  # Firefox with a private VNC socket, no driver.
            bundled[key] = url
            adapters[bank] = Adapter(bank, int(url.removeprefix("http://browser:")), base)
    if {k: v for k, v in os.environ.items() if k.endswith("_AUTH_URL")} != bundled:
        raise SystemExit("Browser route mismatch. Use the image matching this checkout.")
    return adapters


@contextmanager
def display(adapter: Adapter):
    # AMEX allocates displays 20..199 per attempt. Other Firefox workers
    # own a separate X server for their entire lifetime.
    number = 200 + adapter.port - 8000
    os.environ.update(DISPLAY=f":{number}", XDG_CACHE_HOME="/opt/camoufox-cache")
    geometry = "1280x1024x24" if adapter.bank == "revolut" else "1366x768x24"
    env = {k: os.environ[k] for k in ("PATH", "HOME", "DISPLAY", "TMPDIR")}
    server = subprocess.Popen(
        ["Xvfb", env["DISPLAY"], "-screen", "0", geometry, "-nolisten", "tcp"], env=env,
    )
    try:
        for _ in range(50):
            if server.poll() is not None:
                raise SystemExit("Display stopped before startup")
            if subprocess.run(["xdpyinfo"], env=env, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL, timeout=2).returncode == 0:
                break
            time.sleep(0.1)
        else:
            raise SystemExit("Display failed its readiness check")
        # A dead display would leave /health green but prevent any login.
        stopping = Event()

        def watch():
            server.wait()
            if not stopping.is_set():
                os.kill(os.getpid(), signal.SIGTERM)

        Thread(target=watch, daemon=True).start()
        try:
            yield
        finally:
            stopping.set()
    finally:
        server.terminate()


def worker(bank: str, fd: int) -> None:
    # The supervisor drops groups and changes UID before this interpreter
    # starts. Temporary profiles and any debug files belong to that UID.
    adapter = routes()[bank]
    if os.getuid() != adapter.uid or os.getuid() == 0:
        raise SystemExit("Incorrect worker identity")
    home = tempfile.mkdtemp(dir="/tmp")
    os.environ.update(HOME=home, TMPDIR=home, PICSOU_SIDECAR_BASE=f"sidecar-{adapter.base}")
    import uvicorn

    with ExitStack() as stack:
        if adapter.base == "camoufox":
            stack.enter_context(display(adapter))
        keepalive = 65 if bank == "tr" or adapter.base == "camoufox" else 5
        uvicorn.run("main:app", app_dir=str(ROOT / bank), fd=fd, access_log=False,
                    timeout_keep_alive=keepalive)


def supervise(adapters: dict[str, Adapter], selected: set[str]) -> None:
    stop = Event()
    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, lambda *_: stop.set())
    if (ROOT / "firefox.env").exists():
        # Create this sticky directory as root before any untrusted worker.
        Path("/tmp/.X11-unix").mkdir(exist_ok=True)
        os.chmod("/tmp/.X11-unix", 0o1777)
    with ExitStack() as stack:
        sockets = {}
        # Reserve even disabled ports before launching any connector. A
        # worker must never be able to impersonate a neighbour on its URL.
        for bank, adapter in adapters.items():
            sock = stack.enter_context(socket.socket())
            sock.bind(("0.0.0.0", adapter.port))
            sockets[bank] = sock

        children = {}
        try:
            for bank in sorted(selected):
                fd = sockets[bank].fileno()
                adapter = adapters[bank]
                children[bank] = subprocess.Popen(
                    [adapter.python, "-I", __file__, "worker", bank, str(fd)],
                    pass_fds=(fd,), user=adapter.uid, group=adapter.port, extra_groups=[], umask=0o077,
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
    adapters = routes()
    selected = set(os.environ.get("PICSOU_BROWSER_BANKS", "").split(","))
    if not selected <= adapters.keys() or not os.environ.get("APP_SIDECAR_API_KEY", "").strip():
        raise SystemExit("Missing key or invalid browser selection")
    if sys.argv[1:] == ["health"]:
        for bank in selected:
            conn = HTTPConnection("127.0.0.1", adapters[bank].port, timeout=2)
            try:
                conn.request("GET", "/health")
                if conn.getresponse().status != 200:
                    raise SystemExit(f"{bank} is unavailable")
            finally:
                conn.close()
    elif len(sys.argv) == 4 and sys.argv[1] == "worker":
        worker(sys.argv[2], int(sys.argv[3]))
    else:
        supervise(adapters, selected)


if __name__ == "__main__":
    main()
