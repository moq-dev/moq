# [S] Scope MoqServer abandoned-bind settlement by actual bound port

## Goal

Eliminate the unbounded process-global `ABANDONED_BINDS` vector and cross-server head-of-line blocking `SETTLE_LOCK` introduced in [#14928](https://github.com/moq-dev/moq/pull/14928) (`rs/moq-ffi/src/server.rs:119-160`), scoping abandoned-bind settlement by the server's actual bound port (so both `:0`-then-`local_addr()` rebinds and cross-address overlapping binds like `[::]:P` <-> `127.0.0.1:P` remain race-free) while pruning completed receivers and skipping settlement for incoming ephemeral (`:0`) requests.

Non-goals: reverting `MoqServer::listen(config)` back to two-phase `MoqServer::new` + `listen()`, changing any FFI or language-wrapper public signatures, or changing `moq-tokio` bind behavior.

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` 24h PR audit):
- ✅ Fix `ABANDONED_BINDS` / `SETTLE_LOCK` in `rs/moq-ffi/src/server.rs` in `0.23` so normal RAII server drops do not accumulate unbounded oneshot receivers and unrelated or ephemeral (`:0`) binds never block behind another server's shutdown, while preserving every existing rebind guarantee (including `server_drop_releases_the_bound_port`).

### Evidence

- `rs/moq-ffi/src/server.rs:119-160`:
  - `Listening::drop` pushes every dropped server's `abandoned: oneshot::Receiver<()>` into a process-global `OnceLock<Mutex<Vec<oneshot::Receiver<()>>>>` (`ABANDONED_BINDS`).
  - Receivers are only drained when another `MoqServer::listen()` call runs `settle_abandoned_binds()`, which acquires a single process-global `SETTLE_LOCK` and awaits every abandoned server across the entire process.
  - Consequence 1 (leak): dropping `MoqServer` instances via normal RAII (without explicit `close()`) grows `ABANDONED_BINDS` without bound until a subsequent `listen()` call occurs.
  - Consequence 2 (head-of-line blocking): calling `MoqServer::listen` on an ephemeral port (`127.0.0.1:0`) or a different explicit port stalls behind any unrelated server that is still releasing sockets.
- `rs/moq-ffi/src/test/server.rs:74-98` (`server_drop_releases_the_bound_port`): binds `"127.0.0.1:0"`, reads `let addr = server.local_addr()`, drops `server`, and immediately calls `MoqServer::listen(addr)`. Therefore every bound server, including one originally configured with `:0`, must register its actual resolved port (`local_addr().port()`), while only *incoming* requests whose requested port is `0` skip waiting.

### Steps

1. **Key abandoned-bind tracking by actual bound port (`rs/moq-ffi/src/server.rs`):**
   - Key pending abandoned-bind receivers in a `HashMap<u16, Vec<oneshot::Receiver<()>>>` by port number:
     - For a bound `Listening` server dropped without `close()`, record its `abandoned` receiver under `local_addr.port()` (covering `:0` servers whose assigned port a caller may immediately rebind, and naturally covering overlapping addresses like `[::]:P` and `127.0.0.1:P` on port `P`).
     - For a constructor dropped mid-bind (`BindGuard`), record its `closed` receiver under the requested explicit port (`bind.port()`, skipping only if the mid-bind request was `:0` and never surfaced a `local_addr()` to any caller).
   - In `MoqServer::listen`, resolve the requested port (`0` when `config.bind` is ephemeral `:0`; explicit `port` otherwise, defaulting to `443` when `config.bind` is `None`). If the requested port is `0`, skip settlement completely; otherwise await only the receivers registered under that exact port (using per-port serialization or re-inserting via `AbandonedBindGuard` on task cancellation).
   - On every insert and settle, prune receivers whose sender has already fired/closed (`try_recv().is_ok()` or `Err(TryRecvError::Closed)`) and remove empty map buckets so steady-state memory stays bounded to actively closing servers only.
2. **Add targeted regression tests in `rs/moq-ffi/src/test/server.rs`:**
   - Keep `server_drop_releases_the_bound_port` (`127.0.0.1:0` -> `local_addr()` -> drop -> immediate rebind) and `server_listen_dropped_mid_start_rebinds_immediately` passing.
   - Add a test proving a slow-closing server on port A does not block `MoqServer::listen` on port B or `:0`.
   - Add a test proving `[::]:P` -> drop -> `127.0.0.1:P` (or vice versa) settles cleanly on the shared port key.
   - Add a test proving that dropping many `MoqServer`s without explicit `close()` leaves zero retained entries in the abandoned-bind map once their shutdown tasks finish and pruning runs.
3. **Verify:**
   - Run `just rs test -p moq-ffi`, `just py test`, `just c check`, `just cpp check`, `just check`, and `just ci`.

Public API: none. Wire: none.

## Related

- [#14928](https://github.com/moq-dev/moq/pull/14928) - PR that introduced `MoqServer::listen` and `ABANDONED_BINDS`
