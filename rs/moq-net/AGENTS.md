The wire layer: generic over transport and media-agnostic.

- Nothing is local-only: every field and behavior survives the wire identically through a relay or in-process. Local-only knobs belong above `moq-net` (`moq-mux`, `hang`).
- Local and remote paths behave identically (local close/cancel/error reaches readers the same as remote). Closes never cascade across groups/tracks/broadcasts.
- Transport versions never change public API behavior for supported features (documented legacy refusals and marked migration shims aside): an application must work identically when a peer or relay upgrades or hops mix versions. Never add draft-gated ID or timestamp mappings; on `moq-transport` a `moq-net` timestamp maps uniformly to Group/Object IDs across drafts.
- Never abandon a stream or producer without a terminal path (expiry, cancel, or session close), or stale streams hold connection credit and stall siblings.
- A relay reports what it knows now and never blocks on peers (only exception: a track listing's synced mark waits for upstream while tracks still flow live).
- New capabilities are additive `SETUP` extensions; receivers ignore unknown parameters. Respond to every feature a peer may use, but do not request new ones.
- Match drafts with old ones listed explicitly and the newest as fallthrough. On lite-05/06, keep what released clients or legacy hops need and refuse anything else with `NOT_SUPPORTED` rather than emulating it.
- `Timestamp` carries a scale: `.convert()` before arithmetic, seed max with `Option` (never `ZERO`); rewound peer timestamps must never panic or cost unbounded work.
- `Driver` holds no `Session` clone so spawning it never keeps the session alive.
- Parameterize public API behavior tests across transport versions (including relays and mixed-version hops); keep per-draft tests only for wire behavior that differs.
- Mark Miri-incompatible tests `#[cfg_attr(miri, ignore = "<why>")]`; shrink heavy workloads under `cfg(miri)`.
