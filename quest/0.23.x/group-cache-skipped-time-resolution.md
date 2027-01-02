# [M] Advance cached Kind::Skipped intervals at proven boundaries in Rattle group_cache and fetch_coalesce

## Goal

Extend `rattle/group_cache` (`resolve::time`, `resolve::oldest`, `View::answer`) and `rattle/fetch_coalesce` (`clip::begin`) with proven soundness to advance past or negatively answer cached `Kind::Skipped` intervals at proven boundaries with zero `moq-lite-08` wire changes, and verify end-to-end negative caching for sparse `Start::Key` and proven-boundary `Start::Time` queries via `FetchHandler`.

Non-goals: changing `moq-lite-08` wire framing or reintroducing removed `FETCH` / `FETCH_MISSING` messages; serving unanchored empty `Start::Time` intervals from cache (which violates `AGENTS.md` cache soundness because an earlier uncached group can cover `t0`).

## Plan

Decided 2027-01-02 (afk, /quest-afk): pivot to a zero-wire-change Rattle cache/coalescer fix advancing past cached `Kind::Skipped` entries at proven boundaries (`floor == 0` or an explicit-end `below` group linked to `Kind::Skipped`), paired with verifying `FetchHandler` `Permanent` empty-span drops for bounded queries - the issue cited removed `FETCH` wire, `moq-lite-08` already negatively caches standalone `Kind::Skipped` via `SUBSCRIBE_DROP(Permanent)` + `Shard::skip` for `Start::Key`, and unanchored empty `Time` proofs would violate `AGENTS.md`'s cache soundness invariant (alternatives: invent an unanchored empty-`Time` wire proof, or close without fixing `View::answer`/`clip::begin` skip resolution).

### Verified baseline on `main`

- `rattle/group_cache/src/resolve.rt:109-114` (`resolve::key`) and `rattle/fetch_coalesce/src/clip.rt:79-96` (`clip::piece`): `Start::Key` lookups already return `Lookup::Skipped` and `Piece::Nothing` for cached `Kind::Skipped` entries.
- `rattle/group_cache/src/resolve.rt:40-48,74-103,121-130`: `View::answer` maps `Kind::Skipped | Kind::Coming => Lookup::Miss` (`:46`), so `resolve::time` and `resolve::oldest` fall back to upstream misses even when a cached `Kind::Skipped` interval sits at a proven boundary (`floor == 0`, or directly above a stored `below` group whose explicit `GROUP_END` span proves no earlier group can cover the target timestamp).
- `rattle/fetch_coalesce/src/clip.rt:100-113`: `clip::begin` calls `shard.lookup_time(track, t, now, slab)` and returns `Begin` (`Begin::At`, `Begin::Nowhere`, or `Begin::Ask`), currently mapping anything other than `Lookup::Hit`, `Lookup::MissWithFallback`, or `Lookup::Ended` into `Begin::Ask`.
- `rattle/moq_lite08/src/serve.rt:1935-1975`: `SUBSCRIBE` serving path resolving bounded `Start::Key` / `Start::Time` queries and emitting `SUBSCRIBE_DROP(Permanent)` for empty spans.

### Implementation steps

1. **Proven-boundary `Kind::Skipped` resolution in `rattle/group_cache` (`resolve::time` and `resolve::oldest`):**
   - Update `rattle/group_cache/src/resolve.rt` (`View::answer`, `resolve::oldest`, `resolve::time`) and its Rattle specs/proofs so:
     - `resolve::oldest` advances past or negatively answers cached `Kind::Skipped` spans starting at `floor == 0` (continuing to the next proven group, `Lookup::Ended`, or `Lookup::Skipped` past the skipped key) without asking upstream.
     - `resolve::time(t)` advances past or negatively answers cached `Kind::Skipped` spans ONLY at a proven boundary: specifically when `floor == 0` or when a cached `below` group with an explicit `GROUP_END` `< t` links directly into the `Kind::Skipped` span, proving no uncached earlier group can span `t` (`AGENTS.md` cache soundness).
     - Any unanchored `Kind::Skipped` span (where an uncached earlier group might still cover `t`) MUST continue returning `Lookup::Miss` and asking upstream.
2. **Map the proven skip result in `rattle/fetch_coalesce` (`clip::begin`):**
   - Update `rattle/fetch_coalesce/src/clip.rt:100-113` and its proofs so `clip::begin` maps the new `shard.lookup_time` result onto `Begin` cleanly (e.g., advancing past a proven skipped key to `Begin::At(next)` or `Begin::Nowhere` when the proven skipped span reaches `end`, rather than falling through to `Begin::Ask` for the already-proven skipped range). Keep `clip::piece` (`:79-96`) untouched unless a new `Lookup` variant requires alignment.
3. **Verify `FetchHandler` permanent empty-span drops in `rattle/moq_lite08` & `rs/moq-net`:**
   - Confirm `rattle/moq_lite08/src/serve.rt:1935-1975` and `FetchHandler` allow a publisher serving sparse point-event tracks (`Start::Key(t0)..End::Key(t1)` or proven-boundary `Start::Time`) to emit `SUBSCRIBE_DROP(Permanent)` for empty bounded queries so transit relays record `Kind::Skipped` cleanly via `Shard::skip`, while retryable drops (`Gone` / transient failures) remain uncached.
4. **Proofs, tests, and negative controls:**
   - Prove the updated soundness invariants in `rattle/group_cache` and `rattle/fetch_coalesce` via `snek prove --write && snek prove --check && snek upload --check`.
   - Add tests in `rattle/cache_cases` and `rattle/lite08_cases` (and end-to-end `FetchHandler` relay tests in `rs/moq-net`):
     - Positive cases: repeated quiet-window proven-boundary `Start::Time` queries (both `floor == 0` and explicit-end `below` group linked to `Kind::Skipped`), `Start::Oldest` past a leading `Kind::Skipped`, and end-to-end `FetchHandler` `Start::Key(t0)..End::Key(t1)` queries achieve **zero origin misses** on cache hits within `max_age`.
     - Negative controls: (a) removing the `resolve::time` / `resolve::oldest` / `clip::begin` `Kind::Skipped` advancement causes repeated origin misses on the proven-boundary `Start::Time` and `Start::Oldest` quiet-window tests, and (b) an unanchored `Kind::Skipped` interval with no `floor == 0` and no explicit-end `below` group MUST still miss to upstream (proving soundness is never weakened).
   - Run `just rattle`, `just rattle-rust`, `just rs fast moq-net`, and `just ci`.

Public API: none (or additive `FetchHandler` empty-span permanent-drop helper only if missing after `cutover-rs.md`). Wire: none.

## Role

- advice - Rattle MIR cache-soundness proofs in `rattle/group_cache` and `rattle/fetch_coalesce`

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - cuts `rs/moq-net` and `FetchHandler` over to Rattle `group_cache`, `fetch_coalesce`, and `moq_lite08`

## Closes

- [#15270](https://github.com/moq-dev/moq/issues/15270)

## Hosts

- linux - `snek prove --write` / `--check`, `snek upload --check`, and `just rattle` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
