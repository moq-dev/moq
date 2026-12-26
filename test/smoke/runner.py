#!/usr/bin/env python3
"""Run the upstream Docker interop matrices that touch moq-dev."""

import argparse
import copy
import html
import json
import shutil
import subprocess
import time
from pathlib import Path

OWN = ("moq-dev-rs", "moq-dev-js")
RELAY_IMAGE = "moq-interop-relay:local"
# Only our clients against this checkout's relay gate the run. Every other pair
# depends on a third party or a feature we don't serve, so it is reported but
# optional, as relays.sh treats every relay but moq-dev's.
REQUIRED = {(client, "moq-dev-rs") for client in OWN}
BASELINE = Path(__file__).with_name("interop-baseline.json")


def load_baseline(path=BASELINE):
    """The optional (client, relay, mode) cells the last interop audit saw green."""
    relays = json.loads(path.read_text())["runner"]
    cells = [
        (client, relay, mode) for relay, clients in relays.items() for client in clients for mode in clients[client]
    ]
    if len(set(cells)) != len(cells) or any(cell[:2] in REQUIRED for cell in cells):
        raise ValueError("the baseline lists each optional cell once; required pairs gate on their own")
    return set(cells)


def classify(runs, baseline):
    """Sort what did not pass by who has to look at it."""
    ran = {(run["client"], run["relay"], run["mode"]) for run in runs}
    red = {(run["client"], run["relay"], run["mode"]) for run in runs if run["status"] != "pass"}
    ran_pairs = {cell[:2] for cell in ran}
    return {
        # A required pair the registry no longer pairs fails too, rather than passing unchecked.
        "required": sorted(pair for pair in REQUIRED if pair not in ran_pairs or any(cell[:2] == pair for cell in red)),
        "regressions": sorted(red & baseline),
        "unavailable": sorted(baseline - ran),
        "optional": sorted(cell for cell in red - baseline if cell[:2] not in REQUIRED),
    }


def report_html(index, verdict, inventory):
    """Lead the upstream index with the regressions and end it with what did not run."""

    def section(title, items):
        rows = "".join(f"<li>{html.escape(item)}</li>" for item in items)
        return f"<h2>{title}</h2><ul>{rows}</ul>" if rows else ""

    if index.count("<body>") != 1 or index.count("</body>") != 1:
        raise ValueError("upstream HTML report has no single body")
    cells = {
        name: [f"{client} \N{RIGHTWARDS ARROW} {relay} ({mode})" for client, relay, mode in verdict[name]]
        for name in ("regressions", "unavailable")
    }
    images = [
        f"{entry['implementation']} {entry['role']}: {entry['image']} ({entry['status'].removeprefix('not run: ')})"
        for entry in inventory
        if entry["status"] != "selected"
    ]
    head = section("Regressions", cells["regressions"])
    tail = section("Baseline cells not run", cells["unavailable"]) + section("Not run", images)
    return index.replace("<body>", f"<body>{head}").replace("</body>", f"{tail}</body>")


def matrices(registry, missing=frozenset()):
    """Keep the published images not in `missing` and partition the pairs around our relay and clients."""
    registry = copy.deepcopy(registry)
    implementations = registry["implementations"]
    relay = implementations["moq-dev-rs"]["roles"]["relay"]["docker"]
    relay["image"] = RELAY_IMAGE
    relay.pop("build", None)
    inventory = []
    for name, implementation in implementations.items():
        for role in ("relay", "client"):
            docker = implementation.get("roles", {}).get(role, {}).get("docker")
            if not docker:
                continue
            image = docker["image"]
            # Local adapter tags need a build even when their base is published.
            if docker.get("build") and "/" not in image:
                status = "not run: local build only"
            elif image in missing:
                status = "not run: image unavailable"
            else:
                status = "selected"
            inventory.append({"implementation": name, "role": role, "image": image, "status": status})
            if status != "selected":
                del implementation["roles"][role]["docker"]
    if any("docker" not in implementations[name]["roles"]["client"] for name in OWN):
        raise ValueError("the registry must provide both moq-dev client images")

    to_relay = copy.deepcopy(registry)
    from_clients = copy.deepcopy(registry)
    for name in implementations:
        if name != "moq-dev-rs":
            to_relay["implementations"][name]["roles"].pop("relay", None)
        if name not in OWN:
            from_clients["implementations"][name]["roles"].pop("client", None)
    # The first matrix already covers both of our clients against our relay.
    from_clients["implementations"]["moq-dev-rs"]["roles"].pop("relay", None)
    return (to_relay, from_clients), inventory


def modes(docker):
    """The runner's modes for a docker relay: one per declared endpoint, else plain docker."""
    return [f"docker-{endpoint['transport']}" for endpoint in docker.get("endpoints", [])] or ["docker"]


def expected_runs(registry):
    """Every (client, relay, mode) run the runner should report for this registry."""
    implementations = registry["implementations"]
    return {
        (client, relay, mode)
        for client, client_info in implementations.items()
        if client_info.get("roles", {}).get("client", {}).get("docker")
        for relay, relay_info in implementations.items()
        if relay_info.get("roles", {}).get("relay", {}).get("docker")
        and set(client_info["draft_versions"]) & set(relay_info["draft_versions"])
        for mode in modes(relay_info["roles"]["relay"]["docker"])
    }


def validate_summary(summary, expected):
    runs = summary["runs"]
    actual = {(run["client"], run["relay"], run["mode"]) for run in runs}
    if actual != expected or len(runs) != len(expected):
        raise ValueError(f"incomplete runner coverage: expected {sorted(expected)}, got {sorted(actual)}")
    if any(run["status"] not in ("pass", "fail", "timeout") for run in runs):
        raise ValueError("skipped image or unknown verdict in runner summary")


def run(upstream, output, strict_baseline=False):
    if output.exists():
        raise ValueError(f"report destination already exists: {output}")
    baseline = load_baseline()
    registry_file = upstream / "implementations.json"
    original = registry_file.read_text()
    registry = json.loads(original)
    for command in (["docker", "info"], ["docker", "compose", "version"]):
        subprocess.run(command, check=True)
    unfiltered, inventory = matrices(registry)
    own = {registry["implementations"][name]["roles"]["client"]["docker"]["image"] for name in OWN}
    missing = set()
    images = {entry["image"] for entry in inventory if entry["status"] == "selected"}
    for image in sorted(images - {RELAY_IMAGE}):
        # A registry blip would otherwise abort both matrices before any report.
        for attempt in range(1, 4):
            if not subprocess.run(["docker", "pull", image]).returncode:
                break
            if attempt < 3:
                time.sleep(attempt * 2)
            elif image in own:
                raise SystemExit(f"failed to pull {image}")
            else:
                # A third party's unpublished image only removes its optional pairs, listed under Not run.
                missing.add(image)
    plans, inventory = matrices(registry, missing)
    subprocess.run(["docker", "image", "inspect", RELAY_IMAGE], check=True)
    subprocess.run(["make", "certs"], cwd=upstream, check=True)
    results = upstream / "results"
    if results.exists():
        raise ValueError(f"runner checkout already contains results: {results}")
    combined = None
    target = None
    try:
        for index, plan in enumerate(plans):
            registry_file.write_text(json.dumps(plan))
            expected = expected_runs(plan)
            if not expected:
                # Unpublished images can empty the optional matrix; the registry alone must not.
                if expected_runs(unfiltered[index]):
                    continue
                raise ValueError(f"runner matrix {index} has no compatible pairs")
            # The runner exits nonzero on any red pair; the validated summary decides instead.
            subprocess.run(["bash", "run-interop-tests.sh", "--docker-only"], cwd=upstream)
            summaries = list(results.glob("*/summary.json"))
            if len(summaries) != 1:
                raise ValueError("runner must produce exactly one summary per matrix")
            summary_file = summaries[0]
            summary = json.loads(summary_file.read_text())
            validate_summary(summary, expected)
            if combined is None:
                combined = summary
                target = upstream / "combined"
                summary_file.parent.rename(target)
            else:
                combined["runs"].extend(summary["runs"])
                for log in summary_file.parent.glob("*.log"):
                    shutil.move(log, target / log.name)
                shutil.rmtree(summary_file.parent)
        target.rename(results / "nightly")
        (results / "nightly" / "summary.json").write_text(json.dumps(combined, indent=2) + "\n")
        subprocess.run(["bash", "generate-report.sh", "results/nightly"], cwd=upstream, check=True)
        if not (results / "index.html").is_file() or not (results / "nightly" / "report.html").is_file():
            raise ValueError("upstream HTML report is missing")
        (results / "inventory.json").write_text(json.dumps(inventory, indent=2) + "\n")
        verdict = classify(combined["runs"], baseline)
        (results / "verdict.json").write_text(json.dumps(verdict, indent=2) + "\n")
        index_file = results / "index.html"
        index_file.write_text(report_html(index_file.read_text(), verdict, inventory))
        shutil.copytree(results, output)
    finally:
        registry_file.write_text(original)
        subprocess.run(
            ["docker", "compose", "-f", "docker-compose.test.yml", "down", "--timeout", "1"], cwd=upstream, check=True
        )
    # Workflow annotations, so a green job still shows them.
    skipped = [entry for entry in inventory if entry["status"] != "selected"]
    if skipped:
        images = [f"{entry['image']} ({entry['status'].removeprefix('not run: ')})" for entry in skipped]
        print(f"::warning::UNAVAILABLE images, their pairs not run: {images}")
    if verdict["unavailable"]:
        print(f"::warning::UNAVAILABLE baseline cells, not run: {verdict['unavailable']}")
    if verdict["optional"]:
        print(f"::warning::optional runs not passing (reported only): {verdict['optional']}")
    if verdict["regressions"]:
        print(f"::error::REGRESSION, green in the last audit: {verdict['regressions']}")
    # Fail only after the report shows every pair.
    if verdict["required"]:
        raise SystemExit(f"required pairs failed: {verdict['required']}; see the report")
    if strict_baseline and verdict["regressions"]:
        raise SystemExit(f"baseline cells regressed: {verdict['regressions']}; see the report")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("upstream", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--strict-baseline", action="store_true", help="also fail when a baseline cell regressed")
    args = parser.parse_args()
    run(args.upstream.resolve(), args.output.resolve(), args.strict_baseline)


if __name__ == "__main__":
    main()
