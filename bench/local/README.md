# Local checks

## JS edit loop

`quest gate python3 bench/js-loop.py` times `sh/js/workspace.py check` and `test`
(wall and child CPU) after a one-line `@moq/net` edit that keeps its declarations,
one that changes an internal declaration, one that changes public TSDoc, and one
from a clean build, restoring the file after each
sample. `--actions`, `--scenarios` and `--samples` narrow a run.

## Local check capacity

Prepare the same warm dependencies and artifacts in each isolated checkout, then
compare solo and concurrent suites with their actual worker counts:

```bash
just bench-local --checkout "$PWD" --checkout /path/to/another/checkout \
  --workers 1 4 8 24 --samples 3 --cache warm -- \
  cargo nextest run --locked -p moq-net --lib
```

Each JSON record retains host load, configured workers and lanes, admission
delay, work wall time, total wall time, and child CPU time. Logs stay under each
checkout's `.tmp/local-bench/`. To compare Bun workspace fanout, repeat with
the same `bun run --filter=... test` command, then add `--sequential`. To compare
the module lanes `just check` runs at once, sweep `--jobs 1 3` over
`bash sh/dispatch.sh check BASE`, which is then admitted once as a whole.
Admission remains outside the suite's timeout clocks. Use separate checkouts to
avoid measuring Cargo's artifact lock instead of competing work.

`local.py` starts its workers without the benchmark lock's descriptor, which
`quest gate` and Bun would close anyway, so only `local.py` itself holds the
lock. Every exit of `local.py` stops its workers first. On Linux a SIGKILL or
OOM kill does too, even inside a Quest scope: each worker watches `local.py`
through a pidfd and stops once it exits. macOS has no pidfd, so there killing
`local.py` with SIGKILL frees the lock while its workers keep measuring until
their own gates exit, an accepted gap. Stop it with Ctrl-C or SIGTERM instead.
