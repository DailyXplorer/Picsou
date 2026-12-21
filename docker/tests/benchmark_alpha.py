"""Compare warm-image SQLite deployments on a Linux Docker Engine (cgroup v2).

Run on an idle test host with local image tags in PICSOU_RELEASE_TEST_IMAGE,
PICSOU_TEST_BNP_IMAGE, PICSOU_TEST_REVOLUT_IMAGE and PICSOU_ALPHA_TEST_IMAGE.
Print one JSON record per trial. Never attach a real installation or account.
Use --app-only to measure the native connectors without any optional banks.
Use --compare-modules with PICSOU_CAMOUFOX_TEST_IMAGE to compare the
complete image against the single module for BNP and Revolut.
"""
import argparse
import json
import os
import shutil
import statistics
import subprocess
import tempfile
import time
import urllib.request
import uuid
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
MIB = 1024 ** 2


def engine(path):
    return json.loads(subprocess.check_output([
        "curl", "--max-time", "10", "--fail", "--silent", "--show-error",
        "--unix-socket", "/var/run/docker.sock", "http://localhost/v1.45/" + path,
    ]))


def image_size(tags):
    # Docker history lists newest first. Count the uncompressed layer once
    # for each distinct parent chain, even if both banks use the same base.
    sizes = {}
    for tag in tags:
        image = engine(f"images/{tag}/json")
        layers = image["RootFS"]["Layers"]
        history = engine(f"images/{image['Id']}/history")
        entries = [row["Size"] for row in reversed(history) if row["Size"]]
        if len(layers) != len(entries):
            raise ValueError(f"Cannot match non-empty layers for {tag}")
        for index, size in enumerate(entries, 1):
            chain = tuple(layers[:index])
            if sizes.setdefault(chain, size) != size:
                raise ValueError("Inconsistent layer size")
    return round(sum(sizes.values()) / MIB, 2)


def sample(ids):
    memory = cpu = 0
    for container in ids:
        row = engine(f"containers/{container}/stats?stream=false&one-shot=true")
        usage = row["memory_stats"]
        memory += usage["usage"] - usage["stats"]["inactive_file"]
        cpu += row["cpu_stats"]["cpu_usage"]["total_usage"]
    return memory / MIB, cpu, time.monotonic_ns()


def trial(folder, mode, app, banks, alpha):
    project = "picsou-bench-" + uuid.uuid4().hex[:12]
    env = {**os.environ, "PICSOU_SINGLE_PROJECT": project, "PICSOU_HTTP_BIND": "127.0.0.1:0",
           "PICSOU_BROWSER_MODE": "alpha" if mode == "native" else mode,
           "PICSOU_SINGLE_IMAGE": app, "PICSOU_ALPHA_IMAGE": alpha}
    for name in ("picsou", "browser.env", "firefox.env", "compose.alpha.yml", "compose.browser.yml"):
        shutil.copy(ROOT / name, folder)
    spec = (ROOT / "compose.sqlite.yml").read_text()
    registry = "ghcr.io/cloeille/picsou-finance/"
    for bank, image in banks.items():
        spec = spec.replace(f"{registry}{bank}-auth:latest", image)
    # The scale-zero build dependency never runs. Avoid a registry lookup.
    if banks:
        spec = spec.replace(registry + "sidecar-camoufox:latest", banks["bnp"])
    (folder / "compose.sqlite.yml").write_text(spec)

    def run(*cmd):
        return subprocess.check_output(cmd, cwd=folder, env=env, text=True, timeout=160).strip()

    compose = ["docker", "compose", "-p", project, "-f", "compose.sqlite.yml"]
    if mode != "dedicated":
        compose += ["-f", "compose.browser.yml", "-f", "compose.alpha.yml"]
    try:
        start = time.monotonic()
        if banks:
            run("./picsou", "add", *banks)
        else:
            run("./picsou", "up")
        ready = time.monotonic() - start
        ids = run("docker", "ps", "-q", "--filter", f"label=com.docker.compose.project={project}").split()
        if len(ids) != {"native": 1, "alpha": 2, "dedicated": 3}[mode]:
            raise RuntimeError("Unexpected deployment")
        origin = "http://" + run(*compose, "port", "app", "8080")
        for path, marker in [("/", b"<html"), ("/actuator/health", b'"UP"')]:
            with urllib.request.urlopen(origin + path, timeout=5) as response:
                if marker not in response.read():
                    raise RuntimeError("Application probe failed")
        time.sleep(2)
        samples = [sample(ids)]
        for _ in range(6):
            time.sleep(1)
            samples.append(sample(ids))
        _, cpu, begin = samples[0]
        _, final, end = samples[-1]
        return dict(mode=mode, containers=len(ids), ready_s=round(ready, 3),
                    idle_mib=round(statistics.median(row[0] for row in samples), 2),
                    cpu_ms=round((final - cpu) / 1e6, 2), interval_s=round((end - begin) / 1e9, 3),
                    cpu_pct=round(100 * (final - cpu) / (end - begin), 3))
    finally:
        run(*compose, "--profile", "*", "down", "-v", "--remove-orphans")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode_group = parser.add_mutually_exclusive_group()
    mode_group.add_argument("--app-only", action="store_true")
    mode_group.add_argument("--compare-modules", action="store_true")
    args = parser.parse_args()
    app = os.environ["PICSOU_RELEASE_TEST_IMAGE"]
    if args.app_only:
        alpha, banks = "", {}
        sizes = {"native": image_size([app])}
    elif args.compare_modules:
        # Both services use exactly the same Compose topology and probes.
        # Neither dedicated bank image participates in this comparison.
        banks = {"bnp": app, "revolut": app}
        images = {"complete": os.environ["PICSOU_ALPHA_TEST_IMAGE"],
                  "camoufox": os.environ["PICSOU_CAMOUFOX_TEST_IMAGE"]}
        sizes = {key: image_size([app, tag]) for key, tag in images.items()}
    else:
        alpha = os.environ["PICSOU_ALPHA_TEST_IMAGE"]
        banks = {key: os.environ[f"PICSOU_TEST_{key.upper()}_IMAGE"] for key in ("bnp", "revolut")}
        sizes = {"dedicated": image_size([app, *banks.values()]), "alpha": image_size([app, alpha])}
    for pair in range(5):
        order = reversed(sizes) if pair % 2 else sizes
        for mode in order:
            with tempfile.TemporaryDirectory() as folder:
                if args.compare_modules:
                    row = trial(Path(folder), "alpha", app, banks, images[mode])
                    row["mode"] = mode
                else:
                    row = trial(Path(folder), mode, app, banks, alpha)
                print(json.dumps(dict(pair=pair + 1, image_mib=sizes[mode], **row)), flush=True)
