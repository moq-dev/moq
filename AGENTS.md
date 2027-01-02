Using MoQ in your own project? Follow `skills/moq/SKILL.md`; the rest is for contributors.

# Context

Start with [doc/setup/repository.md](doc/setup/repository.md), check [VISION.md](VISION.md) for direction, and trust this checkout's source over published references.

# Required

- **Immutable identities:** A reused broadcast, track, group, or frame identity keeps its published content, immutable metadata, and final end identical. Unfinished streams append only under new group/frame keys; new content gets a new identity. A violating publisher harms only its broadcast—spend no cycles detecting or healing it, only guarantee no panics, unbounded work, or cross-broadcast impact.
- **Cache boundaries:** A cache serves declared `max_age` hits and reuses held content without inventing content, skips, or ends. Resolve `Time`, `Oldest`, or `Live` locally only at a proven boundary (`Prev` link, finished group's `GROUP_END` span, `SUBSCRIBE_DROP(Permanent)`, or upstream `SUBSCRIBE_OK`); otherwise ask upstream and wait.
- **Opaque errors:** Never branch on error variants for protocol or recovery control flow; pure edge HTTP, FFI, or wire mapping is fine.
- **Bounded resources:** Bound every peer-controlled map, queue, loop, and HTTP/I/O call (caps, timeouts, body limits, and pruning of retired or expired entries) by spent credit or a documented limit well above real use.
- **Explicit teardown & push signals:** Every spawned task, handle, request, and state transition needs an explicit terminal path across cancel, close, and reorder (including teardown before start)—never leak holds or strand waiters. Learn live/peer-status changes through MoQ tracks, announcements, or auth verdicts, never polling or timer loops; add what MoQ lacks.
- **Scope & impairment:** `moq-lite` and `moq-net` outrank `moq-transport` and other IETF drafts—ignore requirements adding cost without clear benefit and add no public API for IETF-only features. Impair networks with bufferbloat, not random loss (sweep both axes in fan-out benchmarks; see `bench/README.md`).
- **Real verification:** Prove nontrivial state machines, codecs, and bounds with code-level checks (Rattle MIR, `klaw`, Verus, Kani, Agda, deterministic `kio` sim, or metamorphic oracles) and negative controls that fail without the invariant. Every regression test must fail without the fix; never mark a quest or PR done without running its Goal's real verification (or recording a blocker). Prefer mechanical lints (`sh/rs/scan.py`, `sh/rs/arch.py`, Biome) over prose.
- **Single-source Rattle:** Put new shared protocol, routing, auth, codec, or playout cores in Rattle (`rattle/AGENTS.md`) instead of hand-mirroring Rust and TypeScript, deleting superseded code and shims in the cutover.

# Public API, Wire & Sync

- PRs target `main`; `release` ships (`RELEASE.md`). In `version.json`'s `additive` phase, keep published APIs compatible (`just api-diff --deny --changed=BASE`) and deprecate superseded names; in `breaking`, replace in place and delete deprecations/shims.
- Nest related API, config, and output fields and mirror names across languages. Code outside protocol implementations (`moq-net`, `qmux`, Rattle wire crates) and wire/interop tests may report protocol versions, never branch on them.
- Never break or drop published wire versions; unpublished `-wip` versions may change, and newest + previous relay releases must interoperate during rollouts.
- Binding features update active wrappers (`py/`, `cpp/`, `c/`); `go/`, `swift/`, `kt/`, and `rs/libmoq` are bug-fix/compile-compat only (`rs/moq-ffi/AGENTS.md`). Keep `rs/`, `js/`, and `drafts/` in sync; run `just test interop --changed origin/main` on wire, `moq-ffi`, or gateway changes.

Contributors: Quest setup is in [CONTRIBUTING.md](CONTRIBUTING.md); without its hook, run `quest context` before work.
