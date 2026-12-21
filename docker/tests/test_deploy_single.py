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


@pytest.fixture
def stack(tmp_path):
    project = "picsou-test-" + uuid.uuid4().hex[:12]
    env = {**os.environ, "PICSOU_SINGLE_PROJECT": project,
           "COMPOSE_PROFILES": "all-connectors", "APP_SIDECAR_API_KEY": "unrelated"}
    shutil.copy(DOCKER / "picsou", tmp_path)
    compose = (DOCKER / "compose.sqlite.yml").read_text()
    # CI only builds the main image. Run inert services there. Local connector
    # images can exercise both real health checks on an empty profile as well.
    if IMAGE:
        env["PICSOU_SINGLE_IMAGE"] = IMAGE
        compose = compose.replace('"${PICSOU_HTTP_BIND:-8080}:8080"', '"127.0.0.1::8080"')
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
        if IMAGE:
            command("docker", "compose", "-p", project, "-f", "compose.sqlite.yml",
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
    for invalid in ("bnpp", "bnp,revolut", "--help", "*", "app", "credit-agricole"):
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
