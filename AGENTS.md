Using MoQ in your own project? Follow `skills/moq/SKILL.md`; the rest is for contributors.

# Context

Start with [doc/setup/repository.md](doc/setup/repository.md), check [VISION.md](VISION.md) for direction, and trust this checkout's source over published references.

# Required

- A reused broadcast, track, group, or frame identity keeps its published content, immutable metadata, and final end identical. Unfinished streams append only under new group or frame keys. New content gets a new identity. A violating publisher harms only its broadcast. Spend no cycles detecting or healing it. Only guarantee it never panics, costs unbounded work, or affects other broadcasts.
- A cache serves declared `max_age` hits and reuses held content. It never invents content, skips, or ends, and resolves `Time`, `Oldest`, or `Live` locally only at a proven boundary (a `Prev` link, a finished group's `GROUP_END` span, `SUBSCRIBE_DROP(Permanent)`, or upstream `SUBSCRIBE_OK`). Otherwise ask upstream and wait.
- In Rust binaries and other languages, treat errors as opaque failures. Never branch on error variants for protocol or recovery control flow. Edge HTTP or FFI status mapping is fine.
- Bound peer-controlled holding and looping by spent credit or a documented limit well above real use.
- Learn broadcast-live and peer-status changes through MoQ tracks, announcements, or session-auth verdicts, never polling or timer loops; add what MoQ lacks.
- `moq-lite` and `moq-net` outrank `moq-transport` and other IETF drafts. Ignore requirements that add cost without clear benefit, and add no public API for IETF-only features.
- Impair networks with bufferbloat, not random loss. Sweep both axes in fan-out benchmarks.

# Verification & Pruning

- Prove nontrivial state machines, codecs, and bounds with code-level checks (Rattle MIR, `klaw`, Verus, Kani, Agda, deterministic `kio` sim, or metamorphic oracles) plus negative controls that fail without the invariant. Prefer turning recurring rules into mechanical lints (`sh/rs/scan.py`, `sh/rs/arch.py`, Biome) over adding prose.
- Prefer bold rewrites and clean deletions over bolting shims onto weak foundations. Put new shared protocol, routing, auth, codec, or playout cores in single-source Rattle (`rattle/AGENTS.md`) instead of hand-mirroring Rust and TypeScript, and delete superseded code, tests, and shims in the cutover.

# Public API & Releases

- PRs target `main`; `release` is what ships (`RELEASE.md`). In `version.json`'s `additive` phase, keep published APIs compatible (`just api-diff --deny --changed=BASE`) and deprecate superseded names; in `breaking`, replace in place and delete deprecations and shims.
- Nest related API, config, and output fields. Mirror names across Rust, JS, and bindings. Rust binaries and non-JS bindings may report protocol versions but never branch on them.
- Prefer a module in an existing package. A path segment beginning with `.` hides it from announce discovery and grants that exclude hidden paths.
- Never break or drop published wire versions. Unpublished `-wip` versions may change, and the newest and previous relay releases must interoperate during rollouts. Mark temporary non-wire migration shims for deletion at the next bump.

# Development & Cross-Package Sync

- Prefer `kodecs-*` crates in `moq-dev/kodecs` for media protocols.
- `just check` and `just fix` cover the branch diff inside the root Nix dev shell (skip nested `nix develop --command` when `$QUEST_DEV_SHELL` is this checkout's root and `flake.*`/`rust-toolchain.toml` are unchanged; enter any other shell a command calls for).
- `moq-ffi` powers non-Rust/JS SDKs (`rs/moq-ffi/AGENTS.md`). Active wrappers are Python (`py/`), C++ (`cpp/`), and generated C (`c/`); Go (`go/`), Swift (`swift/`), and Kotlin (`kt/`) are bug-fix and compile-compat only. A binding feature updates every active wrapper.
- Shared protocol packages (`moq-net`/`js/net`, `hang`/`js/hang`, `moq-auth`/`js/auth`, `moq-json`/`js/json`) and `drafts/` stay in sync, via single-source Rattle where graduated or paired edits where still hand-written. Wire, `moq-ffi`, or gateway changes run `just test interop --all` (`interop` alone is Rust-only).

# Upstreams & Downstreams

- **Upstreams**: `moq-dev/web-transport`, `moq-dev/kodecs`, `kixel-ai/rattle`, `kixel-ai/snek`, `kixel-ai/rind`, `kixel-ai/swole`, `kixel-ai/klaw`, `kixelated/mp4-atom`, and `kixel-ai/quest`.
- **Downstreams**: `moq-dev/obs` (OBS plugin, `@moq/obs`, and `moq-ingest`), `moq-dev/studio`, `moq-dev/moq.dev`, `moq-dev/hang.live`, and `kixel-ai/rust2` (`moq-net` consumer).

Contributors can use [Quest](https://github.com/kixel-ai/quest/blob/main/SETUP.md) to put `quest` on `PATH`.
Quests: before work, run `quest context`; without its hook, read [quest context](https://github.com/kixel-ai/quest/blob/main/docs/context.md).
