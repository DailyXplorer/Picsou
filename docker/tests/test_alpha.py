"""The experimental launcher must never start a third service."""
import json
import os
import shutil
import subprocess
import uuid
import urllib.request
from http.cookiejar import CookieJar
from pathlib import Path

import pytest


ROOT = Path(__file__).resolve().parents[2]
IMAGE = os.environ.get("PICSOU_ALPHA_TEST_IMAGE")


@pytest.fixture
def alpha(tmp_path):
    project = "picsou-alpha-" + uuid.uuid4().hex[:12]
    env = {**os.environ, "PICSOU_SINGLE_PROJECT": project,
           "PICSOU_BROWSER_MODE": "alpha", "PICSOU_HTTP_BIND": "127.0.0.1:0"}
    for path in (ROOT / "docker").iterdir():
        if path.name in ("picsou", "browser.env", "firefox.env") or path.name.startswith("compose."):
            shutil.copy(path, tmp_path)
    if IMAGE:
        env["PICSOU_ALPHA_PROJECT"] = project
        env["PICSOU_ALPHA_BIND"] = "127.0.0.1:0"
        env["PICSOU_ALPHA_IMAGE"] = IMAGE
        env["PICSOU_SINGLE_IMAGE"] = env.get("PICSOU_RELEASE_TEST_IMAGE", IMAGE)
        if not env.get("PICSOU_RELEASE_TEST_IMAGE"):
            # The Compose CI job only has browser images. Check the app's
            # routes and lifecycle there, then use Rust in the full test.
            file = tmp_path / "compose.sqlite.yml"
            compose = file.read_text().replace("    build:", '    entrypoint: ["sleep", "infinity"]\n    build:', 1)
            file.write_text(compose.replace('["CMD", "/usr/local/bin/picsou", "healthcheck"]', '["CMD", "true"]'))

    def run(*cmd):
        return subprocess.run(cmd, check=True, capture_output=True, text=True, timeout=160,
                              env=env, cwd=tmp_path).stdout.strip()

    try:
        yield run, project
    finally:
        if IMAGE:
            run("docker", "compose", "-p", project, "-f", "compose.sqlite.yml",
                "-f", "compose.browser.yml", "-f", "compose.alpha.yml",
                "--profile", "*", "down", "-v", "--remove-orphans")


def test_alpha_accepts_a_saved_selection_without_starting_docker(alpha, tmp_path):
    run, _ = alpha
    state = tmp_path / "secrets/single.env"
    state.parent.mkdir()
    state.write_text("APP_SIDECAR_API_KEY=" + "a" * 64 +
                     "\nPICSOU_BROWSER_MODE=alpha\nCOMPOSE_PROFILES=bnp,amex\n")
    run("./picsou", "remove", "tr")
    assert "bnp,amex" in run("./picsou", "list")
    assert "PICSOU_BROWSER_MODE=alpha" in state.read_text().splitlines()[2:]


def test_alpha_command_isolates_the_saved_selection(alpha, tmp_path):
    run, _ = alpha
    (tmp_path / "alpha-version").write_text("a" * 12)
    secrets = tmp_path / "secrets"
    secrets.mkdir()
    single = secrets / "single.env"
    single.write_text("COMPOSE_PROFILES=bricks\n")
    (secrets / "alpha.env").write_text(
        "APP_SIDECAR_API_KEY=" + "a" * 64 + "\nPICSOU_BROWSER_MODE=alpha\nCOMPOSE_PROFILES=bnp\n")
    assert "Enabled  bnp" in run("./picsou", "alpha", "list")
    run("./picsou", "alpha", "remove", "tr")
    assert single.read_text() == "COMPOSE_PROFILES=bricks\n"
    assert "Enabled  bricks" in run("./picsou", "list")


def test_alpha_bundle_loads_only_selected_images_and_never_pulls(alpha, tmp_path):
    run, _ = alpha
    revision = "a" * 12
    (tmp_path / "alpha-version").write_text(revision)
    (tmp_path / "app.tar.gz").touch()
    (tmp_path / "banks.tar.gz").touch()
    # Keep real Compose validation. Replace only operations on the daemon
    # so the offline path also runs in CI without a Rust release image.
    stub = tmp_path / "docker"
    stub.write_text("""#!/bin/sh
set -eu
case "$*" in
    *"config --services") exec "$REAL_DOCKER" "$@" ;;
    "image inspect picsou-local:"*) test -e "${3#*:}" ;;
    "image load --input "*) touch "${4%.tar.gz}-$REVISION" ;;
    *"up -d --no-build --wait --pull never") echo "$PICSOU_SINGLE_IMAGE $PICSOU_ALPHA_IMAGE" ;;
    *) exit 2 ;;
esac
""")
    stub.chmod(0o700)

    def launch(*args):
        return run("env", f"PATH={tmp_path}:{os.environ['PATH']}", f"REAL_DOCKER={shutil.which('docker')}",
                   f"REVISION={revision}", "./picsou", "alpha", *args)

    assert f"picsou-local:app-{revision}" in launch("up")
    assert (tmp_path / f"app-{revision}").exists()
    assert not (tmp_path / f"banks-{revision}").exists()
    assert f"picsou-local:banks-{revision}" in launch("add", "bnp")
    assert (tmp_path / f"banks-{revision}").exists()


@pytest.mark.skipif(not os.getenv("PICSOU_ALPHA_TEST_REVISION"), reason="Needs a packaged pair of images")
def test_packaged_alpha_uses_matching_images_and_persists_setup(alpha, tmp_path):
    run, project = alpha
    revision = os.environ["PICSOU_ALPHA_TEST_REVISION"]
    (tmp_path / "alpha-version").write_text(revision + "\n")
    (tmp_path / "banks.tar.gz").touch()
    (tmp_path / ".env.single.local").write_text("APP_UNRELATED=1\n")

    def launch(*args):
        return run("env", f"PICSOU_ALPHA_PROJECT={project}", "PICSOU_ALPHA_BIND=127.0.0.1:0",
                   "./picsou", "alpha", *args)

    def setup(first):
        app = run("docker", "compose", "-p", project, "-f", "compose.sqlite.yml", "ps", "-q", "app")
        host = run("docker", "port", app, "8080/tcp")
        assert host.startswith("127.0.0.1:")
        origin = "http://" + host
        client = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(CookieJar()))

        def request(path, data=None):
            req = urllib.request.Request(origin + path, data=data,
                                         headers={"Origin": origin, "Content-Type": "application/json"})
            with client.open(req, timeout=10) as response:
                return response.read()

        assert b"<html" in request("/")
        assert json.loads(request("/api/setup/status"))["needsSetup"] is first
        if first:
            request("/api/setup/admin", json.dumps({"username": "demo-admin", "password": uuid.uuid4().hex}).encode())
            request("/api/setup/complete", b"")
        return app

    launch("up")
    app = setup(True)
    launch("add", "bnp", "revolut")
    assert setup(False) == app
    rows = run("docker", "ps", "--filter", f"label=com.docker.compose.project={project}",
               "--format", "{{.Image}}").splitlines()
    assert sorted(rows) == [f"picsou-local:app-{revision}", f"picsou-local:banks-{revision}"]
    config = json.loads(run("docker", "inspect", app))[0]["Config"]
    assert "APP_UNRELATED=1" not in config["Env"]
    assert not (tmp_path / "secrets/single.env").exists()
    launch("remove", "bnp")
    assert "Enabled  revolut" in launch("list")
    launch("add", "bnp")
    launch("stop")
    launch("up")
    setup(False)
    assert "Enabled  revolut,bnp" in launch("list")


@pytest.mark.skipif(not IMAGE, reason="Needs the built alpha image")
def test_camoufox_renders_offline_as_revolut(alpha):
    run, _ = alpha
    # Worker health only tests the HTTP server. Exercise both profile reuse
    # and interactive rendering without a network or a member's profile.
    smoke = ROOT / "services/base/smoke_camoufox.py"
    probe = """
import os, runpy, sys, tempfile
sys.path.append("/app")
from browser import Adapter, display
os.environ["HOME"] = os.environ["TMPDIR"] = tempfile.mkdtemp()
with display(Adapter("revolut", 8010, "camoufox")):
    runpy.run_path("/smoke.py", run_name="__main__")
"""
    out = run("docker", "run", "--rm", "--init", "--network", "none", "--user", "999:8010",
              "--read-only", "--cap-drop", "ALL", "--security-opt", "no-new-privileges:true",
              "--shm-size=512m", "--tmpfs", "/tmp:mode=1777,nosuid,nodev,size=512m",
              "--tmpfs", "/tmp/.X11-unix:mode=1777,nosuid,nodev,size=1m",
              "-v", f"{smoke}:/smoke.py:ro", "--entrypoint", "/opt/fox/bin/python", IMAGE, "-I", "-c", probe)
    assert "headless=True: OK" in out
    assert "headless=False: OK" in out


@pytest.mark.skipif(not IMAGE, reason="Needs the built alpha image")
def test_all_optional_banks_in_one_service(alpha):
    run, project = alpha

    def containers():
        rows = run("docker", "ps", "--filter", f"label=com.docker.compose.project={project}",
                   "--format", '{{.Label "com.docker.compose.service"}} {{.ID}}')
        return dict(line.split() for line in rows.splitlines())

    banks = run("./picsou", "list").splitlines()[3:]
    assert {"bnp", "amex", "revolut", "bricks", "premiere-brique", "tr"} <= set(banks)
    run("./picsou", "up")
    app = containers()["app"]
    assert containers() == {"app": app}
    run("./picsou", "add", *banks)
    browser = containers()["browser"]
    assert containers() == {"app": app, "browser": browser}
    assert not run("docker", "port", browser)
    probe = (ROOT / "docker/tests/browser_probe.py").read_text()
    run("docker", "exec", browser, "python", "-I", "-c", probe, *banks)
    # Confirm that the app and service share every route, including when
    # both overlay files extend the SQLite stack's optional env_file.
    config = json.loads(run("docker", "inspect", app).strip())[0]["Config"]
    routes = [line for name in ("browser", "firefox")
              for line in (ROOT / f"docker/{name}.env").read_text().splitlines()]
    assert sorted(v for v in config["Env"] if "=http://browser:" in v) == sorted(routes)

    profiles = {"999": "/data/revolut-profiles", "8013": "/profiles/amex"}
    for uid, own in profiles.items():
        other = next(path for path in profiles.values() if path != own)
        run("docker", "exec", "-u", uid, browser, "sh", "-ec",
            'test ! -x "$2" && touch "$1/synthetic"', "check", own, other)
    # Without the other worker's authority, the display must refuse access.
    run("docker", "exec", "-u", "999", browser, "sh", "-ec",
        "test -S /tmp/.X11-unix/X217 && ! xdpyinfo -display :217")
    run("./picsou", "stop")
    run("./picsou", "up")
    browser = containers()["browser"]
    for uid, folder in profiles.items():
        run("docker", "exec", "-u", uid, browser, "test", "-f", folder + "/synthetic")
    run("./picsou", "remove", *(bank for bank in banks if bank != "bnp"))
    run("docker", "exec", containers()["browser"], "python", "-I", "-c", probe, "bnp")
    run("./picsou", "remove", "bnp")
    assert set(containers()) == {"app"}


@pytest.mark.skipif(not IMAGE or not os.getenv("PICSOU_ALPHA_MODULE_TEST_REVISION"), reason="Needs three module images")
def test_switch_engines_without_restarting_the_app(alpha, tmp_path):
    run, project = alpha
    (tmp_path / "alpha-version").write_text(os.environ["PICSOU_ALPHA_MODULE_TEST_REVISION"])

    def services():
        rows = run("docker", "ps", "--filter", f"label=com.docker.compose.project={project}",
                   "--format", '{{.Label "com.docker.compose.service"}} {{.ID}}')
        return dict(line.split() for line in rows.splitlines())

    def change(action, *banks):
        run("./picsou", "alpha", action, *banks)
        if action == "add":
            selected.update(banks)
        elif action == "remove":
            selected.difference_update(banks)
        live = services()
        assert live == {"app": app, "browser": live["browser"]}
        browser = live["browser"]
        run("docker", "exec", browser, "python", "-I", "-c", probe, *sorted(selected))
        for users, path in (({"amex"}, "/usr/bin/firefox"), ({"tr"}, "/opt/playwright-browsers"),
                            ({"bnp", "revolut"}, "/opt/camoufox-cache")):
            expected = "present" if users & selected else "absent"
            assert run("docker", "exec", browser, "sh", "-c",
                       'if [ -e "$1" ]; then echo present; else echo absent; fi', "probe", path) == expected
        return browser

    selected = set()
    probe = (ROOT / "docker/tests/browser_probe.py").read_text()
    run("./picsou", "alpha", "up")
    app = services()["app"]
    browser = change("add", "bnp", "revolut")
    run("docker", "exec", "-u", "999", browser, "touch", "/data/revolut-profiles/synthetic")
    change("add", "tr")
    browser = change("add", "amex")
    run("docker", "exec", "-u", "999", browser, "test", "-f", "/data/revolut-profiles/synthetic")
    run("docker", "exec", "-u", "8013", browser, "touch", "/profiles/amex/synthetic")
    change("remove", "tr")
    change("remove", "bnp", "revolut")
    change("add", "tr")
    change("remove", "amex")
    browser = change("add", "amex", "bnp", "revolut")
    run("docker", "exec", "-u", "8013", browser, "test", "-f", "/profiles/amex/synthetic")
    run("docker", "exec", "-u", "999", browser, "test", "-f", "/data/revolut-profiles/synthetic")
    run("./picsou", "alpha", "remove", *sorted(selected))
    assert services() == {"app": app}
