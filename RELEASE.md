# Releases

`main` is the trunk; `release` is what ships, and release-plz and every branch-triggered publish run only there.

After the `0.22.0` cut, which still waits on every break planned for it, each release cycle runs in two phases by kind of change, recorded as `phase` in `version.json`: `additive` work first, then `breaking` changes (API and wire together).
An API break is what a published consumer adapts to when it rebuilds: the public Rust, JS, or bindings API, a raised minimum runtime or toolchain (`requires-python`, `rust-version`, `engines`), CLI flags, config keys, and environment variables.
A wire change is what a deployed peer adapts to without rebuilding: a frozen wire version, the hang catalog JSON, or a stored or exported container format.
The maintainer opens the next phase with a PR that changes `phase`. After the `0.22.0` cut, and after the breaking cut that ends each cycle, a PR on `main` sets it to `additive` once the cut has merged into `release` and every package it bumps is published (crates.io, npm, and the `libmoq-v*`/`moq-ffi-v*` GitHub releases): the cut PR itself carries breaks, so its API diff must only report, and the API diff's baselines are those published versions, so an earlier reset fails Weekly release's `--deny` on every break the cut shipped.
`main` can be cut on demand in the additive phase; in the breaking phase it is cut only once its API and wire changes are final, so breaking work comes last and stays short.
While `phase` is `additive`, `main`'s merge queue runs `just api-diff --deny --changed=BASE` on each group, diffing only the published surfaces its diff can change, so a break is refused before it lands; Weekly release runs the whole `just api-diff --deny` on `main` and the cut PR's API diff denies too, so a break the scoping misses is reverted, or the maintainer opens the breaking phase.

For the next breaking-phase audit, `just api-diff --since-minor` writes additions and breaks since the last breaking cut to `target/api-diff/report.md`.
It uses the versions at `moq-net-v<minor>.0` from `version.json` and the first published FFI releases in that minor. The Rust additions list covers public paths and members documented on the host.
Run it separately from `--deny` and `--changed=BASE`.

- Before queueing any PR into `release` (a release cut, a backport, or a `release-plz` patch), confirm that `main`'s `quest/0/` holds no quest (besides its `README.md`).
- Smoke clients call only the latest published APIs. A release cut updates `test/smoke/clients` to the APIs being published, then verifies the affected smoke lanes.
- A release is cut by hand: a PR merging `main` into `release`, with a merge commit. After the pre-cut merge of `release` into `main`, run `just version 0.22.0` on `main` for the first shared cut, or the next shared minor for a later breaking cut, plus `just version --group <group> <minor>` for each version group a member broke, then `just rs cargo-nix`. Commit the resulting versions and lockfiles before opening the cut PR. Run `just version` to check them.
- A breaking cut first writes, on `main`, each changed package's version-transition section in its `MIGRATE.md` (`## 0.3 -> 0.4`), the only `MIGRATE.md` edit `just check` allows (`sh/migrate.sh` accepts edits inside a version section `release` doesn't have yet, so fixes land until the cut ships it, and refuses edits to published ones), from the migration audit: the `!` subjects since the `release` merge base, each of those PRs' Impact section, the API diff, and a manual pass over what the API diff cannot see: the diff of the hand-written binding wrappers (`py/moq-rs`, `kt/moq`, `go/wrapper`, `swift`, `cpp/moq`) and of each binary's flags, env vars, config keys, NixOS options, and GStreamer properties.
- release-plz bumps only workspace crates (`dependencies_update = false`), so third-party `Cargo.lock` upgrades reach `release` only through a cut or a backport, such as for a security advisory.
- Before choosing the candidate SHA for an additive cut, run `just release-audit <sha>`, which runs `release-plz update` in a throwaway clone, and inspect every workspace crate's proposed bump against crates.io (the proposed changelogs are in `.tmp/release-audit.patch`). If reverted breaking (`!`) commits make it propose a minor bump, pin the affected crate to the current minor's next patch on `main` and write its changelog section there, omitting the reverted entries. Include that `main` commit in the candidate SHA. Do not change release-plz configuration for this one-off pinning.
- Suggest a `release` backport for any serious bug fix (crash, security, data loss, broken interop), whether found on `main` or reported against a release. Land it on `main` first, then port it onto `release` as a separate PR that keeps the published API, so it ships as a patch. A backport quest or PR names "the next release", never a version number, since the `release` bump can land first. From the next cut on, every PR into `release`, the cut included, lands through its merge queue as a merge commit, and the queue's build runs `just gate`, `just rs::no-async rs::net-fuzz rs::media-defaults`, and `just api-diff`. The API diff runs with `--deny` for a backport or release-plz PR, so it refuses one that changes the published API. Run all three locally before pushing a backport. The queue checks only Linux: run `just rs features` for a backport touching Cargo features or code behind a `cfg(feature)`, and dispatch `platform.yml` on its branch for one touching macOS or Windows code. Queue backports only once every package the last cut bumped is published, since the API diff's Rust and FFI baselines are the published releases. The cut, whose head is on `main`, gets `--deny` only while `phase` is `additive`; otherwise its diff only reports. Open it from a branch pinned at the candidate SHA (such as `cut/0.22.0`), not from `main`: each landing on `main` would move its head and drop it from the queue. Pin the cut to a `main` commit, never a cherry-pick: the queue's API diff treats a head that isn't on `main` as a backport and denies the cut's breaks. Before queueing it, read passing Nightly, Weekly release, TS, and Video runs at the candidate SHA (dispatch any that didn't run there). Weekly, Nightly signal, and Interop are signal only and never gate a cut. For Interop, read its newest run covering the candidate for context, not as a gate. Until the next cut merges `main` into it, `release` has neither recipe nor the queue workflow but keeps its own `check.yml` and `release-gate.yml`, so a backport relies on those `Check` and `Release gate` runs instead. The cut removes them and brings the queue workflows, so before queueing it, the `release` ruleset swaps those required checks for the merge queue and its `Merge queue / CI` context, and the cut is the first PR to land through it.
- A bench-only backport ports `main`'s benchmarks onto `release`, so `main`'s benchmarks compare against `release`: `BENCH_BASE=origin/release just gh nightly <group>` run locally pairs each Rust bench group, which together time every target the instruction counts leave out, and `just rs instructions compare origin/release` counts the deterministic single-threaded ones. It carries only benchmarks and their harness: bench targets, bench-only dev-dependencies, and `bench/`. It changes no shipped code, and it shims locally any API that `release` lacks, keeping each case's ID the same as on `main`. A case that measures code `release` doesn't have is left out, and the PR lists it. Merging one makes release-plz propose patch bumps for the crates it touches, though no shipped code changed.
- Hardware benchmarks are not required on every PR. The Instructions workflow counts kuic's deterministic benches nightly, Weekly times the rest, and a dedicated nightly kuic hardware series is planned; until that runner is active, pre-release runs provide kuic's hardware coverage. Before cutting any release whose diff from `release` falls within `rs/kuic/AGENTS.md`'s measurement scope (including kuic's dependencies), run `just bench-kuic compare --hardware --base origin/release` on the quiet measurement host. That comparison pairs only once `release` carries swole kuic benches: the first cut after `main`'s move from Criterion to swole lands the bench-only backport above first, since swole can't pair `release`'s Criterion benches. Full workspace (`just bench origin/release`) and relay (`just bench-relay origin/release`) baseline runs stay in the per-cycle performance audit.
- Before every cut, compare the candidate's relay instructions per delivered frame, user and kernel, with the last release: `BENCH_RELAY_CPUS=0-15 BENCH_GENERATOR_CPUS=16-31 nix develop --command just bench-profile instructions chat "2 16" tokio-workers origin/release`, then the same for `fanout`. Contention on shared locks costs only relays with several workers, which the single-threaded Instructions run cannot show. It needs a Linux host that exposes hardware counters, which many cloud VMs do not, and 16 relay CPUs disjoint from the generator's, performance cores on a hybrid CPU. Attach each `instructions-summary.json` to the cut PR. It is report-only: no threshold and no gate, so a rise is for the maintainer to weigh, never a failed check.
- Crates publish through crates.io trusted publishing, which cannot create a crate, and one crate without a trusted publisher stops the release partway. Before a release publishes a new crate, a maintainer publishes a `0.0.0` placeholder by hand with a short-lived `publish-new` token, then adds its trusted publisher (`moq-dev/moq`, `release-rs.yml`, environment `publish`). One OIDC token covers the whole publish and expires after 30 minutes, so `release-rs.yml` builds the tarballs before minting it: its `verify` job runs `just rs verify-packages`, one `cargo package` over every crate version crates.io lacks, on the commit release-plz publishes: a merged release PR's last commit, else the pushed one (only a single invocation resolves siblings that are all unpublished), and the publish then passes `--no-verify`. A failed verification publishes nothing. If the publish itself fails partway, rerun the failed job, which skips what already published. Each run then creates any `<crate>-v<version>` tag a published workspace version lacks, at the commit its package records, even after a failed publish; `just rs release-tags kuic@0.1.6` does the same for a version the workspace has moved past. Never name a version older than the newest tag of `moq-relay`, `moq-cli`, `moq-gst`, or `moq-ffi`: the workflows its tag triggers would move `:latest`, the Homebrew formula, or the latest Go wrapper back to it.
- After Rust or JS publication, **Release remeasure** checks the published pins, runs `just test wire-compat --remeasure` on `main` when they change, and updates one pin-update PR on the `release-remeasure` branch (a `release/` prefix collides with the `release` branch) for the merge queue. A later measurement replaces the pending PR head and requests landing again. Its body preserves each break’s failing cells after the run logs expire. Check that run and its PR before considering the release complete. Dispatch the workflow with its default dry-run input to verify current pins without writing a PR.
- Nothing merges `release` into `main` automatically. Before every cut, the maintainer merges `release` into `main` once, so trunk carries the published versions, CHANGELOGs, and any `release`-only commits. It lands as a merge commit with `--admin`, never squashed, so the cut starts from an advanced merge base.

A cut's kind follows what it carries since the last cut:

- An **additive** cut carries no break. It publishes patches: `just version` is not run, release-plz proposes Rust patches on `release`, and each changed JS package and binding wrapper takes a patch bump on `main` before the cut PR (Go derives its patch in CI; FFI packages follow their Rust crate). It runs the readiness checks: the release-to-main merge, the API diff (no break), `just test wire-compat`, package dry-runs, draft checks, all-language interop, the smoke clients, and the kuic hardware comparison when the cut falls within `rs/kuic/AGENTS.md`'s measurement scope.
- A **breaking** cut advances the shared minor with `just version`. During the breaking phase, the recurring advisor API audit (`audit-api.md`, reviewing additive changes since the last breaking cut for cleaner breaking shapes) files breaking redesign quests; besides the readiness checks, the cut itself needs the migration audit (its `MIGRATE.md` sections), the pre-cut delta API shape review (for APIs changed during the breaking phase), the feature and Cargo feature reviews of what changed since the last breaking cut, and finalizing any unpublished wire version. The `0.22.0` cut skipped the API shape, feature, and Cargo feature reviews (maintainer, 2026-12-05).

# Versions

Releases are cut separately; bump only when asked. Every published MoQ package
shares one minor across ecosystems. The first shared cut is `0.22.0`; every
later breaking cut advances the minor together, including unchanged
packages, and an additive cut publishes patches under the current minor. Patch
versions stay independent per package, including Rust: `.release-plz.toml`
sets no `version_group`, which republishes a group on every release once one
member has a dependency the others lack.

`kio`, `kio-macros`, `kixel-net`, `kongest`, `kuic`, `kuic-sock`, `qmux`, and npm `@moq/qmux` are
off the shared minor, since a generic crate's version should move with its own
changes, not with MoQ's API cuts; `@moq/signals` joins the shared minor.
Crates off the shared minor that ship as one library form a Rust group in
`version.json` (`groups.rust`) that shares its own minor, with independent
patches: `kuic`, `kuic-sock`, and `kongest` form `kuic`; `kio` and `kio-macros`
form `kio`. Group membership alone takes a crate off the shared minor, so
`exemptions` lists only crates in no group, and `just version` rejects a
grouped crate listed there too. When one member breaks,
set the whole group's next minor on `main` before the cut (`just version --group kuic 0.2.0`); `just version` rejects a group whose minors differ.
The target may equal the newest member's minor, which moves only the members behind it.
When several groups have drifted, repair them one `--group` run at a time, in any order: each run
still applies every other check and rolls back on any failure, except that another group's drift,
with its versions exactly as found, may remain (it is printed). Plain `just version` still rejects it until repaired.
moq-dev/kodecs publishes `kodecs-opus` on its own version line too. New experiments start at `0.0.x`.
A published library's normal or build dependency on an experimental package
in the same ecosystem promotes that package into the shared minor, including
optional and target-specific dependencies. Dev dependencies and binary-only
Rust dependents do not promote it. Unpublished/private packages are excluded.
Thus `moq-uring` joins through the relay library, while `moq-archive` stays
experimental through the binary-only CLI and a dev dependency.

`just version 0.22.0` sets eligible versions and their lock entries, the
workspace's and those of tracked projects outside it, without resolving
unrelated dependencies. It also advances Python and Kotlin
bindings requirements to the cut's minor while allowing independent patches.
Rust requirements are updated by
`release-plz set-version` with changelog updates off, so published history stays intact.
For both shared and `--group` cuts, `just version` adds a dated release heading
below each bumped crate's non-empty `## [Unreleased]` heading, with a compare
link when the changelog lists a previous version. It skips existing target headings.
The recipe records the shared minor, named exemptions, and groups in `version.json`,
which also holds the cycle's `phase` (see [Releases](#releases)); the check
accepts `null`, `additive`, or `breaking`, and `null` disables the phase's
API-diff enforcement.
`just version` checks it on every `just check` and `just ci`. Version groups are
always enforced; the shared minor is enforced only once the cut runs the recipe,
not while its minor is `null`. Once active,
the check rejects minor drift, unpromoted dependencies, stale exemptions, and
mismatched npm/Python lock entries, and stale bindings requirements.

The nonpublishing fixture in `sh/version.test.py` verifies that release-plz's
`update` engine, also used by `release-pr`, preserves a manually set unpublished
minor despite breaking commits. Local checks select it when the test, version
script, release-plz config, or dev shell changes. The merge queue runs it on
every check that touches the flake, a manifest, or the release-plz config, and
on any tooling change sh/gh/tooling-tests.py cannot narrow, so a release-plz
upgrade that breaks the cut fails before it lands.
No publish, tag, or release workflow runs as part of `just version`.

Each package's version lives in one place:

- **Rust**: release-plz owns crate versions and Rust dependency requirements.
- **JavaScript**: `js/*/package.json` packages with a `scripts.release` entry (skip private ones), plus the matching workspace version in `bun.lock`.
- **Python**: `py/moq-rs/pyproject.toml`, plus the matching `moq-rs` entry in the root `uv.lock`; `py/moq-ffi` follows the `moq-ffi-v*` tag and Rust crate. The published wrapper requires `moq-ffi ~=` the FFI version `release-py.yml` builds against, so its patch floor needs no hand edit.
- **Swift**: `swift/VERSION`. **Kotlin**: `moq.version` in `kt/gradle.properties`. Their FFI counterparts track the Rust crate.
- **Go**: `go/wrapper/VERSION` holds a human-owned `MAJOR.MINOR` line; CI derives the independent patch; the shared cut sets the minor. Leave the placeholder FFI version in `go.mod` alone.
- **C**: `c/moq/VERSION`, human-owned; a `c-v<version>` tag releases it.
- **C++**: `cpp/moq/VERSION`, human-owned; a `cpp-v<version>` tag releases it.
