"""Build the nextest filter for the workspace's simulated tests."""

import re
from pathlib import Path

# In-memory suites can run whole. In mixed crates select #[kio::test] by
# function name, plus ordinary tests using a shared simulator harness.
whole = {"kio", "kixel-net", "moq-net", "moq-net-tests"}
filters = [
    *(f"package(={crate})" for crate in sorted(whole)),
    "package(=qmux) & test(/^fuzz::tests::/)",
    "package(=moq-tokio) & test(/^(sim|sim_client|failover|local_reader)::/)",
    "package(=moq-relay) & test(/^(bitrate_caps::sim|cluster_drain|cluster_two_sessions|cluster_unknown|"
    "connection|federation|goaway_cluster|quic_sim|transport_peer_history)::/)",
    "package(=moq-relay) & test(/::simulated$/)",
]
for crate in sorted(Path("rs").iterdir()):
    if crate.name in whole:
        continue
    names = set()
    for directory in ("src", "tests"):
        for path in (crate / directory).rglob("*.rs"):
            source = path.read_text()
            names.update(re.findall(r"#\[kio::test\]\s+async fn (\w+)\(", source))
            # Plain and Tokio tests can enter the simulator directly or via a larger stack.
            for _, name, body in re.findall(r"(?ms)^([ \t]*)(?:async )?fn (\w+)\(\) \{(.*?)^\1\}", source):
                if "kio::clock::sim::run(" in body or "run_sim(" in body:
                    names.add(name)
    if names:
        filters.append(f"package(={crate.name}) & test(/(^|::)({'|'.join(sorted(names))})$/)")

# Known bugs fail the cache oracle's gate under other schedules; Nightly's `test cache-oracle` runs
# it under them with room for those.
print(f"({' | '.join(f'({term})' for term in filters)}) & not test(/^cache_oracle::/)")
