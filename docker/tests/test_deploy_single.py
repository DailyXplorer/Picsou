"""Use the packaged app with disposable Compose projects and synthetic data."""
import json
import os
import shutil
import subprocess
import urllib.request
import uuid
from http.cookiejar import CookieJar
from pathlib import Path

import pytest


DOCKER = Path(__file__).resolve().parents[1]
IMAGE = os.environ.get("PICSOU_RELEASE_TEST_IMAGE")
BROWSER = os.environ.get("PICSOU_BROWSER_TEST_IMAGE")


@pytest.fixture
def stack(tmp_path):
    project = "picsou-test-" + uuid.uuid4().hex[:12]
    env = {**os.environ, "PICSOU_SINGLE_PROJECT": project,
           "COMPOSE_PROFILES": "all-connectors", "APP_SIDECAR_API_KEY": "unrelated"}
    env.pop("PICSOU_BROWSER_MODE", None)
    shutil.copy(DOCKER / "picsou", tmp_path)
    for file in ("browser.env", "compose.browser.yml"):
        shutil.copy(DOCKER / file, tmp_path)
    if BROWSER:
        env["PICSOU_BROWSER_IMAGE"] = BROWSER
    compose = (DOCKER / "compose.sqlite.yml").read_text()
    compose = compose.replace('"${PICSOU_HTTP_BIND:-8080}:8080"', '"127.0.0.1::8080"')
    if BROWSER and not IMAGE:
        # The connector build has the real browser image and no Rust binary.
        # Keep a process on the app network to exercise its route configuration.
        env["PICSOU_SINGLE_IMAGE"] = BROWSER
        compose = compose.replace("    build:", '    entrypoint: ["sleep", "infinity"]\n    build:', 1)
        compose = compose.replace('["CMD", "/usr/local/bin/picsou", "healthcheck"]', '["CMD", "true"]')
    # CI only builds the main image. Run inert services there. Local connector
    # images can exercise both real health checks on an empty profile as well.
    if IMAGE:
        env["PICSOU_SINGLE_IMAGE"] = IMAGE
        compose = compose.replace("ghcr.io/cloeille/picsou-finance/sidecar-camoufox:latest", IMAGE)
        for bank in ("bnp", "revolut"):
            image = os.environ.get(f"PICSOU_TEST_{bank.upper()}_IMAGE")
            fixture = image or (
                f'{IMAGE}\n    entrypoint: ["sleep", "infinity"]\n'
                '    healthcheck:\n'
                '      test: ["CMD-SHELL", "test -n \\"$$APP_SIDECAR_API_KEY\\""]\n'
                '      interval: 1s'
            )
            original = f"image: ghcr.io/cloeille/picsou-finance/{bank}-auth:latest"
            assert original in compose
            compose = compose.replace(original, f"image: {fixture}")
    (tmp_path / "compose.sqlite.yml").write_text(compose)
    (tmp_path / ".env").write_text("COMPOSE_PROFILES=all-connectors\nAPP_FAKE_LEGACY=1\n")

    def command(*args, check=True):
        result = subprocess.run(args, cwd=tmp_path, env=env, text=True, capture_output=True, timeout=120)
        if check:
            assert result.returncode == 0, (args, result.stderr)
        return result

    try:
        yield command, project
    finally:
        if IMAGE or BROWSER:
            command("docker", "compose", "-p", project, "-f", "compose.sqlite.yml", "-f", "compose.browser.yml",
                    "--profile", "*", "down", "-v", "--remove-orphans")


def test_launcher_lists_only_available_connectors_and_refuses_typos(stack, tmp_path):
    run, _ = stack
    names = run("./picsou", "list").stdout
    # New connectors must appear in exactly one group. Crédit Agricole has
    # a service but no corresponding connection in the app yet.
    built_in, _, _, *optional = names.splitlines()
    native = set(built_in.removeprefix("Built in  ").split())
    services = (DOCKER.parent / "backend-rs/src/sidecars.tsv").read_text().splitlines()
    catalog = {row.split("\t", 1)[0].removesuffix("-auth") for row in services if row and not row.startswith("#")}
    assert {"bnp", "revolut"} <= set(optional)
    assert native.isdisjoint(optional)
    assert native | set(optional) == catalog - {"credit-agricole"}
    for invalid in ("bnpp", "bnp,revolut", "--help", "*", "app", "browser", "credit-agricole"):
        assert run("./picsou", "add", "bnp", invalid, check=False).returncode != 0
    assert not (tmp_path / "secrets/single.env").exists()


@pytest.mark.skipif(not IMAGE, reason="Set PICSOU_RELEASE_TEST_IMAGE to a built release image")
def test_single_container_keeps_data_and_only_runs_selected_banks(stack, tmp_path):
    def containers():
        ids = run("docker", "ps", "-q", "--filter",
                  f"label=com.docker.compose.project={project}").stdout.split()
        if not ids:
            return {}
        services = {}
        for record in json.loads(run("docker", "inspect", *ids).stdout):
            config = record["Config"]
            services[config["Labels"]["com.docker.compose.service"]] = config
        return services

    run, project = stack
    run("./picsou", "up")
    running = containers()
    assert set(running) == {"app"}
    app = running["app"]
    assert app["User"] == "1000:1000"
    assert "APP_NATIVE_SIDECARS=true" in app["Env"]
    assert "DATABASE_URL=sqlite:///data/picsou.db" in app["Env"]
    assert "APP_FAKE_LEGACY=1" not in app["Env"]
    state = tmp_path / "secrets/single.env"
    assert state.stat().st_mode & 0o077 == 0
    secret = next(item for item in app["Env"] if item.startswith("APP_SIDECAR_API_KEY="))
    assert len(secret.split("=", 1)[1]) == 64
    assert secret not in run("./picsou", "list").stdout

    def request(path, data=None):
        host = run("docker", "compose", "-p", project, "-f", "compose.sqlite.yml",
                   "port", "app", "8080").stdout.strip()
        origin = "http://" + host
        req = urllib.request.Request(origin + path, data=data,
                                     headers={"Origin": origin, "Content-Type": "application/json"})
        with client.open(req, timeout=10) as response:
            return response.read()

    client = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(CookieJar()))
    assert json.loads(request("/actuator/health"))["status"] == "UP"
    assert b"<html" in request("/")
    assert json.loads(request("/api/setup/status"))["needsSetup"]
    credentials = json.dumps({"username": "demo-admin", "password": uuid.uuid4().hex}).encode()
    request("/api/setup/admin", credentials)
    request("/api/setup/complete", b"")
    assert not json.loads(request("/api/setup/status"))["needsSetup"]

    run("./picsou", "add", "bnp", "bourso", "revolut", "bnp")
    assert "bnp,revolut" in run("./picsou", "list").stdout
    running = containers()
    assert set(running) == {"app", "bnp-auth", "revolut-auth"}
    assert all(secret in c["Env"] for c in running.values())
    run("./picsou", "remove", "bnp")
    assert set(containers()) == {"app", "revolut-auth"}
    saved = state.read_bytes()
    assert run("./picsou", "remove", "revolut", "--help", check=False).returncode != 0
    assert state.read_bytes() == saved
    run("./picsou", "stop")
    assert not containers()
    run("./picsou", "up")
    assert set(containers()) == {"app", "revolut-auth"}
    assert not json.loads(request("/api/setup/status"))["needsSetup"]
    request("/api/auth/login", credentials)
    run("./picsou", "remove", "revolut")
    assert set(containers()) == {"app"}

    # An existing project with no mode retains the original per-bank URLs.
    run("./picsou", "stop")
    state.write_text(secret + "\nCOMPOSE_PROFILES=\n")
    run("./picsou", "up")
    assert not any("http://browser:" in v for v in containers()["app"]["Env"])
    assert "PICSOU_BROWSER_MODE=dedicated" in state.read_text().splitlines()[2:]
    switch = ("env", "PICSOU_BROWSER_MODE=shared", "./picsou", "up")
    assert run(*switch, check=False).returncode != 0
    run("./picsou", "stop")
    run(*switch)
    assert "PICSOU_BROWSER_MODE=shared" in state.read_text().splitlines()[2:]
    assert not json.loads(request("/api/setup/status"))["needsSetup"]


@pytest.mark.skipif(not BROWSER, reason="Set PICSOU_BROWSER_TEST_IMAGE to a built browser image")
def test_shared_browser_only_serves_the_selected_connectors(stack):
    run, project = stack

    def services():
        rows = run("docker", "ps", "--filter", f"label=com.docker.compose.project={project}",
                   "--format", '{{.Label "com.docker.compose.service"}} {{.ID}}').stdout
        return dict(line.split() for line in rows.splitlines())

    def probe(*banks):
        browser = services()["browser"]
        assert not run("docker", "port", browser).stdout.strip()
        networks = json.loads(run("docker", "inspect", browser).stdout)[0]["NetworkSettings"]["Networks"]
        assert set(networks) == {project + "_browser-api", project + "_browser-egress"}
        script = (DOCKER / "tests/browser_probe.py").read_text()
        run("docker", "exec", browser, "python", "-I", "-c", script, *banks)

    # The checkout and the image may come from different releases. A port
    # mismatch must never send a member's sign-in to the wrong worker.
    mismatch = run("docker", "run", "--rm", "--network", "none", "--env-file", "browser.env",
                   "-e", "APP_SIDECAR_API_KEY=synthetic", "-e", "PICSOU_BROWSER_BANKS=tr",
                   "-e", "TR_AUTH_URL=http://browser:8002", BROWSER, "python", "-I",
                   "/app/browser.py", "health", check=False)
    assert mismatch.returncode != 0 and "route mismatch" in mismatch.stderr
    run("./picsou", "up")
    app = services()["app"]
    assert services() == {"app": app}
    routes = (DOCKER / "browser.env").read_text().splitlines()
    config = json.loads(run("docker", "inspect", app).stdout)[0]["Config"]
    assert sorted(v for v in config["Env"] if "=http://browser:" in v) == sorted(routes)
    assert "APP_FAKE_LEGACY=1" not in config["Env"]
    run("./picsou", "add", "banque-populaire", "caisse-epargne", "banque-populaire")
    assert set(services()) == {"app", "browser"}
    assert services()["app"] == app
    if not IMAGE:
        run("docker", "exec", app, "python", "-I", "-c",
            "import os, urllib.request as r; "
            "assert r.urlopen(os.environ['BANQUE_POPULAIRE_AUTH_URL'] + '/health', timeout=3).status == 200")
    assert "banque-populaire,caisse-epargne" in run("./picsou", "list").stdout
    probe("banque-populaire", "caisse-epargne")
    run("docker", "exec", "--user", "8008:8008", services()["browser"], "python", "-I", "-c",
        (DOCKER / "tests/browser_probe.py").read_text(), "offline")
    run("./picsou", "remove", "banque-populaire")
    probe("caisse-epargne")
    if IMAGE:
        before = services()["browser"]
        run("./picsou", "add", "bnp")
        assert set(services()) == {"app", "browser", "bnp-auth"}
        run("./picsou", "remove", "bnp")
        assert services() == {"app": app, "browser": before}

    # Cover every Chromium service, including newly added ones.
    inventory = json.loads(run("python3", str(DOCKER.parent / ".github/scripts/sidecars.py")).stdout)
    banks = [s["service"].removesuffix("-auth") for s in inventory if s["base"] == "chromium"]
    run("./picsou", "add", *banks)
    assert set(services()) == {"app", "browser"}
    assert services()["app"] == app
    probe(*banks)
    run("./picsou", "stop")
    assert not services()
    run("./picsou", "remove", *(bank for bank in banks if bank != "caisse-epargne"))
    assert not services()
    run("./picsou", "up")
    probe("caisse-epargne")
    run("./picsou", "remove", "caisse-epargne")
    assert set(services()) == {"app"}
