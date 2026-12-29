"""Document crates apart from each other, several at once, for `sh/api-diff/run.sh`.

Usage: python3 sh/api-diff/isolated.py LANES_DIR WORKSPACE_JSON < JOBS

Each JOBS line is tab-separated: the space-separated libraries, the directory their rustdoc JSON
goes in, and the `cargo doc` arguments that document them and nothing else. WORKSPACE_JSON is
`cargo metadata --no-deps`.

A crate with a private feature needs a command of its own, since Cargo unifies features across the
packages one command selects. Selecting only crates that leave each other's private features off is
not enough: their public ones pull more crates into a shared dependency, whose blanket impls
then show on every type. Cargo locks a target directory for a whole build, so each lane has one,
under LANES_DIR. The supervisor keeps these for the re-export checks, then discards them locally.

The job with the most crates below it starts first. A job compiles everything below its own crates,
so those are the long ones, and the last to start sets when the run ends. None waits for the crates
it builds on: each job's features make its dependencies compilations of its own (one run compiled
moq-net under 16 mbx keys), so an earlier job leaves a later one little to reuse. Starting each layer
after the one below took the lanes 107 s against 22 s with moq-net edited (64 CPUs, 16 lanes).
"""

import functools
import json
import os
import queue
import shutil
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

# Each lane keeps its own copy of the dependencies (about 1.2 GB), so a small host gets one, as a
# hosted runner has little disk. API_DIFF_LANES overrides the count.
CPUS_PER_LANE = 4


def worker_budget(cpus):
    value = os.environ.get("QUEST_WORKERS")
    if value:
        budget = int(value)
        if budget < 1:
            raise ValueError("QUEST_WORKERS must be a positive integer")
        return budget
    if os.environ.get("GITHUB_ACTIONS") == "true" or os.environ.get("CHECK_DEDICATED_HOST") == "1":
        return cpus
    return min(cpus, 8)


def cargo_jobs(default):
    value = os.environ.get("CARGO_BUILD_JOBS")
    if value:
        jobs = int(value)
        if jobs < 1:
            raise ValueError("CARGO_BUILD_JOBS must be a positive integer")
        return jobs
    return default


def longest_first(jobs, packages):
    """`jobs` by how many workspace crates each one's libraries build on, most first."""
    crates = {package["name"]: package for package in packages}
    owners = {target["name"].replace("-", "_"): p["name"] for p in packages for target in p["targets"]}

    @functools.cache
    def below(name):
        # A dev-dependency is not built, and may point back at its dependent.
        direct = {d["name"] for d in crates[name]["dependencies"] if d["kind"] != "dev" and d["name"] in crates}
        return frozenset(direct.union(*map(below, direct)))

    def reach(job):
        # A released library may since have been renamed or removed.
        names = [owners[library] for library in job[0].split() if library in owners]
        return len(frozenset(names).union(*map(below, names)))

    return sorted(jobs, key=reach, reverse=True)


def main():
    root = Path(sys.argv[1])
    packages = json.loads(Path(sys.argv[2]).read_text())["packages"]
    jobs = longest_first([line.split("\t") for line in sys.stdin.read().splitlines()], packages)
    cpus = os.cpu_count() or 1
    budget = worker_budget(cpus)
    requested = os.environ.get("API_DIFF_LANES")
    if requested:
        limit = int(requested)
        if limit < 1:
            raise ValueError("API_DIFF_LANES must be a positive integer")
    else:
        limit = max(1, budget // CPUS_PER_LANE)
    cargo_budget = cargo_jobs(budget)
    limit = min(limit, budget, cargo_budget)
    count = max(1, min(limit, len(jobs)))
    # The lanes together start no more compilers than one Cargo would.
    parallel = f"-j{max(1, cargo_budget // count)}"
    lanes = queue.SimpleQueue()
    for lane in range(count):
        lanes.put(root / str(lane))

    def document(job):
        libraries, output, *arguments = job
        lane = lanes.get()
        try:
            # Both sides' versions write the same file, so only what this command writes may be copied.
            shutil.rmtree(lane / "doc", ignore_errors=True)
            done = subprocess.run(
                ["cargo", "doc", parallel, *arguments],
                env={**os.environ, "CARGO_TARGET_DIR": str(lane)},
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
            )
            # In one write, so the lanes' logs don't interleave.
            sys.stderr.buffer.write(done.stdout)
            sys.stderr.buffer.flush()
            done.check_returncode()
            Path(output).mkdir(parents=True, exist_ok=True)
            for library in libraries.split():
                shutil.copy(lane / "doc" / f"{library}.json", output)
        finally:
            lanes.put(lane)

    with ThreadPoolExecutor(count) as pool:
        running = [pool.submit(document, job) for job in jobs]
        try:
            for job in running:
                job.result()
        except BaseException:
            pool.shutdown(cancel_futures=True)
            raise


if __name__ == "__main__":
    main()
