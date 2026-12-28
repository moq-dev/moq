# [L] Audit additive API changes for better breaking shapes

## Goal

Every public API added in the `0.23.x` additive phase has been reviewed for a
cleaner breaking replacement in `0.24`, and any worth replacing is planned as a
quest under `quest/0.24/`.

## Plan

`version.json`'s `additive` phase asks contributors to keep published APIs
compatible (`just api-diff --deny`). That preserves patch releases, but it
also leaves additive shims behind: a new method next to a deprecated one, an
optional field where a required one or an enum belongs, a second config flag
where one struct would do. This recurring audit catches those before the
`0.24` cut locks them in, and checks whether any already-shipped API would be
much cleaner broken.

The previous audit (`0.22.x` -> `0.23.0`, completed 2026-12-28 at `origin/main`
`8a3c47bd19`) drove the `0.23.0` breaking roadmap and `0.23.x` additive split.

### Procedure

1. Run `just api-diff --since-minor` (or `just api-diff --since-minor rust js floors`
   on hosts without GNU GCC, plus a direct `git diff` review of `rs/moq-ffi`
   and active wrappers `py/`, `cpp/`, `c/`) to list every public Rust, JS, and
   FFI change since `0.23.0`. Also skim `git log` for `#[deprecated]`,
   `TEMPORARY MIGRATION`, reverts, and additive-phase workarounds.
2. For each additive addition, shim, or existing API with friction, decide:
   - **Keep as-is**: the additive shape is already the best API.
   - **Break in `0.24`**: replacing, renaming, merging, or deleting it yields a
     noticeably better API.
   - **Already tracked**: a quest in `quest/0.24/` already owns it.
3. Propose the changes to the maintainer (`/quest-plan` interview for anything
   non-obvious), then file quests under `quest/0.24/` for the approved breaks
   and drop any `quest/0.24/` quests superseded by them.
4. Close this quest (`quest rm quest/0.24/audit-api.md`) and re-create it under
   the next breaking milestone (`quest/0.25/audit-api.md`), recording the
   audited head SHA so the next audit sees what was already covered.

Public API: none (planning audit). Wire: none.

## Required

- [Cut a new release cycle](/quest/0.24/cycle-cut.md) - audits `0.23.x` additive changes once `0.23.0` has shipped and `0.23.x` work has accumulated
