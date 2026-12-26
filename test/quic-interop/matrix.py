"""Set up the pinned QUIC Interop Runner and judge its results against cases.toml.

    matrix.py prepare RUNNER IMAGE [--podman]
    matrix.py peers
    matrix.py check RESULTS.json...

`prepare` points the runner at kuic's image and the pinned peers and
simulator and patches what it logs and judges, and `peers` lists the peers.
`check` fails on every cell whose result differs from what cases.toml expects,
and deletes the runner's logs of every other cell.
"""

import argparse
import json
import re
import shutil
import sys
import tomllib
from pathlib import Path

CONFIG = Path(__file__).with_name("cases.toml")
SELF = "kuic"

# Replacements in the runner's TestCasePortRebinding.check, which `prepare` explains.
REBIND_PATCH = [
    ("        challenges = set()\n", "        challenges = {}\n"),
    (
        """                else:
                    challenges.add(getattr(p["quic"], "path_challenge.data"))
""",
        """                challenges[cur] = []
            if cur in challenges and hasattr(p["quic"], "path_challenge.data"):
                challenges[cur].append(getattr(p["quic"], "path_challenge.data"))
""",
    ),
    (
        """        unresponded = [c for c in challenges if c not in responses]
""",
        """        received = {
            getattr(p["quic"], "path_challenge.data")
            for p in self._client_trace()._get_packets(
                self._client_trace()._get_direction_filter(Direction.FROM_SERVER)
                + " quic"
            )
            if hasattr(p["quic"], "path_challenge.data")
        }
        unresponded = []
        for path, sent in challenges.items():
            first = next((c for c in sent if c in received), None)
            if first is None:
                logging.info("No PATH_CHALLENGE on %s reached the client: %s", path, sent)
                return TestResult.FAILED
            if first not in responses:
                unresponded.append(first)
""",
    ),
]


def load(path=CONFIG):
    with open(path, "rb") as f:
        config = tomllib.load(f)
    unsupported = config.get("unsupported", {})
    for role in unsupported:
        if role not in ("client", "server"):
            sys.exit(f"cases.toml: unsupported.{role} is not a role")
    for known in config.get("known", []):
        missing = {"client", "server", "case", "result", "why"} - known.keys()
        if missing:
            sys.exit(f"cases.toml: known entry {known} lacks {sorted(missing)}")
        if known["result"] not in ("unsupported", "failed"):
            sys.exit(f"cases.toml: known entry {known} must expect unsupported or failed")
        if SELF not in (known["client"], known["server"]):
            sys.exit(f"cases.toml: known entry {known} does not involve {SELF}")
    return config


def prepare(args):
    config = load()
    runner = Path(args.runner)
    impls = {SELF: {"image": args.image, "url": "https://github.com/moq-dev/moq", "role": "both"}}
    for name, peer in config["peers"].items():
        impls[name] = {"image": peer["image"], "url": peer["url"], "role": "both"}
    (runner / "implementations_quic.json").write_text(json.dumps(impls, indent=2) + "\n")

    compose = runner / "docker-compose.yml"
    text = compose.read_text()
    pins = {
        "martenseemann/quic-network-simulator": config["runner"]["sim"],
        "martenseemann/quic-interop-iperf-endpoint": config["runner"]["iperf"],
    }
    for image, pinned in pins.items():
        text, n = re.subn(rf"^(\s+image: ){re.escape(image)}$", rf"\g<1>{pinned}", text, flags=re.M)
        if n == 0:
            sys.exit(f"docker-compose.yml no longer names {image}; update the pins")
    if args.podman:
        # Rootless Podman refuses interface names (a Docker 28.1 field) and a memlock
        # limit above its own, and SELinux hides the runner's bind mounts from a
        # labelled container. Without names, the simulator's networks still attach in
        # the order eth0, eth1 that it expects.
        text = re.sub(r"^\s+interface_name: .*\n", "", text, flags=re.M)
        text = re.sub(r"^\s+ulimits:\n\s+memlock: .*\n", "", text, flags=re.M)
        text = re.sub(
            r"^(\s+)container_name: ", r"\1security_opt:\n\1  - label=disable\n\1container_name: ", text, flags=re.M
        )
    # Both endpoints see KUIC_TRACE, which the interop.py patch below sets.
    text, n = re.subn(
        r"^(\s+)(- TESTCASE=\$TESTCASE_(?:SERVER|CLIENT))$", r"\1\2\n\1- KUIC_TRACE=${KUIC_TRACE:-}", text, flags=re.M
    )
    if n != 2:
        sys.exit("docker-compose.yml no longer sets TESTCASE where expected; update the patch")
    compose.write_text(text)

    # The runner keeps logs only for cells that failed or passed, so an unexpected
    # unsupported cell would reach `check` with nothing to diagnose it by.
    interop = runner / "interop.py"
    text, n = re.subn(
        r"^(\s+)if status == TestResult\.FAILED or status == TestResult\.SUCCEEDED:\n(\s+log_dir = )",
        r"\1if True:\n\2",
        interop.read_text(),
        flags=re.M,
    )
    if n != 1:
        sys.exit("interop.py no longer saves logs where expected; update the patch")
    # A cell that times out is stopped without the variables its Compose file needs, so
    # Compose rejects the file and the cell's containers keep running into the next cell,
    # whose simulator then forwards to a server that is gone.
    text, n = re.subn(
        r'^(\s+)"docker compose --env-file empty\.env stop " \+ containers,',
        r'\1params + " docker compose --env-file empty.env stop " + containers,',
        text,
        flags=re.M,
    )
    if n != 1:
        sys.exit("interop.py no longer stops a timed-out cell where expected; update the patch")
    # A failed test case keeps kuic's trace log (run_endpoint.sh), but a measurement must not
    # pay for tracing, and the endpoint cannot tell one from a test case: both read as
    # TESTCASE=transfer.
    text, n = re.subn(
        r"^(\s+)(params \+= \" \"\.join\(test\.additional_envs\(\)\))$",
        r'\1\2\n\1if not isinstance(test, testcases_quic.Measurement):\n\1    params += " KUIC_TRACE=1"',
        text,
        flags=re.M,
    )
    if n != 1:
        sys.exit("interop.py no longer passes a test's environment where expected; update the patch")
    interop.write_text(text)

    # The rebind cases want a response to the first challenge on each new path, even when
    # the simulator's full queue dropped it. The first one that reaches the client is what
    # it must answer, and a path where none did still fails.
    testcases = runner / "testcases_quic.py"
    text = testcases.read_text()
    for old, new in REBIND_PATCH:
        if text.count(old) != 1:
            sys.exit("testcases_quic.py no longer checks path challenges where expected; update the patch")
        text = text.replace(old, new)
    testcases.write_text(text)


def expected(config, client, server, case):
    """The results a cell may read, and why it is not just a pass.

    A known failure may also pass: loss makes those cases probabilistic.
    """
    for known in config.get("known", []):
        if (known["client"], known["server"], known["case"]) == (client, server, case):
            if known["result"] == "failed":
                return {"failed", "succeeded"}, known["why"]
            return {known["result"]}, known["why"]
    unsupported = config.get("unsupported", {})
    for role, name in (("client", client), ("server", server)):
        if name == SELF and case in unsupported.get(role, {}):
            return {"unsupported"}, unsupported[role][case]
    return {"succeeded"}, ""


def cells(results):
    """Yield (client, server, case, result) from one runner JSON export."""
    servers = results["servers"]
    for i, client in enumerate(results["clients"]):
        for j, server in enumerate(servers):
            row = i * len(servers) + j
            for cell in results["results"][row] + results["measurements"][row]:
                yield client, server, cell["name"], cell["result"]


def check(args):
    config = load()
    mismatches = []
    seen = 0
    for path in args.results:
        with open(path) as f:
            results = json.load(f)
        for client, server, case, result in cells(results):
            seen += 1
            want, why = expected(config, client, server, case)
            if result not in want:
                mismatches.append((client, server, case, result, "/".join(sorted(want)), why))
            else:
                if why and result == "succeeded":
                    print(f"PASSED client={client} server={server} {case}, a known failure ({why})")
                # Keep the logs and pcaps of a mismatch only: every cell keeps them, and a
                # full matrix's would bury the one that matters.
                shutil.rmtree(Path(results["log_dir"]) / f"{server}_{client}" / case, ignore_errors=True)
    if seen == 0:
        sys.exit("no results: the runner ran no cell")
    for client, server, case, result, want, why in mismatches:
        note = f" ({why})" if why else ""
        print(f"MISMATCH client={client} server={server} {case}: got {result}, expected {want}{note}")
    print(f"{seen - len(mismatches)}/{seen} cells as expected")
    return 1 if mismatches else 0


def main():
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("prepare")
    p.add_argument("runner")
    p.add_argument("image")
    p.add_argument("--podman", action="store_true")
    c = sub.add_parser("check")
    c.add_argument("results", nargs="+")
    sub.add_parser("peers")
    args = parser.parse_args()
    if args.command == "prepare":
        prepare(args)
        return 0
    if args.command == "peers":
        print(",".join(load()["peers"]))
        return 0
    return check(args)


if __name__ == "__main__":
    sys.exit(main())
