# [S] Remove ietf::SetupAccept uni HoL blocking, fix JS IETF teardown, and drain kixel-net GOAWAY

## Goal

Eliminate sequential early-uni-stream head-of-line blocking during Rust IETF SETUP, fix JS IETF error-code collapse and teardown leaks, and drain peer GOAWAY streams to FIN in `kixel-net`.

## Plan

Verified state on `main`:
- `rs/moq-net/src/ietf/session.rs:736-788`: unlike `lite::SetupAccept` (`rs/moq-net/src/lite/session.rs:82-135`, which polls early uni `Reader`s concurrently), `ietf::SetupAccept` accepts one uni stream at a time into `SetupStep::Peek(reader)` and blocks on `ready!(reader.poll_varint_peek(waiter))` before accepting subsequent uni streams. A single silent or packet-lost early uni stream HoL-blocks SETUP until handshake timeout.
- `js/net/src/ietf/connection.ts:463-480,566-578,753-766`: `#runBidis()` collapses every bidi error into `stream.abort(new Error("bidi stream error"))` (losing typed `StreamError` codes); `#spawnUni` does not track in-flight uni promises for drain on close; `#close()` does not explicitly abort `#subscriber` tracks with the fatal error.
- `rs/kixel-net/src/link/driver.rs:544-577`: `Core::poll_goaway` stops polling `self.left` once `self.goaway.going_away().is_set()`, retaining the reader in `Core` until link teardown and never checking for protocol-violating trailing bytes after GOAWAY.

Implementation:
- **Rust `ietf::SetupAccept` (`rs/moq-net/src/ietf/session.rs`)**: poll accepted early uni streams concurrently (mirroring `lite::SetupAccept`'s bounded vector of pending readers) so one silent early uni stream cannot block a subsequent SETUP stream from completing. Keep non-core IETF work minimal per `AGENTS.md`.
- **JS IETF connection teardown (`js/net/src/ietf/connection.ts`)**: pass the actual error (preserving `StreamError` codes) to `stream.abort(err)` in `#runBidis`, track `#spawnUni` promises in a `#unis` set drained during teardown, and abort `#subscriber` tracks with the fatal close error in `#close()`.
- **Rust `kixel-net` GOAWAY drain (`rs/kixel-net/src/link/driver.rs`)**: after decoding peer GOAWAY, continue polling `self.left` for clean EOF, returning a protocol violation on any trailing bytes and dropping the reader once FIN arrives.

Verification:
- Deterministic unit tests covering:
  - `moq-net` IETF: an idle early uni stream opened before SETUP does not prevent SETUP on a second uni stream from completing promptly.
  - `js/net` IETF: bidi errors preserve typed `StreamError` codes, teardown drains tracked uni tasks, and `#close()` aborts active subscriber tracks.
  - `kixel-net`: trailing bytes on a peer GOAWAY stream fail the link with a protocol violation, and clean FIN drops the reader.
- Run `quest gate cargo test -p moq-net -p kixel-net` and `quest gate just js test`.

Public API: none. Wire: none.
