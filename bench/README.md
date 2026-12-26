# Benchmarks

This directory contains repository-level benchmark orchestration. Rust
microbenchmarks stay beside their crates under `rs/*/benches`, while the
`moq-bench` load generator and host sampler stay in `rs/moq-bench`.

`run.sh` owns builds, comparison rounds, and reporting. `relay.sh` owns the
temporary relay lifecycle and load execution shared by each comparison mode.
A temporary relay is ready only once its PID owns both the TCP listener and UDP
socket on its assigned port, plus the stream listener a `wss`, `tcp`, or `tls`
case dials. `lsof`, included in the Nix shell, verifies
ownership. A collision uses the existing startup attempts; exhausted attempts
fail with the relay log before any load starts.

Every session from `run.sh`, `browser/run.sh`, `local.py`, or `just bench` (so
every root `just bench*` recipe) holds the host's benchmark lock, `/tmp/moq-bench.lock`,
from the end of its argument checks until it exits, across all checkouts and
agents. A second session waits, printing the holder's PID, start time,
directory, and command; the file holds that record. `lock.sh COMMAND` holds it
for any other measurement. The kernel releases it once the session and every
process it started exit. It serializes benchmarks only: builds and tests from
other agents still run, so pick a quiet host and check the load each run
records. Bench a host as one Unix user: Linux's `fs.protected_regular` keeps a
second user from opening a lock file the first one created, whatever its mode,
and `xtask harness lock` refuses a link in the lock file's place.

## Suites

| Suite | Measures | Command |
| --- | --- | --- |
| [Rust benchmarks](rust/README.md) | Every Cargo bench target, timed by swole, alone or paired with a base | `just bench` |
| [Relay workloads](workloads/README.md) | A relay process under load, across transports, runtimes, and shard counts | `just bench-relay`, `bench-audio`, `bench-runtime`, `bench-shard` |
| [Relay profiles](profile/README.md) | Where a loaded relay spends CPU, lock waits, instructions, and heap | `just bench-profile` |
| [Fan-out](fanout/README.md) | Instructions per group for the chat fan-out, with no sockets | `just bench-fanout` |
| [kuic](kuic/README.md) | A kuic change against its merge-base | `just bench-kuic` |
| [Congestion control](cc-sim/README.md) | kuic, moq-noq-proto, and quinn-proto under simulated bufferbloat | `just bench-cc` |
| [Browser](browser/README.md) | The JS transport, CMAF, and media paths in Chromium | `just bench-browser` |
| [Headless JS packages](js/README.md) | JS packages under Bun | `just gh nightly js` |
| [Language bindings](bindings/README.md) | What each language wrapper adds over Rust | `just <go\|py\|kt\|cpp\|swift> bench` |
| [Weekly trends](weekly/README.md) | The published tables, paired comparisons, and nightly instruction counts | `just gh nightly <group>`, `just rs instructions` |
| [Local checks](local/README.md) | The JS edit loop, and how many checks a host runs at once | `just bench-local` |

`just bench-cc` holds no benchmark lock: it runs on a virtual clock, so host load
cannot move its numbers.
