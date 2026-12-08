# [S] Fix host-load timeout in moq-rtmp a_play_stays_on_its_identity_until_the_route_dies

## Goal

`moq-rtmp`'s `a_play_stays_on_its_identity_until_the_route_dies` (`rs/moq-rtmp/src/server.rs:3300-3356`) passes reliably under CPU contention without depending on wall-clock `host_time()` and real loopback TCP deadlines, while ruling out any real startup/export race and never raising timeouts or adding retries.

## Plan

Auto-planned 2026-12-07 from [moq-dev/moq#11118](https://github.com/moq-dev/moq/issues/11118) under the [questline](/quest/README.md) test-flake policy. Placed in [test-flakes-6](/quest/0.22.x-later/test-flakes-6/README.md) because it was observed during a local `just check` run on [moq-dev/moq#9598](https://github.com/moq-dev/moq/pull/9598).

Verified state on `main`:
- `rs/moq-rtmp/src/server.rs:3300-3356` calls `kio::clock::host_time(); // real TCP sockets`, binds `127.0.0.1:0`, connects `play_client` (`server.rs:3050-3067`) over loopback TCP, and panics at lines 3322-3324 (`kio::clock::timeout(Duration::from_secs(5), media.recv()).await.expect("no media")`).
- `play_client` (`server.rs:3061-3063`) silently returns on `Ok(0) | Err(_)`, hiding any unexpected socket error or early EOF behind the 5 s `no media` timeout.
- Neighboring `play_client_first_status` (`server.rs:3069`) is already generic over `<S: Stream>`.

Steps:
- Follow [test-flakes-6](/quest/0.22.x-later/test-flakes-6/README.md) rules: reproduce under single-core `taskset` or injected delay (never load the shared host CPU), surface early EOF/socket errors in `play_client`, check whether there is a real startup race between publishing the broadcast and `Export::new`, and move the test off real TCP/`host_time()` onto an in-memory duplex `Stream` under virtual time if real sockets are unnecessary.

Public API: none. Wire: none.

## Closes

- [#11118](https://github.com/moq-dev/moq/issues/11118)
