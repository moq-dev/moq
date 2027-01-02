Using MoQ in your own project? Follow `skills/moq/SKILL.md`; the rest is for contributors.

# Context

Start with [doc/setup/repository.md](doc/setup/repository.md), check [VISION.md](VISION.md) for direction, and trust this checkout's source over published references.

# Required

- A reused broadcast, track, group, or frame identity keeps its published content, immutable metadata, and final end identical. Unfinished streams append only under new group or frame keys. New content gets a new identity. A violating publisher harms only its broadcast. Spend no cycles detecting or healing it. Only guarantee it never panics, costs unbounded work, or affects other broadcasts.
- A cache serves declared `max_age` hits and reuses held content. It never invents content, skips, or ends, and resolves `Time`, `Oldest`, or `Live` locally only at a proven boundary (a `Prev` link, a finished group's `GROUP_END` span, `SUBSCRIBE_DROP(Permanent)`, or upstream `SUBSCRIBE_OK`). Otherwise ask upstream and wait.
- Treat errors as opaque failures. Never branch on error variants for protocol or recovery control flow; pure edge HTTP, FFI, or wire mapping is fine.
- Bound every peer-controlled map, queue, loop, and HTTP/I/O call (caps, timeouts, body limits, and pruning of retired or expired entries) by spent credit or a documented limit well above real use.
- Every spawned task, handle, request, and state transition needs an explicit terminal path across cancel, close, and reorder (including teardown before start); never leak holds or leave waiters stranded.
- Learn broadcast-live and peer-status changes through MoQ tracks, announcements, or session-auth verdicts, never polling or timer loops; add what MoQ lacks.
- `moq-lite` and `moq-net` outrank `moq-transport` and other IETF drafts. Ignore requirements that add cost without clear benefit, and add no public API for IETF-only features.
- Impair networks with bufferbloat, not random loss.

# Verification & Pruning

- Prove nontrivial state machines, codecs, and bounds with code-level checks (Rattle MIR, `klaw`, Verus, Kani, Agda, deterministic `kio` sim, or metamorphic oracles) and negative controls that fail without the invariant. Every regression test must fail without the fix; never mark a quest or PR done without running its Goal's real verification (or recording a blocker). Prefer mechanical lints (`sh/rs/scan.py`, `sh/rs/arch.py`, Biome) over prose.
- Put new shared protocol, routing, auth, codec, or playout cores in single-source Rattle (`rattle/AGENTS.md`) instead of hand-mirroring Rust and TypeScript, and delete superseded code, tests, and shims in the cutover.

# Public API & Wire

- PRs target `main`; `release` ships (`RELEASE.md`). In `version.json`'s `additive` phase, keep published APIs compatible (`just api-diff --deny --changed=BASE`) and deprecate superseded names; in `breaking`, replace in place and delete deprecations and shims.
- Nest related API, config, and output fields and mirror names across languages. Code outside protocol implementations (`moq-net`, `qmux`, Rattle wire crates) and wire/interop tests may report protocol versions, never branch on them.
- Never break or drop published wire versions. Unpublished `-wip` versions may change, and the newest and previous relay releases must interoperate during rollouts. Mark temporary non-wire migration shims for deletion at the next bump.

# Cross-Package Sync

- Binding features update every active wrapper (`py/`, `cpp/`, `c/`); `go/`, `swift/`, `kt/`, and `rs/libmoq` are bug-fix and compile-compat only (`rs/moq-ffi/AGENTS.md`).
- Rust/JS counterparts (`rs/` + `js/`) and `drafts/` stay in sync, via single-source Rattle where graduated or paired edits otherwise. Wire, `moq-ffi`, or gateway changes run `just test interop --changed origin/main`. Nightly runs the full client matrix.

Contributors: Quest setup is in [CONTRIBUTING.md](CONTRIBUTING.md); without its hook, run `quest context` before work.
