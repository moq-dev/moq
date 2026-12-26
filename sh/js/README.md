# JavaScript checks

In GitHub Actions, `just check` and `just ci` pass the dispatcher’s JS-impacting paths to
`just js check-changed|test-changed`. In the dev shell they run `quest.toml`'s `js-check`,
`js-test`, and `js-doc` tasks instead: `quest test` selects packages the same way, skips each
one whose inputs match a recorded pass, and hands the rest to
`workspace.py check|test --units NAME...`. The selector reads the root Bun workspace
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
Biome is a separate selection: the dispatcher's `biome` module runs on changed
files locally and runs `just biome` over the whole repository in strict CI for
scripts, `tsconfig`, manifests, lockfiles, and `biome.jsonc`, since its type-aware
rules read across files. Data files (JSON, CSS, HTML, YAML) run on the changed
files. The shrinking lists it holds, `js/common/*.allow`, select neither a package
nor the whole-repository run. Biome's full HTML support counts Vue template reads
as uses; its HTML formatter stays opt-in.
Unrelated paths are filtered by the dispatcher first.
`just js check`, `just js test` and `just js build` explicitly select all packages.

Harness type-checking uses the shared test
configuration, excluding unselected workspace packages. Harnesses outside every
workspace remain checked because they have no dependency metadata; the all-package
fallback keeps the whole harness check. Shared dependency validation and environment scanning
continue to run. The `js/common` helpers' tests are the `@moq/common` package's own,
so they run when it is selected. The Playwright pin validator's fixture tests
(`sh/js/playwright.test.py`) run in the tooling suite, `just gh test`.
The CI setup query still uses the common module map, without requiring a JS toolchain before setup.

Every selected package's checks, builds and tests run at once: a workspace dependency
resolves to its sources, so no build reads a `dist/` another writes, and the suite is
admitted to the host once as a whole. Static checks overlap the builds. The unselected published
packages the selected ones depend on build alongside them, as do the runtime dependencies the Node
check loads, which it loads after every build finishes. One API reporter reads each published
package once it and its workspace dependencies have built, resolving each published dependency to the
declarations its build emitted, as a consumer installs them. A failed build leaves its dependents
unreported.

Scoped checks reuse content-addressed API and site entries in `node_modules/.cache/` on persistent
runners. The full gate uses a full SPA build, while scoped checks render the server-only MPA build.
Packaging reuses its import scan and publint result for identical files and tools
(`moq-package`). `js/common/api.ts` reuses a package's API reports while every file its
last render loaded is unchanged, keyed under `node_modules/.cache/moq-api/`. Those are its
dependencies' built declarations rather than their sources, so an internal edit re-renders no
dependent's report. The `moq-doc`
site build is skipped while its pages, drafts, Python reference, shared configuration, and
the documented packages are unchanged since its last local pass (`node_modules/.cache/moq-doc-site-mpa`
or `moq-doc-site-full`, keyed separately by build mode).
A documented package built in the same run counts by the declaration text reachable
from its published entrypoints, including TSDoc. An internal export alone can skip the site.
A rebuild reuses unchanged TypeDoc models and Sphinx HTML under `node_modules/.cache/moq-models`
and `node_modules/.cache/moq-sphinx`. The changed packages convert on one shared parse and skip
TypeDoc's TypeScript 6 compiler diagnostics; each selected package's `check` script type-checks the
same sources with `bun check` (TypeScript 7), which is the diagnostics path in every environment.
Scoped checks render the site on the server alone (`vitepress build --mpa`): every page, with its
dead-link, sidebar-link and TypeDoc warning checks, but without the client bundle and
search index, into `node_modules/.cache/moq-doc-check` rather than the previewable `doc/.vitepress/dist`.
`--all`, `just gate`, or `MOQ_DOC_FULL_BUILD=1` builds the whole site after the packages. Run `python3 bench/js-loop.py` to time
implementation, internal declaration and public TSDoc edits, and a clean build.

The root devShell supplies Chromium and exports its Playwright version. Checks
require every npm `playwright` dependency outside `test/smoke` to pin that exact
version. A root `flake.nix` or `flake.lock` change selects JS checks too, unless it moves only inputs a narrower module names (`flake=` in `sh/dispatch.sh`, such as `quest`): when
nixpkgs moves Playwright, update the reported manifests and regenerate `bun.lock`
with `uv run --no-project python sh/js/install.py update` in the new shell. Smoke has its own flake and freshness check.

Run `python3 sh/js/workspace.test.py` for graph and execution regressions. The same
suite runs in `just gh test` whenever a JS tooling input changes. To inspect work without executing it, pass
a file containing relevant paths, one per line, to
`python3 sh/js/workspace.py plan LISTFILE`, or pass `--all`.

All root workspace installers use `uv run --no-project python sh/js/install.py frozen` for checks
and tests, or `update` when lockfile changes are allowed. Both reuse an unchanged
installation under one checkout lock, including libav output. Separate Worker,
smoke-client, and disposable baseline workspaces keep their own installs.

The concurrency guarantee applies to unchanged dependency inputs. Stop active
consumers before changing dependencies or postinstall inputs. Unix installers share an OS lock. Native Windows runs one recipe at a time,
matching its existing development support; uv supplies Python on both setup paths.
