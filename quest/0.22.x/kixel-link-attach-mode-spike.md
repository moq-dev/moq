# [M] Spike: Replace kixel_net::link::Attach route-exchange conflict fields with AttachMode enum

## Goal

Implement as a spike and evaluate after implementation whether replacing the conflicting route-exchange fields on `kixel_net::link::Attach` (`rs/kixel-net/src/link/service.rs`) with an explicit `AttachMode` enum makes invalid route-exchange configurations unrepresentable and simplifies call sites.

Today `Attach::exchanges()` (`rs/kixel-net/src/link/service.rs:259`) silently downgrades `routes: true` to claim-only whenever `local`, `view_local`, `root`, `excluded`, or `mounts` is set. Note two real constraints verified in shipped code that the enum must preserve:
- Offering route exchange (`routes: true`) negotiates only after reading the peer's SETUP and grant (`rs/kixel-net/src/link/plane.rs:184-193`); if the peer names no node or holds a narrowed grant, the link falls back to claims using `watch`, `hidden`, and `takes` (`plane.rs:267-303`, used by `rs/moq-net/src/link.rs:168-187`). Those claim-fallback fields are NOT ignored when offering route exchange.
- `upstream: bool` is orthogonal to `local: bool`: a publish-only link to an upstream sets both (`rs/moq-net/src/link.rs:166-174`), which `rs/kixel-net/src/route/relay.rs` relies on to prevent advertising one upstream's routes to another.

Because this is an **API-shape spike**, build the full change in a draft PR, inspect the actual before/after diff across `kixel-net`, `moq-net`, `moq-tokio`, and `moq-relay`, and pause for a maintainer keep/revise/drop verdict before merging (never auto-merge). `kixel-net` is an off-minor exemption in `version.json`, so if approved after evaluation it can land in `0.22.x` with a `kixel-net` minor bump.

Non-goals: changing routing or claim-exchange wire/runtime behavior.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit; corrected during review against `plane.rs:184-303` and `moq-net/src/link.rs:166-187`):

- ✅ Spike in `0.22.x` (`kixel-net` off-minor exemption in `version.json`) replacing the route-exchange conflict fields (`routes`, `local`, `view_local`, `root`, `excluded`, `mounts`) with `AttachMode::Mesh` vs `AttachMode::Claims` while keeping `upstream: bool` orthogonal on `Attach` and keeping fallback claim settings (`watch`, `hidden`, `takes`) available in both modes so whole-tree mesh links retain their claim fallback when a peer declines route exchange or holds a narrowed grant (rejected: waiting for `0.23`; 3 flat variants; forbidding `upstream` on `local` links or dropping claim-fallback fields on `Mesh`).
- ✅ Treat the API shape as a spike and evaluate whether the real implementation is a clear improvement over flat `Attach` before merging or dropping.

Steps:

1. **Redesign `Attach` in `rs/kixel-net/src/link/service.rs`**:
   - Keep `node: Node`, `upstream: bool`, `stats: Option<Arc<dyn route::Stats>>`, and the claim-fallback filters (`watch: BTreeSet<Path>`, `hidden: bool`, `takes: Option<Arc<Takes>>`, or a nested `ClaimFallback` struct shared by both modes) on `Attach` so publish-only upstream links preserve `upstream: true` alongside `local: true` and `Mesh` links preserve their claim fallback in `plane.rs:267-303`.
   - Replace `routes: bool`, `local: bool`, `view_local: bool`, `root: Path`, `excluded: BTreeSet<Path>`, and `mounts: Vec<Mount>` with `mode: AttachMode`:
     - `AttachMode::Mesh`: offers whole-tree route exchange (never `local`, never `root`/`view_local`/`excluded`/`mounts`), falling back to whole-tree claims using `watch`/`hidden`/`takes` if the peer declines route exchange or holds a narrowed grant.
     - `AttachMode::Claims { local: bool, view_local: bool, root: Path, excluded: BTreeSet<Path>, mounts: Vec<Mount> }`: never offers route exchange; permits edge (`local: true`) and scoped/mounted/filtered peer links.
   - Provide ergonomic constructors/builders (e.g., `Attach::mesh(node)`, `Attach::edge(node)`, `Attach::claims(node)`) so common call sites stay one-liners.
   - Simplify `Attach::exchanges()` to `matches!(self.mode, AttachMode::Mesh)`, deleting the silent downgrade logic.
2. **Migrate callers**: update `rs/kixel-net/` tests/fuzzers, `rs/moq-net/src/link.rs` and `rs/moq-net/src/model/origin.rs`, `rs/moq-tokio/src/link.rs`, and `rs/moq-relay/src/kixel.rs` + integration/bench tests.
3. **Verify**: run `just check` across affected crates.
4. **Post-implementation evaluation (required before merging)**:
   - Summarize in the draft PR: net LOC delta, before/after diffs of real call sites (`moq-net/src/link.rs`, `moq-relay/src/kixel.rs`, `moq-tokio/src/link.rs`), whether separating `AttachMode::Mesh` vs `AttachMode::Claims` while keeping `upstream` + claim-fallback fields orthogonal still simplifies `Attach` enough to earn its breaking cost (or whether `moq-net/src/link.rs` dynamically choosing `Mesh` vs `Claims` becomes noisier and warrants dropping the spike).
   - Add a `Maintainer:` decision under PR `## Waiting` (keep & merge / revise / drop and close). Do not merge until the maintainer signs off on the implemented shape.

Public API: breaking in `kixel-net` only (off-minor exemption in `version.json`; spike evaluated by maintainer before merging or closing). Wire: none.
