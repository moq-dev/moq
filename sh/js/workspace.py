#!/usr/bin/env python3
"""Run checks, builds and tests for changed Bun workspaces and their dependents."""

import collections
import contextlib
import fnmatch
import hashlib
import json
import math
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import Future, ThreadPoolExecutor, as_completed
from pathlib import Path, PureWindowsPath

ROOT = Path(__file__).resolve().parents[2]
DEPENDENCIES = ("dependencies", "devDependencies", "peerDependencies", "optionalDependencies")
SOURCES = (".ts", ".tsx", ".mts", ".cts", ".js", ".mjs", ".cjs")
# Tooling every package runs from its scripts by path, which no manifest edge records, so a change
# to it checks every package.
SHARED = ("js/common",)
# Shrinking lint lists such as no-double-cast.allow, which only `just biome` reads. No package's checks,
# tests, or site build do, so quest.toml's js tasks exclude them too.
LINT_LISTS = "js/common/*.allow"
# Packages whose dist/ sh/js/install.py already materializes via root postinstall under
# .tmp/bun-install.lock (and invalidates via its fingerprint of js/libav and Nix inputs), so
# rebuilding them here would only repeat that work.
INSTALL_BUILT = frozenset({"@moq/libav"})
# The doc site, whose build also renders the API reference of the packages its reference workspace declares.
SITE = "moq-doc"
SITE_REFERENCE = "moq-doc-api"
# What else the site build reads: its pages and generators (under doc/, which holds SITE_REFERENCE),
# the drafts and skill it publishes, the Python reference, and the configuration, shared declarations and
# lockfiles they read.
SITE_INPUTS = (
    "doc",
    "drafts",
    "skills",
    "py",
    "js/common",
    "js/tsconfig.json",
    "package.json",
    "bun.lock",
    "pyproject.toml",
    "uv.lock",
    "patches",
    "flake.nix",
    "flake.lock",
)
# Where a local check builds the site, leaving doc/.vitepress/dist to full builds, which can be previewed
# or deployed.
LOCAL_SITE_OUTPUT = Path("node_modules/.cache/moq-doc-check")


def local_site(root, full=False):
    """How a local check in ROOT builds the site: on the server alone, rendering every page with its link,
    sidebar and TypeDoc checks, without the client bundle and search index that no local check reads."""
    return () if full else ("--mpa", "--outDir", str(root / LOCAL_SITE_OUTPUT))


# A string literal climbing out of its directory, like a test reading a shared corpus.
RELATIVE = re.compile(r"""["'`]((?:\.\./)+[^"'`$?\s]*)""")
# A `tsc` invocation that emits from a project, however the build script spells it.
TSC = re.compile(r"(?:^|[\s;&|])tsc\s+-[bp]\s")


def inputs(root, directory):
    """Paths outside a workspace that its sources name relative to themselves.

    These include path-algebra test strings that name nothing, which can only
    over-select, and inputs a diff deletes, whose readers must still run.
    """
    found = set()
    for folder, children, files in os.walk(root / directory):
        children[:] = [child for child in children if child not in ("node_modules", "dist")]
        for file in files:
            if not file.endswith(SOURCES):
                continue
            for literal in RELATIVE.findall((Path(folder) / file).read_text(encoding="utf-8", errors="replace")):
                path = os.path.relpath(os.path.normpath(os.path.join(folder, literal)), root)
                # Git, the comparisons below and the dispatcher's patterns all use `/`, on Windows too.
                path = PureWindowsPath(path).as_posix()
                # Skip paths in this workspace or its ancestors, outside the repository, and
                # installed packages (the lockfile covers them).
                if (
                    path in (".", "..")
                    or path.startswith("../")
                    or "node_modules" in path.split("/")
                    or path == directory
                    or path.startswith(directory + "/")
                    or directory.startswith(path + "/")
                ):
                    continue
                found.add(path)
    return found


def reads(path, target):
    """Whether a changed path is an input, lies under it, or is an extensionless import's file."""
    return path == target or path.startswith(target + "/") or os.path.splitext(path)[0] == target


def selection(root, paths, units=None):
    """Read ownership and dependency edges from the current workspace manifests.

    UNITS names the packages to run outright, as `quest test` passes the ones its
    cache missed after selecting dependents itself (quest.toml).
    """
    manifest = json.loads((root / "package.json").read_text(encoding="utf-8"))
    packages = {}
    for directory in manifest["workspaces"]:
        # This workspace uses literal directories, like common/deps.ts. Refuse a
        # new manifest shape rather than silently checking an incomplete graph.
        if re.search(r"[*?\[\]{}!]", directory):
            raise ValueError(f"unsupported workspace pattern: {directory}")
        package = json.loads((root / directory / "package.json").read_text(encoding="utf-8"))
        name = package["name"]
        if name in packages:
            raise ValueError(f"duplicate workspace name: {name}")
        packages[name] = {"directory": directory, "manifest": package, "inputs": inputs(root, directory)}

    selected = set()
    # A workspace's `bench/` is no export, so no dependent can import it: only its owner checks it.
    benched = set()
    fallback = paths is None
    for path in paths or []:
        if fnmatch.fnmatchcase(path, LINT_LISTS):
            continue
        owners = [
            (name, p["directory"])
            for name, p in packages.items()
            if path == p["directory"] or path.startswith(p["directory"] + "/")
        ]
        if not owners or any(path == shared or path.startswith(shared + "/") for shared in SHARED):
            fallback = True
            break
        name, directory = max(owners, key=lambda owner: len(owner[1]))
        (benched if path.startswith(directory + "/bench/") else selected).add(name)
        # Manifests miss a package reading another tree's files, so add those readers too.
        selected |= {name for name, package in packages.items() if any(reads(path, i) for i in package["inputs"])}

    if units is not None:
        if unknown := sorted(set(units) - set(packages)):
            raise ValueError(f"unknown workspace packages: {' '.join(unknown)}")
        selected = set(units)
        fallback = selected == set(packages)
    elif fallback:
        selected = set(packages)
    else:
        while True:
            dependents = {
                name
                for name, package in packages.items()
                if any(dep in selected for field in DEPENDENCIES for dep in package["manifest"].get(field, {}))
            }
            expanded = selected | dependents
            if expanded == selected:
                break
            selected = expanded
        selected |= benched

    return {
        "packages": {name: packages[name] for name in sorted(selected)},
        "workspaces": [p["directory"] for p in packages.values()],
        "directories": {name: p["directory"] for name, p in packages.items()},
        "manifests": {name: p["manifest"] for name, p in packages.items()},
        "inputs": sorted(set().union(*(p["inputs"] for p in packages.values()))),
        # Keep the complete reader map so unitized runs can classify inputs from unselected packages.
        "input_readers": {name: p["inputs"] for name, p in packages.items()},
        "all": fallback,
        # An explicit `--all`, unlike a shared input selecting every package, builds the full site.
        "full": paths is None and units is None,
        "units": units is not None,
    }


def node_loaded(manifest):
    """Whether a published package emits its JS with `tsc` rather than vite, so Node must load it as published."""
    build = manifest.get("scripts", {}).get("build", "")
    return not manifest.get("private") and bool(TSC.search(build)) and "vite build" not in build


def shard_count(files):
    """How many processes a package's test FILES split over.

    `quest test` runs each package as its own concurrent run. Keep the idle-host limit that leaves half the
    CPUs free, then scale it down with the one-minute load average before splitting a package. A loaded host
    therefore starts fewer Bun processes even before the cross-process admission pool is contended.
    """
    return min(files, test_capacity())


def test_capacity():
    """The maximum number of Bun test shards this checkout may run at once.

    The base of eight, or half the host CPUs on smaller machines, preserves the existing idle-host behavior.
    Once the host load exceeds one runnable task, reduce that budget in proportion to the remaining CPU
    capacity. The floor keeps a test runnable when the host is completely busy, while the file-lock pool
    below makes the same budget apply to every workspace.py process in this checkout.
    """
    cpus = max(1, os.cpu_count() or 1)
    base = max(1, min(8, worker_budget(), cpus // 2))
    try:
        load = max(0.0, os.getloadavg()[0])
    except (AttributeError, OSError):
        load = 0.0
    pressure = max(0.0, 1.0 - max(0.0, load - 1.0) / cpus)
    return max(1, min(base, math.floor(base * pressure)))


def worker_budget():
    """The shared per-checkout worker budget used by non-test Bun work."""
    cpus = max(1, os.cpu_count() or 1)
    value = os.environ.get("QUEST_WORKERS")
    if value:
        budget = int(value)
        if budget < 1:
            raise ValueError("QUEST_WORKERS must be a positive integer")
        return budget
    if os.environ.get("GITHUB_ACTIONS") == "true" or os.environ.get("CHECK_DEDICATED_HOST") == "1":
        return cpus
    return min(cpus, 8)


def closure(manifests, names, fields=("dependencies", "peerDependencies")):
    """The workspace packages these depend on through FIELDS, transitively: by default, the ones a
    consumer installs alongside them."""
    found = set()
    pending = list(names)
    while pending:
        manifest = manifests[pending.pop()]
        for field in fields:
            for dep in manifest.get(field, {}):
                if dep in manifests and dep not in found:
                    found.add(dep)
                    pending.append(dep)
    return found


def unmapped(root, paths, packages=None):
    """Existing inputs the dispatcher's static JS impact map misses, so changing one would skip its readers."""
    dispatch = (root / "sh/dispatch.d/js.sh").read_text(encoding="utf-8")
    patterns = dict(re.findall(r"^module (js|js_doc) '([^']*)'", dispatch, re.M))
    package_impact = re.compile(f"(?:{patterns['js']})")
    site_impact = re.compile(f"(?:{patterns.get('js_doc', patterns['js'])})")

    def impacts(path):
        if packages is None:
            return package_impact, site_impact
        readers = [name for name, targets in packages.items() if any(reads(path, target) for target in targets)]
        if readers and set(readers) <= {SITE, SITE_REFERENCE}:
            return package_impact, site_impact
        return (package_impact,)

    # A directory input matches through the files under it, and an import through its file.
    return [
        path
        for path in paths
        if any((root / c).exists() for c in (path, *(path + e for e in SOURCES)))
        and not any(
            impact.search(c) for impact in impacts(path) for c in (path, path + "/", *(path + e for e in SOURCES))
        )
    ]


def site_key(root, plan, built):
    """A digest of what the doc site build reads, naming each documented package built this run by its
    public declarations instead of its sources.

    The declarations carry every type and TSDoc comment the reference validates, so a source edit that
    keeps them changes only what it shows from sources alone, such as source-line links and parameter
    defaults, in gitignored output no check reads. An unbuilt package keeps its sources, as nothing
    refreshed its declarations.
    """
    directories = plan["directories"]
    documented = [
        directories[name]
        for name in plan["manifests"][SITE_REFERENCE].get("devDependencies", {})
        if name in directories
    ]
    declared = {directories[name] for name in built if directories[name] in documented}
    # The reference reads every workspace manifest to require that it declares each published package.
    manifests = [directory + "/package.json" for directory in plan["workspaces"]]
    listed = subprocess.run(
        [
            "git",
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            *SITE_INPUTS,
            *documented,
            *manifests,
            f":(exclude){LINT_LISTS}",
        ],
        cwd=root,
        stdout=subprocess.PIPE,
        check=True,
    ).stdout.decode()
    files = {path for path in listed.split("\0") if path and not any(path.startswith(d + "/src/") for d in declared)}
    digest = hashlib.sha256()
    published = []
    for directory in sorted(declared):
        dist = root / directory / "dist"
        if (dist / "package.json").is_file():
            published.append(str(dist))
        else:
            files |= {path.relative_to(root).as_posix() for path in dist.rglob("*.d.ts")}
    if published:
        digest.update(
            subprocess.run(
                ["bun", "doc/.vitepress/api/declarations.ts", *published], cwd=root, stdout=subprocess.PIPE, check=True
            ).stdout
        )
    for name in sorted(files):
        path = root / name
        digest.update(name.encode() + b"\0")
        digest.update(hashlib.sha256(path.read_bytes()).digest() if path.is_file() else b"absent")
    return digest.hexdigest()


@contextlib.contextmanager
def dist_lock(name=None, shared=False):
    """Lock one package's dist, or the whole tree for an external command."""
    (ROOT / ".tmp").mkdir(exist_ok=True)
    if name is None:
        path = ROOT / ".tmp/js-dist.lock"
    else:
        digest = hashlib.sha256(name.encode()).hexdigest()[:16]
        path = ROOT / f".tmp/js-dist-{digest}.lock"
    with path.open("ab") as lock:
        # Native Windows supports sequential recipes; Unix coordinates parallel runs.
        if os.name != "nt":
            import fcntl

            mode = fcntl.LOCK_SH if shared else fcntl.LOCK_EX
            try:
                fcntl.flock(lock, mode | fcntl.LOCK_NB)
            except BlockingIOError:
                print(f"js: waiting for {name or 'the'} dist/ lock", flush=True)
                fcntl.flock(lock, mode)
        yield


@contextlib.contextmanager
def dist_locks(names, shared=True, exclusive=()):
    """Hold package dist locks in a stable order to avoid lock inversions."""
    with contextlib.ExitStack() as stack:
        stack.enter_context(dist_lock(None, shared=True))
        exclusive = set(exclusive)
        for name in sorted(set(names)):
            stack.enter_context(dist_lock(name, shared=shared and name not in exclusive))
        yield


@contextlib.contextmanager
def site_lock():
    """Serialize site builds that share VitePress and generated API output."""
    (ROOT / ".tmp").mkdir(exist_ok=True)
    with (ROOT / ".tmp/js-doc.lock").open("ab") as lock:
        if os.name != "nt":
            import fcntl

            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                print("js: waiting for another run's doc build", flush=True)
                fcntl.flock(lock, fcntl.LOCK_EX)
        yield


class SlotPool:
    """Admit this process's test shards to the checkout's shared Bun test slots.

    Tests run in separate `workspace.py` processes, so a semaphore cannot bound their shards together. Each
    slot is a file lock instead, which the kernel releases if its process dies. One thread per slot waits for
    that lock and serves a queue shared by every shard, so the first slot to free admits the oldest shard and
    the open descriptors stay within `test_capacity`, however many shards wait. macOS allows only 256.
    """

    def __init__(self):
        self.lock = threading.Lock()
        self.pending = collections.deque()
        self.serving = set()

    def request(self):
        """Queue for a slot. The future resolves to an event that gives the slot back once set."""
        request = Future()
        with self.lock:
            self._start()
            self.pending.append(request)
        return request

    def _start(self):
        """Serve every slot within the current capacity. The caller holds `lock`."""
        for index in range(test_capacity()):
            if index not in self.serving:
                threading.Thread(target=self._serve, args=(index,), daemon=True).start()
                self.serving.add(index)

    def _serve(self, index):
        import fcntl

        handle = None
        try:
            directory = ROOT / ".tmp"
            directory.mkdir(exist_ok=True)
            handle = (directory / f"js-test-{index}.lock").open("a+b")
            while True:
                fcntl.flock(handle, fcntl.LOCK_EX)
                with self.lock:
                    if self.pending:
                        # Load may have fallen since the last request, so more slots may be usable.
                        self._start()
                    if not self.pending or index >= test_capacity():
                        # Close under `lock`, so a replacement never holds a second descriptor for this slot.
                        handle.close()
                        self.serving.discard(index)
                        return
                    request = self.pending.popleft()
                released = threading.Event()
                request.set_result(released)
                released.wait()
                fcntl.flock(handle, fcntl.LOCK_UN)
        except Exception as error:
            # A slot that cannot be locked fails the run instead of leaving its shards waiting.
            with self.lock:
                if handle is not None:
                    handle.close()
                self.serving.discard(index)
                failed = list(self.pending)
                self.pending.clear()
            for request in failed:
                request.set_exception(error)


TEST_SLOTS = SlotPool()


@contextlib.contextmanager
def test_slot():
    """Hold one checkout-wide Bun test slot until the child process exits."""
    if os.name == "nt":
        # Native Windows runs the recipes sequentially, and has no flock equivalent in the standard
        # library. Keep the load-aware per-process shard count without pretending to share this pool.
        yield
        return
    released = TEST_SLOTS.request().result()
    try:
        yield
    finally:
        released.set()


def run(action, plan):
    packages = plan["packages"]
    if not packages:
        print("js: no packages affected; skipping.")
        return
    print("js: selecting " + " ".join(packages), flush=True)
    os.chdir(ROOT)

    def command(*args, cwd=ROOT):
        subprocess.run(args, cwd=cwd, check=True)

    # Package scripts run side by side, at most one per CPU across every phase: a workspace
    # dependency resolves to its sources, so no build in this run reads a dist/ another one writes
    # (dist_lock covers concurrent runs), and more at once would only queue on the CPUs and
    # stretch the tests' wall-clock deadlines.
    slots = threading.BoundedSemaphore(worker_budget())
    printing = threading.Lock()

    def script(verb, name, args=()):
        admission = test_slot() if verb == "test" else contextlib.nullcontext()
        with admission, slots:
            started = time.monotonic()
            with subprocess.Popen(
                ["bun", "run", verb, *args],
                cwd=ROOT / plan["directories"][name],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
            ) as process:
                # Each line prints as it arrives, prefixed by its script, so a hung one shows how far it got.
                for line in process.stdout:
                    with printing:
                        print(f"{name}:{verb} | {line.decode(errors='replace').rstrip()}", flush=True)
        status = "done" if process.returncode == 0 else f"failed with exit code {process.returncode}"
        with printing:
            print(f"{name}:{verb} | {status} in {time.monotonic() - started:.2f}s", flush=True)
        return process.returncode == 0

    def test_script(name):
        """Run a large Bun test script in deterministic file shards."""
        manifest = plan["manifests"][name]
        command = shlex.split(manifest.get("scripts", {}).get("test", ""))
        directory = ROOT / plan["directories"][name]
        # Bun reads a path without `./` as a substring filter, which could match another shard's file.
        files = sorted(f"./{path.relative_to(directory).as_posix()}" for path in directory.rglob("*.test.ts"))
        if len(files) < 16 or command[:2] != ["bun", "test"]:
            return script("test", name)
        workers = shard_count(len(files))
        shards = [files[index::workers] for index in range(workers)]

        def run_shard(index, shard):
            with test_slot(), slots:
                started = time.monotonic()
                args = [*command, *shard]
                with subprocess.Popen(
                    args,
                    cwd=directory,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                ) as process:
                    for line in process.stdout:
                        with printing:
                            print(
                                f"{name}:test[{index + 1}/{workers}] | {line.decode(errors='replace').rstrip()}",
                                flush=True,
                            )
                status = "done" if process.returncode == 0 else f"failed with exit code {process.returncode}"
                with printing:
                    print(
                        f"{name}:test[{index + 1}/{workers}] | {status} in {time.monotonic() - started:.2f}s",
                        flush=True,
                    )
                return process.returncode == 0

        with ThreadPoolExecutor(max_workers=workers) as pool:
            futures = [pool.submit(run_shard, index, shard) for index, shard in enumerate(shards)]
            return all(future.result() for future in as_completed(futures))

    def scripts(
        verb,
        names=packages,
        report=None,
        raise_failed=True,
        dispatch_record=None,
        dispatch_finished=None,
        dispatch_finished_lock=None,
    ):
        names = [
            name
            for name in names
            if verb in plan["manifests"][name].get("scripts", {}) and not (verb == "build" and name in INSTALL_BUILT)
        ]

        def invoke(name):
            if verb != "build":
                return script(verb, name), False
            with dist_locks((name,), shared=False):
                if dispatch_record:
                    with dispatch_finished_lock:
                        if dispatch_record.is_file():
                            dispatch_finished.update(dispatch_record.read_text(encoding="utf-8").splitlines())
                        if name in dispatch_finished:
                            return True, True
                ok = script(verb, name)
                if ok and report:
                    report(name)
                    return True, True
                return ok, False

        with ThreadPoolExecutor(max_workers=max(1, len(names))) as pool:
            if verb == "test":
                pending = {pool.submit(test_script, name): name for name in names}
            else:
                pending = {pool.submit(invoke, name): name for name in names}
            failed = []
            for future in as_completed(pending):
                name = pending[future]
                result = future.result()
                reported = False
                if isinstance(result, tuple):
                    result, reported = result
                if not result:
                    failed.append(name)
                elif report and not reported:
                    report(name)
        if failed and raise_failed:
            raise RuntimeError(f"js: {verb} failed in {' '.join(sorted(failed))}")
        return failed

    # Only the local dispatcher creates this marker in its private TMPDIR.
    dispatch = None
    scratch = os.environ.get("TMPDIR")
    if action == "check" and scratch and os.environ.get("GITHUB_ACTIONS") != "true":
        marker = Path(scratch) / "moq-js-built"
        if marker.is_file():
            dispatch = marker

    def build(names, *checks, extra=()):
        # One renderer shares TypeScript's parsed library. A report reads its package's dist/ and the
        # declarations its published workspace dependencies emitted in this run, building the unselected
        # ones alongside, so it starts once those builds finish. EXTRA builds more unselected packages.
        manifests = plan["manifests"]
        published = {name for name, p in packages.items() if "release" in p["manifest"].get("scripts", {})}
        reads = ("dependencies", "peerDependencies", "optionalDependencies")
        extra = sorted((set(extra) | closure(manifests, published, reads)) - set(names) - INSTALL_BUILT)
        # Include unselected dependencies here, but keep them out of the site cache key.
        record = dispatch.with_name("moq-js-success") if dispatch else None
        finished = set(record.read_text(encoding="utf-8").splitlines()) if record and record.is_file() else set()
        finished_lock = threading.Lock()

        def success(name):
            with finished_lock:
                finished.add(name)
                if record:
                    with record.open("a", encoding="utf-8") as output:
                        print(name, file=output)

        remaining = [name for name in [*names, *extra] if name not in finished]
        if not published:
            scripts(
                "build",
                remaining,
                success,
                dispatch_record=record,
                dispatch_finished=finished,
                dispatch_finished_lock=finished_lock,
            )
            parallel(*checks)
            return
        building = {
            name
            for name in [*names, *extra]
            if "build" in manifests[name].get("scripts", {}) and name not in INSTALL_BUILT
        }
        waits = {name: closure(manifests, [name], reads) & building for name in published}
        declared = {name for name in building if "release" in manifests[name].get("scripts", {})}
        failed = scripts(
            "build",
            remaining,
            success,
            raise_failed=False,
            dispatch_record=record,
            dispatch_finished=finished,
            dispatch_finished_lock=finished_lock,
        )
        # API reports read every published package's dist/ and its built
        # dependencies. Hold shared locks after all writers have finished so
        # independent package builds overlap without readers racing a writer.
        report_locks = declared | (set(published) & finished)
        args = ["bun", "js/common/api.ts", "check", "-"]
        with (
            dist_locks(report_locks, shared=True),
            subprocess.Popen(args, stdin=subprocess.PIPE, text=True) as renderer,
        ):

            def send(name):
                if renderer.stdin.closed:
                    return
                try:
                    renderer.stdin.write(json.dumps({"dir": packages[name]["directory"], "built": built(name)}) + "\n")
                    renderer.stdin.flush()
                except BrokenPipeError:
                    # Keep collecting build failures. Closing can retry the failed flush.
                    with contextlib.suppress(BrokenPipeError):
                        renderer.stdin.close()

            # Only the dependencies the report reads, so its cache key never depends on build order.
            def built(name):
                return sorted(plan["directories"][dep] for dep in waits[name] & declared)

            failed_set = set(failed)
            for name in sorted(published):
                if (name not in building or name in finished) and not (waits[name] & failed_set):
                    send(name)
            disconnected = renderer.stdin.closed
            renderer.stdin.close()
            parallel(*checks)
            report_status = renderer.wait()
            if disconnected:
                raise RuntimeError("js: API reporter exited before receiving every package")
        if failed:
            raise RuntimeError(f"js: build failed in {' '.join(sorted(failed))}")
        if report_status:
            raise subprocess.CalledProcessError(renderer.returncode, args)

    def parallel(*tasks):
        if len(tasks) <= 1:
            for task in tasks:
                task()
            return
        with ThreadPoolExecutor(max_workers=len(tasks)) as pool:
            futures = [pool.submit(task) for task in tasks]
            for future in futures:
                future.result()

    command("uv", "run", "--no-project", "python", str(ROOT / "sh/js/install.py"), "frozen")
    if action == "test":
        scripts("test")
        return
    if action == "build":
        build(packages)
        return

    missing = unmapped(ROOT, plan["inputs"], plan["input_readers"])
    if missing:
        raise RuntimeError(
            "add these cross-tree JS inputs to the js pattern in sh/dispatch.d/js.sh: " + " ".join(missing)
        )

    def check_import_meta_env():
        result = subprocess.run(
            [
                "grep",
                "-rn",
                "--include=*.ts",
                "--include=*.tsx",
                "--exclude-dir=node_modules",
                "--exclude-dir=dist",
                r"import\.meta\.env",
                "js",
            ]
        )
        if result.returncode != 1:
            raise RuntimeError("import.meta.env scan found a reference or failed")

    def check_harnesses():
        if plan["all"]:
            command("bun", "check", "--no-script", "-p", "test/tsconfig.json")
        else:
            # Unowned harnesses have no manifest dependency edges, so keep checking
            # them. Exclude only workspace harnesses outside this selection.
            selected_dirs = {p["directory"] for p in packages.values()}
            excluded = [
                str(ROOT / directory)
                for directory in plan["workspaces"]
                if directory.startswith("test/") and directory not in selected_dirs
            ]
            harness = json.loads((ROOT / "test/tsconfig.json").read_text(encoding="utf-8"))
            descriptor, name = tempfile.mkstemp(suffix=".local.json", dir=ROOT / "test")
            try:
                with os.fdopen(descriptor, "w", encoding="utf-8") as config:
                    json.dump({"extends": "./tsconfig.json", "exclude": harness.get("exclude", []) + excluded}, config)
                command("bun", "check", "--no-script", "-p", name)
            finally:
                Path(name).unlink()

    def static_checks():
        """Run repository-wide checks once per dispatch, outside package units."""
        parallel(
            lambda: command("python3", "sh/rs/stats-docs.py"),
            lambda: command("python3", "sh/protocol-registry.py"),
            check_import_meta_env,
            lambda: command("python3", "sh/js/playwright.py"),
            lambda: command("bun", "js/common/deps.ts"),
            check_harnesses,
        )

    if action == "static":
        static_checks()
        return
    if not plan["units"]:
        static_checks()

    built = [
        name
        for name, package in packages.items()
        if name != SITE and "build" in package["manifest"].get("scripts", {}) and name not in INSTALL_BUILT
    ]

    def site():
        with site_lock():
            if dispatch:
                if SITE in packages:
                    built.extend(dispatch.read_text(encoding="utf-8").splitlines())
                else:
                    with dispatch.open("a", encoding="utf-8") as output:
                        output.writelines(f"{name}\n" for name in built)
            if SITE not in packages or "build" not in packages[SITE]["manifest"].get("scripts", {}):
                return
            full = plan["full"] or os.environ.get("MOQ_DOC_FULL_BUILD") == "1"
            mode = "full" if full else "mpa"

            def inputs_key():
                # It reads the built declarations, which another run's build may be replacing.
                with dist_locks(set(built) | {SITE}, shared=True):
                    return site_key(ROOT, plan, built) + mode

            key = inputs_key()
            stamp = ROOT / f"node_modules/.cache/moq-doc-site-{mode}"
            if stamp.exists() and stamp.read_text(encoding="utf-8") == key:
                print(f"js: {SITE} {mode} build inputs unchanged since its last build; skipping it", flush=True)
                return
            stamp.unlink(missing_ok=True)
            # A server-only build never empties its output, so a previous build's stale pages would reach
            # output checks such as the fragment check.
            if (ROOT / LOCAL_SITE_OUTPUT).exists():
                shutil.rmtree(ROOT / LOCAL_SITE_OUTPUT)
            with dist_locks(set(built) | {SITE}, exclusive=(SITE,)):
                if not script("build", SITE, local_site(ROOT, full)):
                    raise RuntimeError(f"js: build failed in {SITE}")
            # Record the pass only when nothing it read changed while it ran, since the render holds no
            # dist lock.
            if inputs_key() == key:
                stamp.parent.mkdir(parents=True, exist_ok=True)
                stamp.write_text(key, encoding="utf-8")

    # Node rejects an extensionless relative import that Bun and bundlers accept, and plain `tsc`
    # rewrites only those ending in `.ts`, so check_dist loads every published `tsc` build under Node.
    loaded = [name for name, package in packages.items() if node_loaded(package["manifest"])]
    # It loads each workspace dependency from its dist, so the unselected ones build with the rest.
    missing = sorted(closure(plan["manifests"], loaded) - set(packages) - INSTALL_BUILT)

    def check_dist():
        with dist_locks(set(packages) | set(missing), shared=True):
            if loaded:
                command("node", "sh/js/dist-imports.test.mjs", *(packages[name]["directory"] for name in loaded))
            if "@moq/clock" in packages:
                command("bun", "sh/js/clock-copies.mjs")
            for name in ("@moq/watch", "@moq/publish"):
                if name in packages:
                    path = "./" + packages[name]["directory"] + "/dist/index.js"
                    command("bun", "-e", f"await import({json.dumps(path)})")
            for name, package in packages.items():
                manifest = package["manifest"]
                license = manifest.get("license", "")
                if (
                    manifest.get("private")
                    or not isinstance(license, str)
                    or not (
                        re.search(r"(?:^|[^A-Za-z0-9])MIT(?:[^A-Za-z0-9]|$)", license)
                        and re.search(r"(?:^|[^A-Za-z0-9])Apache-2\.0(?:[^A-Za-z0-9]|$)", license)
                    )
                ):
                    continue
                dist = ROOT / package["directory"] / "dist"
                missing_notices = [
                    notice for notice in ("LICENSE-APACHE", "LICENSE-MIT") if not (dist / notice).is_file()
                ]
                if missing_notices:
                    raise RuntimeError(f"{name}: dist is missing {', '.join(missing_notices)}")

    # Package typechecks read no dist/, so they overlap the builds and the checks
    # of their output.
    parallel(
        lambda: scripts("check"),
        lambda: (build(built, check_dist, extra=missing), site()),
    )


def launch(command):
    """Hand this process over to COMMAND."""
    if os.name == "nt":
        # exec there starts a new process and exits 0 at once, hiding a failure. Resolve the program on
        # PATH, since Windows otherwise tries its own directories first, which hold WSL's bash.
        sys.exit(subprocess.run([shutil.which(command[0]) or command[0], *command[1:]]).returncode)
    os.execvp(command[0], command)


def main():
    """usage: workspace.py check|test|build|plan CHANGED|--all|--units NAME... | locked COMMAND..."""
    # Package scripts print Unicode, which a Windows pipe's locale encoding refuses.
    sys.stdout.reconfigure(encoding="utf-8")
    if sys.argv[1:2] == ["locked"]:
        # A command reading dist/ outside this script must not see a build half done.
        with dist_lock():
            sys.exit(subprocess.run(sys.argv[2:]).returncode)
    action, source, *names = sys.argv[1:]
    if action not in ("check", "test", "build", "plan", "static"):
        raise ValueError(f"unsupported action: {action}")
    if names and source != "--units":
        raise ValueError(main.__doc__)
    if source == "--units":
        plan = selection(ROOT, None, units=names)
    else:
        plan = selection(ROOT, None if source == "--all" else Path(source).read_text(encoding="utf-8").splitlines())
    if action == "plan":
        print(json.dumps(plan, default=sorted))
    else:
        if (
            plan["packages"]
            and os.environ.get("GITHUB_ACTIONS") != "true"
            and os.environ.get("LOCAL_SUPERVISED") != "1"
        ):
            launch(
                [
                    "bash",
                    (ROOT / "sh/local.sh").as_posix(),
                    sys.executable,
                    str(Path(__file__).resolve()),
                    *sys.argv[1:],
                ]
            )
        started = time.monotonic()
        run(action, plan)
        print(f"js: {action} finished in {time.monotonic() - started:.2f}s", flush=True)


if __name__ == "__main__":
    main()
