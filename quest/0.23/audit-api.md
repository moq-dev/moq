# [L] Audit additive API changes for better breaking shapes

## Goal

Every public API added or changed since the previous breaking minor bump (for `0.23`, since `0.22.0` across Rust, JS, FFI, hand-written bindings, CLI flags, config keys, environment variables, NixOS options, and GStreamer properties) is audited by the advisor at the start of the breaking phase to replace additive compromises (`*_with_*` methods, shims, parallel options, redundant exports) with the best long-term breaking design. Read-only (no code edits): each proposed redesign is filed as a breaking quest in the active breaking milestone (`quest/0.23/`) with a `Maintainer:` `## Waiting` shape decision. Wire changes and feature retirements outside API shape stay out of scope.

## Plan

Settled 2026-12-13 (maintainer, `/quest-plan` recurring API audits):

- ✅ Read-only advisor audit (`## Role: advice`) at the start of each breaking phase (`0.23`, `0.24`, ...), filing breaking redesign quests in the active breaking milestone with `Maintainer:` `## Waiting` shape decisions (rejected: direct code reshapes in the audit PR).
- ✅ Keep a lightweight pre-cut delta pass in [cycle-cut](/quest/0.24/cycle-cut.md) covering only APIs added or changed during the breaking phase after this audit's head commit (rejected: removing the pre-cut API shape review completely).
- ✅ Pair with `just api-diff --since-minor` ([api-diff-since-minor](/quest/0.22.0/api-diff-since-minor.md)) so Rust, JS, and FFI additions since the last minor bump are generated mechanically (rejected: ad-hoc diff commands only).

### Baseline

- Last breaking minor bump for `0.23`: the `0.22.0` cut commit [`c17e69b04d`](https://github.com/moq-dev/moq/commit/c17e69b04d) (`moq-net-v0.22.0`, `libmoq-v0.22.0`, `moq-ffi-v0.22.0`, `kuic-v0.1.0`, `qmux-v0.8.0`).
- Intentionally kept additive shapes: none recorded yet.

### Procedure

1. **Inventory every API change since the last breaking minor bump**:
   - Run `just api-diff --since-minor` once [api-diff-since-minor](/quest/0.22.0/api-diff-since-minor.md) has landed. If it was deferred, run `API_DIFF_BASE=moq-net-v0.22.0 just api-diff js`, diff FFI headers against `libmoq-v0.22.0` and `moq-ffi-v0.22.0`, and diff Rust public items against the baseline rustdoc JSON plus `git log moq-net-v0.22.0..HEAD`.
   - Hand-diff surfaces `just api-diff` does not cover since the baseline commit: hand-written binding wrappers (`py/moq-rs`, `kt/moq`, `go/wrapper`, `swift`, `cpp/moq`, `c/moq`), CLI flags, config keys, environment variables, NixOS options, and GStreamer element properties.
   - Include packages off the shared minor (`version.json` `exemptions` and `groups.rust`: `kio`, `kuic`, `kixel-net`, `qmux`, `@moq/qmux`) against each package's own last breaking minor bump; note in any filed quest that breaking one requires bumping its own minor or `just version --group <group> <minor>`.
2. **Evaluate each addition against long-term design**:
   - Judge every added or changed export against `AGENTS.md` Public API rules (best long-term shape over permanent `*_with_*` methods or additive shims, names mirrored across Rust/JS/bindings, handles over callbacks, structs over 4+ args, short module-scoped names, strict types/enums over parallel flags or sentinels, private until a consumer needs it) and `REVIEW.md` ("Return what callers use").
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

- [Add since-minor additions diff mode to just api-diff](/quest/0.22.0/api-diff-since-minor.md) - mechanical Rust, JS, and FFI additions diff since the last minor bump
- [Remove deprecated public APIs](/quest/0.23/remove-deprecated-apis.md) - sibling recurring breaking-phase API cleanup
