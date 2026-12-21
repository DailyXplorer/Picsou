"""Runs inside the disposable browser container. Never visits a bank."""

import errno
import json
import os
import socket
import sys
import tempfile
from http.client import HTTPConnection
from pathlib import Path


def offline():
    from playwright.sync_api import sync_playwright

    # A worker cannot take over an inactive connector's port.
    with socket.socket() as sock:
        try:
            sock.bind(("0.0.0.0", 8003))
        except OSError as exc:
            assert exc.errno == errno.EADDRINUSE
        else:
            raise AssertionError("Amundi's port was free")
    other = next(p for p in Path("/tmp").iterdir() if p.stat().st_uid == 8014)
    assert not os.access(other, os.R_OK | os.X_OK)
    os.environ["HOME"] = os.environ["TMPDIR"] = tempfile.mkdtemp()
    with sync_playwright() as pw:
        browser = pw.chromium.launch()
        first = browser.new_context(offline=True)
        first.add_cookies([{"name": "member", "value": "synthetic", "url": "https://example.test"}])
        assert first.cookies()
        second = browser.new_context(offline=True)
        second.new_page().set_content("<p>offline fixture</p>")
        assert not second.cookies()
        browser.close()


def check_workers(selected):
    workers = {}
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        # A concurrent Docker health check can exit during procfs traversal.
        try:
            cmd = path.read_bytes().split(b"\0")
        except (FileNotFoundError, ProcessLookupError):
            continue
        if cmd[2:4] != [b"/app/browser.py", b"worker"]:
            continue
        status = dict(line.split(":", 1) for line in path.with_name("status").read_text().splitlines())
        assert int(status["CapEff"], 16) == int(status["CapPrm"], 16) == 0
        assert int(status["NoNewPrivs"]) == 1
        assert not status["Groups"].strip()
        uid = int(status["Uid"].split()[0])
        assert uid > 0 and uid not in workers.values()
        workers[cmd[4].decode()] = uid
    assert set(workers) == selected

    lines = Path("/app/browser.env").read_text().splitlines()
    extra = Path("/app/firefox.env")
    if extra.exists():
        lines += extra.read_text().splitlines()
    for line in lines:
        name, port = line.split("_AUTH_URL=http://browser:")
        bank = name.lower().replace("_", "-")
        if bank not in selected:
            with socket.socket() as sock:
                assert sock.connect_ex(("127.0.0.1", int(port))) == errno.ECONNREFUSED
            continue
        assert workers[bank] == (999 if bank == "revolut" else int(port))
        conn = HTTPConnection("browser", int(port), timeout=3)
        conn.request("GET", "/health")
        base = "chromium"
        if bank in ("revolut", "bricks", "premiere-brique", "bnp"):
            base = "camoufox"
        elif bank == "amex":
            base = "python"
        assert json.load(conn.getresponse())["base"] == f"sidecar-{base}"
        conn.request("GET", "/openapi.json")
        response = conn.getresponse()
        assert response.status == 401
        response.read()
        headers = {"X-Picsou-Sidecar-Key": os.environ["APP_SIDECAR_API_KEY"]}
        conn.request("GET", "/openapi.json", headers=headers)
        spec = json.load(conn.getresponse())
        route = {"amex": "/remote/start", "revolut": "/sync"}.get(bank, "/initiate")
        assert route in spec["paths"]
        if bank in ("banque-populaire", "caisse-epargne"):
            fields = spec["components"]["schemas"]["InitiateRequest"]["properties"]
            assert ("region" in fields) == (bank == "banque-populaire")
            headers["Content-Type"] = "application/json"
            conn.request("POST", "/complete", '{"processId":"synthetic"}', headers)
            assert conn.getresponse().status == 410
        conn.close()


if __name__ == "__main__":
    if sys.argv[1:] == ["offline"]:
        offline()
    else:
        check_workers(set(sys.argv[1:]))
