Using MoQ in your own project? Follow `skills/moq/SKILL.md`; the rest is for contributors.

# Context

Start with [doc/setup/repository.md](doc/setup/repository.md) to locate features, examples, and tests. Trust this checkout's source over published API references.

# Required

- Reusing an identity (broadcast, track, group, or frame) must keep already-published content, immutable track metadata, and any declared final end identical (unfinished streams may append under new group or frame keys); differing content on a reused identity is a protocol violation, so use a new identity for new content. A publisher breaking this hurts only its own broadcast: spend no cycles detecting or healing it, only guarantee it never panics, costs unbounded work, or affects other broadcasts.
- A cache exists to serve hits and avoid upstream round-trips: trust the publisher's declared `max_age` to serve held content directly, and prefer filling and reusing the cache over repeatedly asking upstream. Caching must still never break stream correctness: never invent content, skips, or track ends, never serve a partial group as whole, and resolve timeline anchors (`Time`, `Oldest`, `Live`) locally only when held state proves the boundary (inside a finished group's `GROUP_END` span, across `SUBSCRIBE_SKIP`, or from an upstream `SUBSCRIBE_START`); otherwise ask upstream and wait.
- Never match on errors.
- Bound everything a peer can make us hold or loop over: by credit it spent, or by a documented limit well above real use.
- Learn of state changes (broadcast live, peer status) through MoQ: a track, announcement, or session auth verdict. Ask before polling an endpoint or adding a timer loop; add what MoQ lacks.
- `moq-lite` and `moq-net` take priority over `moq-transport` and other IETF drafts (a low-effort compatibility layer). Ignore IETF requirements (even MUSTs) that add cost without clear behavioral benefit, and never add public API for IETF-only features.
- Impair networks with bufferbloat (queuing until packets drop), not random loss. Anything that fans out gets a benchmark swept over both axes.
- Model lifecycles as one enum/union whose variants carry their data, mark terminal only after fallible work, and guard each value with one lock (`REVIEW.md` -> State).

# Public API

The API is the most important thing to get right: a bad shape costs a breaking change in every language.

- Design for the best long-term API rather than settling for an awkward additive shape: during `phase = "additive"`, introduce the target API additively and deprecate the superseded API when both can coexist under their intended names (removing it in `phase = "breaking"`), and defer in-place replacements to `phase = "breaking"`.
- Nest related API, config, and output fields under their shared role; mirror API names across Rust, JS, and bindings.
- Code outside `moq-net` may report the negotiated protocol version but never branches on it: hide version differences behind `moq-net`'s API.
- Prefer a module in an existing package over a one-off package.
- Never encode special cases inside values (no `u64::MAX` sentinel, no reserved string prefixes/chars; use `0`, a separate type/message, a typed field, or a boolean). Only exception: a path segment's leading `.` hides it from announce discovery and from grants that exclude hidden paths.
- Enforce policy where the object is created, not checked (signer bounds token lifetime; verifier accepts valid tokens). Don't add `allow-*` opt-out flags; generalize the rule.

# Development

- PRs target `main` (breaking API changes allowed). `release` is what ships; touch it only to cut a release or backport a fix/benchmark (`RELEASE.md`).
- Never break or drop *published* wire versions (across relays and clients alike); unpublished `-wip` versions change freely. The newest and previous relay releases must interoperate side-by-side during rollouts (clearly mark temporary non-wire migration shims for deletion next bump).
- Ask before planning or building work a large live-media platform wouldn't use (robotics, AI agents, P2P, or app-level services): that belongs in `kixel-ai/kixel.ai`. `kixel-net` (the shared transport/routing/tunnel foundation) is explicitly in scope here.
- Prefer forking media protocols into `kodecs-*` crates in `moq-dev/kodecs` over relying on third-party crates.
- `just check` and `just fix` cover only what the branch changed.
- Run repo commands in the root flake's default dev shell, skipping `nix develop --command` when `$QUEST_DEV_SHELL` is this checkout's root and `flake.*`/`rust-toolchain.toml` haven't changed since the session shell started; still enter any other shell (`.#name`, `./test/smoke`) a command calls for.

# Cross-Package Sync

- `moq-ffi` powers every SDK except Rust and JS; when a binding user needs a feature, update every language and wrapper together.
- In `/py`, `moq-ffi/` (`import moq_ffi`) is the generated UniFFI layer (re-exports only); `moq-rs/` (`import moq`) is the ergonomic wrapper. Each layer above `moq-net` is a submodule (`moq.json`) with its own `__all__`, mirroring the Rust crate name. See `rs/moq-ffi/AGENTS.md` and `quest context uniffi`.
- Wire or API changes with a counterpart across Rust and JS (`moq-net`/`js/net`, `hang`/`js/hang`, `moq-auth`/`js/auth`) update both sides in the same PR, whichever side starts the change. Wire changes update their matching draft in the same PR.
- Wire, `moq-ffi`, or gateway changes also run `just test interop --all` (plain `interop` is Rust-only).

# Upstreams & Downstreams

- **Upstreams**: `moq-dev/web-transport`, `moq-dev/kodecs`, `kixel-ai/rind`, `kixel-ai/swole`, `kixel-ai/klaw`, `kixelated/mp4-atom`, and `kixel-ai/quest`.
- **Downstreams**: `moq-dev/moq.pro` (private; CDN fleet & dashboard), `moq-dev/obs` (OBS plugin, `@moq/obs`, and `moq-ingest`), `moq-dev/studio`, `moq-dev/moq.dev`, `moq-dev/hang.live`, `kixel-ai/kixel.ai` (private), `kixel-ai/code` (private), and `kixel-ai/rust2` (`moq-net` consumer).

Contributors: Install [Quest](https://github.com/kixel-ai/quest/blob/main/SETUP.md) on the host so `quest` is on `PATH` before entering the dev shell.
Change `quest-*` skills upstream in kixel-ai/quest and bump the flake input.
Quests: before any work, run `quest context` and follow it, or read https://github.com/kixel-ai/quest/blob/main/docs/context.md where `quest` is not installed, unless this session already holds its rules.
