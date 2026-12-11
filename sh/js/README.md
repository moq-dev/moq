# JavaScript checks

`just check` and `just ci` pass the dispatcher’s JS-impacting paths to
`just js check-changed|test-changed`. The selector reads the root Bun workspace
list and each package manifest, then selects changed packages and their
transitive dependents across runtime, development, peer and optional dependencies.
Only scripts declared by a selected package run; harnesses without scripts still
get the shared type-check. Deleted files still belong to their package directory. Package names and edges
are never maintained separately from these manifests.

Sources can also read another tree's files, like `@moq/hang` grading itself against
the `doc/concept/audio-jitter/` corpus. The selector scans each workspace for string
literals that climb out of it (`../`), and a change to or under such a path, even a
deletion, also selects its readers. A check fails when an existing input is missing
from the dispatcher's static JS pattern, which would otherwise never run the readers.

An input outside every current workspace selects all packages, including shared
inputs such as `js/justfile`, `test/tsconfig.json`, `drafts/`, Rust's shared JSON
vectors, and the root manifest and lockfile. So does `js/common/`: it is the
`@moq/common` workspace, but every package runs its build scripts by path.
Biome is not part of this selection: the dispatcher's `biome` module runs
`just biome` over the whole repository on every diff. Biome's full HTML support
counts Vue template reads as uses; its HTML formatter stays opt-in.
Unrelated paths are filtered by the dispatcher first.
`just js check`, `just js test` and `just js build` explicitly select all packages.

Harness type-checking uses the shared test
configuration, excluding unselected workspace packages. Harnesses outside every
workspace remain checked because they have no dependency metadata; the all-package
fallback keeps the whole harness check. Shared dependency validation and environment scanning
continue to run. The `js/common` helpers' tests are the `@moq/common` package's own,
so they run when it is selected, and the selector's own tooling tests run with every package.
The CI setup query still uses the common module map, without requiring a JS toolchain before setup.

Every selected package's checks and builds run side by side, at most one per CPU: a
workspace dependency resolves to its sources, so no build reads a `dist/` another writes,
and the suite is admitted to the host once as a whole. Package tests run the same way in CI,
but one suite at a time locally until
[js-release-test-spawns](/quest/0.22.x/test-flakes-6/js-release-test-spawns.md) lands. Static checks overlap the builds; the API reports
and Node load checks follow them.

Two local caches skip work whose inputs are unchanged; the merge gate (`GITHUB_ACTIONS`)
always runs both. `js/common/api.ts` reuses a package's API reports while every file its
last render loaded is unchanged, keyed under `node_modules/.cache/moq-api/`. The `moq-doc`
site build is skipped while its pages, drafts, Python reference, shared configuration, and
the documented packages are unchanged since its last local pass (`node_modules/.cache/moq-doc-site`).
A documented package built in the same run counts by its emitted declarations instead of its
sources, since they carry every type and comment the reference renders: an edit that keeps
them only moves the reference's source-line links. `python3 bench/js-loop.py` times the loop
after a `@moq/net` edit that keeps or changes its declarations, and from a clean build.

The root devShell supplies Chromium and exports its Playwright version. Checks
require every npm `playwright` dependency outside `test/smoke` to pin that exact
version. A root `flake.nix` or `flake.lock` change selects JS checks too: when
nixpkgs moves Playwright, update the reported manifests and regenerate `bun.lock`
with `uv run --no-project python sh/js/install.py update` in the new shell. Smoke has its own flake and freshness check.

Run `python3 sh/js/workspace.test.py` for graph and execution regressions. The same
suite runs in `just gh test` on every check. To inspect work without executing it, pass
a file containing relevant paths, one per line, to
`python3 sh/js/workspace.py plan LISTFILE`, or pass `--all`.

All root workspace installers use `uv run --no-project python sh/js/install.py frozen` for checks
and tests, or `update` when lockfile changes are allowed. Both reuse an unchanged
installation under one checkout lock, including libav output. Separate Worker,
smoke-client, and disposable baseline workspaces keep their own installs.

The concurrency guarantee applies to unchanged dependency inputs. Stop active
consumers before changing dependencies or postinstall inputs. Unix installers share an OS lock. Native Windows runs one recipe at a time,
matching its existing development support; uv supplies Python on both setup paths.
