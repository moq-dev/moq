# [S] Replace panicking Writing deref and tokio::sync Retire in moq-transcode

## Goal

Eliminate the panicking `Deref`/`DerefMut` wrapper `Writing(Option<moq_net::group::Producer>, u64)` in `moq-transcode` (`rs/moq-transcode/src/rung.rs`) by modeling unclaimed vs open live groups as a typed enum (and using an owned `Producer` directly on the fetch path), and replace `Retire` and `finishing`'s `tokio::sync::watch` channels with `kio` so `moq-transcode` removes `tokio::sync::watch` in favor of `kio` per `rs/AGENTS.md`.

Non-goals: any public API or wire change (`just api-diff --deny` passes); changing transcode session admission, fill draining, or warm-pool design (covered by `/quest/0.23/transcode-warm-pool.md`).

## Plan

1. **Replace `Writing(Option<Producer>, u64)` and its panicking `Deref`/`DerefMut`** (`rs/moq-transcode/src/rung.rs:149,219-258,1047-1075,1118-1152,1208-1232`):
   - `Writing` wraps `Option<moq_net::group::Producer>` and implements `Deref`/`DerefMut` with `.expect("owned group")` (`rung.rs:248-258`), creating a latent panic if any caller dereferences an unclaimed `Writing(None, start)`. Meanwhile `Live::current` wraps it in a second `Option<Writing>` (`rung.rs:149`), and `Video::fetch` (`rung.rs:1118`) wraps a guaranteed-open `Producer` in `Writing(Some(output), key)` solely to reuse `close`/`abort`.
   - Replace `struct Writing` with `enum Writing { Unclaimed { start: u64 }, Open(moq_net::group::Producer) }` for `Live::current` (keeping `close(self, end)` and `abort(self)` on `Writing` and matching explicitly in `claim_drain` instead of `output.0.is_some()` + deref).
   - In `Video::fetch` (`rung.rs:1118-1152`), hold `moq_net::group::Producer` directly without `Writing` and call a small `close_group(group, end)` helper (matching `Writing::close`), deleting `impl Deref` and `impl DerefMut` completely.
2. **Replace `Retire` and `finishing` `tokio::sync::watch` channels with `kio`** (`rs/moq-transcode/src/rung.rs:68-90,590-650`, `rs/moq-transcode/src/pipeline.rs:172-175`, `rs/moq-transcode/src/audio.rs:18,154,162,312`):
   - Back `crate::rung::Retire` with `kio::Consumer<bool>` (and its sender with `kio::Producer<bool>`), replacing `tokio::sync::watch::channel(false)` / `wait_for(|r| *r)` / `*self.0.borrow()` with `kio` channel/wait semantics (preserving "dropped sender counts as fired" semantics cleanly).
   - Replace the local `finishing` `tokio::sync::watch::channel<Option<Ended>>` in `rung.rs` (`rung.rs:590-665`) with `kio::Producer<Option<Ended>>` / `kio::Consumer<Option<Ended>>`.
   - Keep `tokio::sync::Semaphore` only if `crate::Sessions` / `OwnedSemaphorePermit` still requires it, or remove any unused `tokio::sync::watch` imports and shrink `sh/rs/tokio_sync.allow` entries when present.

Verify:

- All `moq-transcode` unit and integration tests (video live + fetch claim races, audio rungs, ladder retirement and drain) pass unchanged.
- Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Related

- [Ratchet Rust lint checks](/quest/0.22.x/agent-prose/rust-lint-ratchets.md) - tracks shrinking `tokio::sync` usage in library crates
- [Collapse moq-watch parallel tokio::sync channels onto kio and drop tokio-util](/quest/0.22.x/moq-watch-collapse-tokio-sync-to-kio.md) - parallel `tokio::sync` -> `kio` cleanup in `moq-watch`
- [Transcode warm encoder pool](/quest/0.23/transcode-warm-pool.md) - orthogonal `0.23` transcode work
