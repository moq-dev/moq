Using MoQ in your own project? Follow `skills/moq/SKILL.md`; the rest is for contributors.

# Context

Start with [doc/setup/repository.md](doc/setup/repository.md), check [VISION.md](VISION.md) for direction, and trust this checkout's source over published references.

# Required

- A reused broadcast, track, group, or frame identity keeps its published content, immutable metadata, and final end identical. Unfinished streams append only under new group or frame keys. New content gets a new identity. A violating publisher harms only its broadcast. Spend no cycles detecting or healing it. Only guarantee it never panics, costs unbounded work, or affects other broadcasts.
- A cache serves declared `max_age` hits and reuses held content. It never invents content, skips, or ends, and resolves `Time`, `Oldest`, or `Live` locally only at a proven boundary: a finished group's `GROUP_END` span, `SUBSCRIBE_DROP(Permanent)`, or upstream `SUBSCRIBE_OK`. Otherwise ask upstream and wait.
- Treat errors as opaque failures. Never branch on error variants for protocol or recovery control flow. Edge HTTP or FFI status mapping is fine.
- Bound peer-controlled holding and looping by spent credit or a documented limit well above real use.
- Learn broadcast-live and peer-status changes through MoQ tracks, announcements, or session-auth verdicts. Ask before polling or adding a timer loop; add what MoQ lacks.
- `moq-lite` and `moq-net` outrank `moq-transport` and other IETF drafts. Ignore requirements that add cost without clear benefit, and add no public API for IETF-only features.
- Impair networks with bufferbloat, not random loss. Sweep both axes in fan-out benchmarks.

# Public API

- In `version.json`'s `additive` phase, introduce API changes compatibly and deprecate superseded names where both can coexist. Remove them in `breaking`, where in-place replacements belong.
- Nest related API, config, and output fields. Mirror names across Rust, JS, and bindings. Code outside `moq-net` may report protocol versions but never branch on them.
- Prefer a module in an existing package. A path segment beginning with `.` hides it from announce discovery and grants that exclude hidden paths.

# Development

- PRs target `main`. In `additive`, `just api-diff --deny --changed=BASE` rejects published API breaks; `breaking` permits them. `release` is what ships (`RELEASE.md`).
- Never break or drop published wire versions. Unpublished `-wip` versions may change, and the newest and previous relay releases must interoperate during rollouts. Mark temporary non-wire migration shims for deletion at the next bump.
- Prefer `kodecs-*` crates in `moq-dev/kodecs` for media protocols.
- When writing or migrating Rattle crates (`rattle/`), file GitHub issues for improvements you want in the Rattle language, compiler, stdlib, or prover on `kixel-ai/rattle`, and for `snek`, translation (`mir2rs`, `mir2llvm`, `snek js`), FFI, or packaging improvements on `kixel-ai/snek` (include the `moq-dev/moq` crate/PR, concrete use-case, and any workaround).
- `just check` and `just fix` cover the branch diff. Use the root flake's default dev shell, skipping nested `nix develop --command` when `$QUEST_DEV_SHELL` is this checkout's root and `flake.*`/`rust-toolchain.toml` are unchanged since the shell started; enter any other shell a command calls for.

# Cross-Package Sync

- `moq-ffi` powers every SDK except Rust and JS. Active wrappers are Python (`py/`), C++ (`cpp/`), and generated C (`c/`); Go (`go/`), Swift (`swift/`), and Kotlin (`kt/`) are bug-fix and compile-compat only. A binding feature updates every active wrapper.
- In `/py`, `moq-ffi/` (`import moq_ffi`) is generated UniFFI re-exports and `moq-rs/` (`import moq`) is the ergonomic wrapper. Each layer above `moq-net` is a `moq.json` submodule with its own `__all__`, mirroring Rust. See `rs/moq-ffi/AGENTS.md` and `quest context uniffi`.
- Rust/JS counterparts (`moq-net`/`js/net`, `hang`/`js/hang`, `moq-auth`/`js/auth`) and drafts change together. Wire, `moq-ffi`, or gateway changes run `just test interop --all` (`interop` alone is Rust-only).

# Upstreams & Downstreams

- **Upstreams**: `moq-dev/web-transport`, `moq-dev/kodecs`, `kixel-ai/rattle`, `kixel-ai/snek`, `kixel-ai/rind`, `kixel-ai/swole`, `kixel-ai/klaw`, `kixelated/mp4-atom`, and `kixel-ai/quest`.
- **Downstreams**: `moq-dev/moq.pro` (private; CDN fleet and dashboard), `moq-dev/obs` (OBS plugin, `@moq/obs`, and `moq-ingest`), `moq-dev/studio`, `moq-dev/moq.dev`, `moq-dev/hang.live`, `kixel-ai/kixel.ai` (private), `kixel-ai/code` (private), and `kixel-ai/rust2` (`moq-net` consumer).

Contributors can use [Quest](https://github.com/kixel-ai/quest/blob/main/SETUP.md) to put `quest` on `PATH`.
Quests: before work, run `quest context`; without its hook, read [quest context](https://github.com/kixel-ai/quest/blob/main/docs/context.md).
