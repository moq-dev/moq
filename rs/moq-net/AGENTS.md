The wire layer: generic over transport and media-agnostic. Protocol state-machine details (stream identities, live edge, group expiry, route switching) live in `src/lib.rs` and `doc/concept/moq-lite.md`.

# Rules

- Nothing is local-only: every field and behavior survives the wire identically through a relay or in-process. Local-only knobs belong above `moq-net` (`moq-mux`, `hang`).
- Local and remote paths behave identically (local close/cancel/error reaches readers the same as remote, never as a cleaner end). Closes never cascade across groups/tracks/broadcasts.
- Transport versions must not change public API behavior for supported features (preserve documented legacy refusals such as `lite-05/06` refusing `FETCH`, and honor clearly marked temporary migration shims per root `AGENTS.md` until their removal quest lands): an application working on one version (e.g. draft 18) must work identically when a peer or intermediate relay upgrades (e.g. to draft 23) or mixes versions across hops. Never introduce new draft-gated ID or timestamp mappings; on `moq-transport`, a `moq-net` timestamp maps uniformly to Group/Object IDs across supported drafts (only `moq-lite` uses its own wire framing) and remaps back on receipt.
- Never abandon a stream or producer without a terminal path (expiry, cancel, or session close), or stale streams hold connection credit and stall siblings.
- A relay reports what it knows now and never blocks on peers (only exception: a track listing's synced mark waits for upstream while tracks still flow live).
- New capabilities are additive `SETUP` extensions; receivers ignore unknown parameters. Respond to every feature a peer may use, but don't request new ones.
- IETF-only features stay minimal inside the IETF layer with no public API. Match drafts with old ones listed explicitly and the newest as fallthrough.
- On lite-05/06, keep what released clients use or main's own readers need through a legacy hop, and refuse anything else with `NOT_SUPPORTED` rather than emulating it on the old wire. Released lite-05/06 subscriptions are always live from the latest group, never a mid-group join.
- `Timestamp` carries a scale: `.convert()` before arithmetic, seed max with `Option` (never `ZERO`); rewound peer timestamps must never panic or cost unbounded work.
- `connect`/`accept` return `(Session, Driver)`; `Driver` holds no `Session` clone so spawning it never keeps the session alive.

# Testing

- Never use tokio or wall clock: plain `#[test]` with explicit instants, or `#[kio::test]` for async.
- Parameterize public API behavior tests across supported transport versions (including through intermediate relays and mixed-version hops) rather than duplicating per-version API tests; keep per-draft tests only for wire-specific behavior that differs across drafts (such as draft-18 joining `FETCH` or draft-23 `EndOfGroup`).
- `just rs fuzz <target>` needs nightly; commit crash inputs to `fuzz/regressions/<target>/` (replayed in `just check`).
- Mark Miri-incompatible tests `#[cfg_attr(miri, ignore = "<why>")]`; shrink heavy workloads under `cfg(miri)`.

# Verified code

`src/model/time.rs` and `src/lite/group.rs` carry Verus proofs of the timestamp arithmetic, in Verus's attribute syntax like kio's log (see `rs/kio/AGENTS.md`). Only the `verify-verus/` package, which builds moq-net's sources for `just rs verify`, depends on `vstd`; keep its dependencies in step with moq-net's non-optional ones. Nightly proves it; locally, `nix develop .#verus --command just rs verify` (Linux only).
