"""The experimental launcher must never start a third service."""
import json
import os
import shutil
import subprocess
import uuid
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
