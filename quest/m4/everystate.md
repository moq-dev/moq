# [M] The tla recipes check every model with everystate instead of TLC

## Goal

`just test tla` and Nightly's `tla` job check every TLA+ config under
`rs/**/verify/` and `js/**/verify/` with
[everystate](https://github.com/mattzcarey/everystate), a native TLA+ checker,
and the repository no longer fetches Java, TLC, or the Community Modules jar.
The PR shows everystate matches TLC on every config before TLC is removed.
Non-goal: porting or retiring models. The Rust models still retire to `kla`
under [formal-invariants](/quest/m3/formal-invariants/README.md), and the JS
models retire to a TypeScript BFS checker under [js-verify-bfs](/quest/m3/js-verify-bfs.md)
(decided 2026-12-04); this quest scopes only whatever `.tla` configs remain
when it lands (and is dropped if none remain).

## Plan

Decided 2026-12-02 (maintainer, `/quest-plan` on mattzcarey/everystate#20):

- Scope: ✅ every remaining `.tla` config, Rust and JS (rejected: JS models
  only, which would leave the Rust ones on TLC until `kla` retires them; not
  tracking the switch). On moq's warm liveness models, everystate 0.4.5 ran
  5–11x faster than TLC, but it used 11–13 GB of memory where TLC used 2.4 GB
  ([comment on #20](https://github.com/mattzcarey/everystate/issues/20)).
- Cutover: ✅ match once, then drop TLC. The PR runs both checkers on every
  config and records that they agree, then deletes TLC (rejected: Nightly
  runs both and fails on disagreement, which keeps Java and doubles the job;
  everystate locally with TLC authoritative in Nightly, which keeps two
  toolchains). Agreement means the same verdict and the same broken rule. A
  passing exhaustive config must also reach TLC's distinct-state count.
- Simulate configs: ✅ `rs/moq-net/verify/failover/Mesh.cfg` and
  `resume/SkipThree.cfg` move to `everystate -simulate` (rejected: keep them
  on TLC, which keeps Java for two configs). Neither pins `-seed`, and both
  stay unseeded, so Nightly samples new behaviours every night (`sh/tla.sh`
  caches a seeded run). Random choices differ between the two checkers, so
  agreement here means both pass, or both break the same rule.
- Memory bar: ✅ start once #20 closes in a release (rejected: also require
  every config to stay within TLC's 4 GB at 4 workers). The PR records each
  config's peak RSS. A config that doesn't fit Nightly's runners fails that
  job loudly, so it still gets fixed instead of skipped.
- Longer liveness counterexamples: ✅ don't block on them. On `Pick.cfg`,
  everystate's lasso has 361 states where TLC's has 39. Upstream already
  tracks this in
  [mattzcarey/everystate#63](https://github.com/mattzcarey/everystate/issues/63).

Agent: this reverses part of the deleted `m0/tla-native-recheck` quest
(removed in [moq-dev/moq#8669](https://github.com/moq-dev/moq/pull/8669)).
That quest planned for Nightly to run both engines; the newer cutover decision
above replaces that. Its other bars still apply: agreement on every exhaustive
config, and a trace that prints each step's action in TLC's format, which the
`verify-*` skills' replay steps read. everystate prints traces in TLC 1.8.0's
format, with action names.

- Package everystate from a pinned flake input, building the released crate
  from source in the Nix sandbox. It isn't in nixpkgs, and the npm and
  Homebrew installs are prebuilt binaries. `sh/tlc.py` resolves it the way it
  resolves TLC today. Rename it to fit (for example `sh/check.py`), and drop
  its JVM, heap, metadir, and Community Modules handling where everystate
  doesn't need it. Before removing the lowest-priority, 4-worker policy,
  check whether everystate's runs still need it to share the host.
- `--identity` (the `TLA_CACHE` key in `sh/tla.sh`) becomes the everystate
  store path, so changing the pin invalidates every marker.
- Update everything that names the script or TLC. That covers the toolchain
  hash in `sh/tla.sh` (`cat sh/tla.sh sh/tlc.py`), `sh/tla.test.py`,
  `sh/tlc.test.py`, and the `tla` recipes in `rs/justfile` and `js/justfile`.
  It also covers the `tla` job in `.github/workflows/nightly.yml` (its cache
  key's `hashFiles` and its comments) and the `.claude/skills/verify-*`
  skills.
- Nightly's `tla` legs fetch everystate from the repository's Nix cache
  rather than compiling it per leg, since several legs already run close to
  the job's timeout.
- Run each comparison through `quest gate`, one checker at a time. Set a
  memory cap (`prlimit --as`) so a run can't take the host's memory.

Public API: none. Wire: none.

## Waiting

- mattzcarey/everystate: a release fixes liveness memory
  ([#20](https://github.com/mattzcarey/everystate/issues/20)). Check that #20
  is closed and that a release is tagged after the fix:
  `gh issue view 20 -R mattzcarey/everystate --json state` and
  `gh release list -R mattzcarey/everystate -L 1`.

## Related

- [Prove core implicit invariants and retire Rust TLA+ models](/quest/m3/formal-invariants/README.md) - shrinks the Rust config set this quest moves
- [moq's model checks run on kla](/quest/m3/formal-invariants/kla.md) - the Rust checker replacing the Rust TLA+ models
- [mattzcarey/everystate#63](https://github.com/mattzcarey/everystate/issues/63) - longer liveness counterexamples than TLC (not blocking)
