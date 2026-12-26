# [L] Audit additive API changes for better breaking shapes

## Goal

Every public API added or changed since the previous breaking cut (for `0.23`, since `0.22.0` across Rust, JS, FFI, hand-written bindings, CLI flags, config keys, environment variables, NixOS options, and GStreamer properties) is audited by the advisor during the breaking phase to replace additive compromises (`*_with_*` methods, shims, parallel options, redundant exports) with the best long-term breaking design. Read-only (no code edits): each proposed redesign is filed as a breaking quest in the active breaking milestone (`quest/0.23/`) with a `Maintainer:` `## Waiting` shape decision. Wire changes and feature retirements outside API shape stay out of scope.

## Plan

Settled 2026-12-13 (maintainer, `/quest-plan` recurring API audits):

- ✅ Read-only advisor audit (`## Role: advice`) for each breaking phase (`0.23`, `0.24`, ...), filing breaking redesign quests in the active breaking milestone with `Maintainer:` `## Waiting` shape decisions (rejected: direct code reshapes in the audit PR).
- ✅ Keep a lightweight pre-cut delta pass in [cycle-cut](/quest/0.24/cycle-cut.md) covering only APIs added or changed during the breaking phase after this audit's head commit (rejected: removing the pre-cut API shape review completely).
- ✅ Pair with `just api-diff --since-minor` so Rust, JS, and FFI additions since the last breaking cut are generated mechanically (rejected: ad-hoc diff commands only).

### Baseline

- Last breaking cut for `0.23`: the `0.22.0` cut commit [`c17e69b04d`](https://github.com/moq-dev/moq/commit/c17e69b04d) (`moq-net-v0.22.0`, `libmoq-v0.22.0`, `moq-ffi-v0.22.0`, `kuic-v0.1.0`, `qmux-v0.8.0`).
- Intentionally kept additive shapes: none recorded yet.
- Known cold-start ergonomics inputs to evaluate during this audit (recorded 2026-12-25, maintainer `/quest-plan` cold-start LLM doc audit):
  - `moq-json` / `@moq/json` consumer constructor asymmetry: `snapshot::Consumer` / `Snapshot.Consumer` takes `Track.Consumer` and subscribes itself, whereas `stream::Consumer` and `window::Consumer` take an already-subscribed `Track.Subscriber` (`rs/moq-json/src/{snapshot,stream,window}/consumer.rs`, `js/json/src/{snapshot,stream,window}/consumer.ts`).
  - Cross-language `Timestamp.now()` mismatch: `@moq/net`'s `Time.Timestamp.now()` (`js/net/src/time.ts:96`) returns monotonic milliseconds since `Instant.ZERO`, whereas Rust `moq_net::Timestamp` has no `now()` constructor and Rust examples stamp Unix-epoch milliseconds (`rs/moq-tokio/examples/chat.rs:99`).

### Procedure

1. **Inventory every API change since the last breaking cut**:
   - Run `just api-diff --since-minor`, which diffs every published Rust crate, JS package, and FFI surface (including `new` crates and JS entrypoints introduced since the cut) against the last breaking cut snapshot (`moq-net-v<minor>.0` and matching `libmoq-v<minor>.0` / `moq-ffi-v<minor>.0`).
   - Hand-diff surfaces `just api-diff --since-minor` does not cover since the baseline commit: target-gated Rust public APIs not documented on the host OS (Apple, Android, Windows `cfg` modules/methods), hand-written binding wrappers (`py/moq-rs`, `kt/moq`, `go/wrapper`, `swift`, `cpp/moq`, `c/moq`), CLI flags, config keys, environment variables, NixOS options, and GStreamer element properties.
   - All packages (shared-minor and off-minor `version.json` `exemptions` / `groups.rust` alike) are inventoried against that same last breaking cut snapshot; note in any filed quest that breaking an off-minor package (`kio`, `kuic`, `kixel-net`, `qmux`, `@moq/qmux`) requires bumping its own minor or `just version --group <group> <minor>`.
2. **Evaluate each addition against long-term design**:
   - Judge every added or changed export against `AGENTS.md` Public API rules (long-term shape, nested shared roles, mirrored names across Rust/JS/bindings, no sentinel values, policy at creation), `quest context` (no permanent `*_with_*` or shims, handles over callbacks, structs over 4+ args, short module-scoped names, strict types/enums over parallel flags), and `REVIEW.md` ("Public API & wire" unneeded exports, "Return what callers use").
   - Check actual callers in this repository and listed downstreams (`moq-dev/moq.pro`, `moq-dev/obs`, `moq-dev/studio`, `moq-dev/hang.live`, `kixel-ai/rust2`, etc. where accessible) to separate additive workarounds from clean additions worth keeping.
   - Deduplicate against open breaking quests in `quest/<v>/` (and `quest/<v+1>/`) and open PRs (`quest pr list`).
3. **File breaking quests**:
   - Make no code edits in this PR. For each additive API with a materially better breaking design, file a quest in the active breaking milestone (`quest/0.23/`, then `quest/<v>/`) with a `Maintainer:` `## Waiting` choice listing 2–3 concrete shapes plus "Keep additive shape" and one `(Recommended)`, citing the PR/commit that introduced the additive shape and affected callers.
4. **Plan the next run**:
   - Delete this finished quest with `quest rm` and create a fresh `audit-api.md` in the next-cycle holding milestone (`quest/0.24/audit-api.md` after `0.23`, then `quest/<v+1>/audit-api.md`) with `## Required` on the active cycle cut (`/quest/0.24/cycle-cut.md`, then `/quest/<v+1>/cycle-cut.md`). Never move it with `quest mv` (which creates a `quest check` cycle with `cycle-cut.md`).
   - Record this run's audited head SHA in the PR body and in the successor quest's Plan (so `cycle-cut.md`'s pre-cut delta API review knows where to start) alongside any intentionally kept additive shapes. `cycle-cut.md` rollover step 2 keeps `audit-api.md` in `<v+1>/` (rather than moving it to `<v>.x/`), drops the finished cut's `Required`, and sets its baseline to the published `<v>.0` cut commit so it becomes ready when `<v+1>`'s `phase = "breaking"` opens.
   - Only `/quest-delete` ends the recurrence.

## Role

- advice

## Related

- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - sibling recurring breaking-phase API cleanup
