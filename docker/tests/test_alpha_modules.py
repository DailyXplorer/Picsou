"""Use real Compose resolution and record which local images the operator needs."""
import json
import os
import shutil
import subprocess
from pathlib import Path

import pytest

DOCKER = Path(__file__).resolve().parents[1]
REVISION = "ab" * 6


def install(folder):
    for path in DOCKER.iterdir():
        if path.name in ("picsou", "browser.env", "firefox.env") or path.name.startswith("compose."):
            shutil.copy(path, folder)
    (folder / "alpha-version").write_text(REVISION)
    for role in ("app", "camoufox", "chromium", "amex"):
        (folder / f"{role}.tar.gz").touch()


@pytest.fixture
def launch(tmp_path):
    install(tmp_path)
    stub = tmp_path / "docker"
    stub.write_text("""#!/bin/sh
set -eu
case "$*" in
    *"config --services"|*"config --quiet") exec "$REAL_DOCKER" "$@" ;;
    "image inspect picsou-local:"*) test -e "${3#*:}" ;;
    "image load --input "*) touch "${4%.tar.gz}-$REVISION"; echo "$4" >> loads ;;
    *"ps -q browser") test ! -f stopped && echo running || true ;;
    *"rm --force browser") test -f stopped ;;
    *"down") touch stopped ;;
    *"up -d --no-build --wait --pull never"*)
        args=""
        while [ "$1" != "up" ]; do args="$args $1"; shift; done
        "$REAL_DOCKER" $args config --format json > config.json ;;
    *) exit 2 ;;
esac
""")
    stub.chmod(0o700)

    def run(*args, check=True):
        env = {**os.environ, "PATH": f"{tmp_path}:{os.environ['PATH']}", "REVISION": REVISION,
               "REAL_DOCKER": shutil.which("docker"), "PICSOU_ALPHA_PROJECT": "test-modules"}
        return subprocess.run(["./picsou", "alpha", *args], cwd=tmp_path, env=env, check=check,
                              text=True, capture_output=True, timeout=30)

    return run


def test_native_only_starts_with_an_empty_selection(launch, tmp_path):
    launch("up")
    launch("add", "bourso")
    assert (tmp_path / "loads").read_text().splitlines() == ["app.tar.gz"]
    assert "Enabled  none" in launch("list").stdout
    assert "browser" not in json.loads((tmp_path / "config.json").read_text())["services"]


@pytest.mark.parametrize("selection,primary,mounted", [
    ("bnp", "camoufox", set()),
    ("amex revolut", "amex", set()),
    ("bnp revolut", "amex", {"camoufox"}),
    ("tr lbp", "chromium", set()),
    ("tr bricks", "camoufox", {"chromium"}),
    ("amex premiere-brique", "amex", {"camoufox"}),
    ("amundi amex", "amex", {"chromium"}),
    ("revolut tr amex", "amex", {"chromium"}),
    ("tr bnp amex", "amex", {"camoufox", "chromium"}),
])
def test_only_selected_engines_load_once(launch, tmp_path, selection, primary, mounted):
    launch("add", *selection.split())
    launch("up")
    loads = (tmp_path / "loads").read_text().splitlines()
    assert sorted(loads) == sorted(f"{role}.tar.gz" for role in {"app", primary, *mounted})
    config = json.loads((tmp_path / "config.json").read_text())
    browser = config["services"]["browser"]
    assert browser["image"] == f"picsou-local:{primary}-{REVISION}"
    mounts = [v for v in browser["volumes"] if v["type"] == "image"]
    assert {v["source"] for v in mounts} == {f"picsou-local:{name}-{REVISION}" for name in mounted}
    assert all(v["read_only"] for v in mounts)
    assert browser["environment"]["PICSOU_BROWSER_BANKS"].split(",") == selection.split()


def test_missing_engine_keeps_previous_selection_and_stopped_remove_loads_nothing(launch, tmp_path):
    launch("add", "amex")
    state = tmp_path / "secrets/alpha.env"
    saved = state.read_bytes()
    (tmp_path / "camoufox.tar.gz").unlink()
    assert launch("add", "bnp", check=False).returncode != 0
    assert state.read_bytes() == saved
    launch("add", "tr")
    launch("stop")
    (tmp_path / f"chromium-{REVISION}").unlink()
    before = (tmp_path / "loads").read_bytes()
    launch("remove", "amex")
    assert "Enabled  tr" in launch("list").stdout
    assert (tmp_path / "loads").read_bytes() == before


def test_missing_mount_definition_keeps_the_working_selection(launch, tmp_path):
    launch("add", "bnp")
    (tmp_path / "compose.alpha-chromium.yml").unlink()
    result = launch("add", "tr", check=False)
    assert result.returncode != 0
    assert "image mounts" in result.stderr
    assert launch("list").stdout.splitlines()[1].split() == ["Enabled", "bnp"]
