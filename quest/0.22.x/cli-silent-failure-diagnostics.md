# [M] Diagnose unannounced broadcasts, wrong import formats, and listener grants in moq CLI

## Goal

Fix all three silent-failure modes in `moq` CLI so each produces a prompt
message naming the problem and likely fix:
1. Unannounced/mistyped broadcast names: `moq fetch` fails promptly once
   initial announcements sync (saying the name is "not announced", never "does
   not exist", with nearby visible-name suggestions) unless `--wait` is passed,
   and long-lived waiting commands (`export`, `play`, and `fetch --wait`) log
   the same diagnostic once synced instead of sitting silently after
   `connected`.
2. Wrong stdin container format on `import`: fail promptly on both live and
   finite streams when the opening bytes fail to sync or declare a track, naming
   the likely format and matching `import <format>` subcommand.
3. `moq --listen` reporting a wider grant than the token or listener allows:
   ensure clients receive their real effective grant (respecting both the token
   and the directions the listener actually serves) instead of
   `publish=[""] subscribe=[""]`.

Non-goals: changing how `moq-net` handles publishing outside a client's grant
(tracked in `#12913`), or breaking on-demand (unannounced) broadcasts that
answer `consume_broadcast` directly.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` for `#12949`):
- ✅ Make `moq fetch` fail promptly when a broadcast name is not announced
  unless an explicit `--wait` flag is passed (rejected: keeping `fetch` waiting
  by default).
- ✅ Say "`<name>` is not announced" (never "does not exist", because on-demand
  names aren't announced) and restrict nearby-name suggestions strictly to names
  the session's token can already see.

Steps:
- **1. Mistyped / unannounced broadcast names**:
  - `rs/moq-cli/src/fetch.rs:19-31,88-175`:
    - Add `--wait` to `fetch::Args`.
    - Keep the direct `conn.consume_broadcast(path)` probe
      (`rs/moq-cli/src/fetch.rs:148-156`) first so on-demand broadcasts and
      peers that send no announcements keep working unchanged.
    - Keep the existing broadcast-scoped origin (`Prefixes::from(scope)` at
      `rs/moq-cli/src/fetch.rs:94`) for the primary lookup: `Prefixes` reduces
      nested prefixes so combining `""` with `.stats/...` would collapse to
      `{""}` and lose hidden paths, and an upfront root subscription would pull
      the whole visible listing on every successful fetch.
    - When the direct probe misses, drain `following.poll_available` then check
      `following.poll_synced` (`rs/moq-net/src/model/follow.rs:171`, matching
      `rs/moq-relay/src/web.rs:1171-1174`, which is safe in `fetch` because
      `setup` at `fetch.rs:103` already awaits the connected session before
      following):
      - Only on that miss, and only when the requested broadcast has no hidden
        `.` segment, query visible announcements through a separate root-scoped
        lookup bounded by the same `deadline` (enforced by the session's token
        so only names the token can already see are ever returned) to collect
        nearby suggestions (for example suffix matches like `cam.hang` for
        `cam`, or small edit distance).
      - Without `--wait`: fail promptly with "`<name>` is not announced",
        listing any nearby visible names and hinting at `--wait`.
      - With `--wait`: log "`<name>` is not announced; waiting" (with any
        nearby visible names) once synced and keep waiting on
        `following.available()` until the deadline.
    - Update `doc/bin/inspect.md:61-62`, `doc/bin/cli.md`, and
      `rs/moq-cli/MIGRATE.md` to document `--wait` and the prompt-failure
      behavior when a broadcast is not announced.
  - `rs/moq-cli/src/follow.rs:13-51` (used by `export` and gateway exports,
    which already subscribe with `Prefixes::all()` at `rs/moq-cli/src/main.rs:514`)
    and `play` (`rs/moq-cli/src/main.rs:650-671`, `rs/moq-cli/src/play/`):
    - `OriginConsumerState::sources_synced` (`rs/moq-net/src/model/origin.rs:1483-1491`)
      returns `true` whenever `waiting == 0`, which includes an origin before
      any session attaches, and `spawn_moq` returns while `--connect` is still
      dialing (`rs/moq-cli/src/main.rs:532-533,591-611`).
    - Plumb session readiness (from the `Connecting` handle already passed to
      `spawn_stages` at `main.rs:716`, `spawn_export` at `main.rs:1066`, and
      `run_play` at `main.rs:658`) into the waiting diagnostic so `--connect`
      callers await the first established session before checking `poll_synced`
      and logging "`<name>` is not announced; waiting" with nearby visible
      names once per initial wait.
    - For `--listen`-only invocations (`connection` is `None`, waiting for
      inbound peers), do not emit the "not announced; waiting" log before any
      peer connects; skip the upfront sync check when nothing is dialed (or
      only log after an inbound publisher session connects and syncs without
      announcing the path).
- **2. Wrong input format on stdin `import`**:
  - Today `import ts` (`rs/moq-mux/src/container/ts/import.rs:3070`
    `Framer::next` via `rs/moq-mux/src/container/ts/demux.rs:85`) discards
    non-TS bytes indefinitely on a live stream and on a finite stream exits at
    EOF with `"input ended before it declared a track"`
    (`rs/moq-cli/src/publish.rs:1428`).
  - Add an opening-bytes format sniffer in `rs/moq-cli/src/publish.rs` that
    runs only until the importer reaches sync / declares its first track (then
    disarms with zero steady-state overhead):
    - For `import ts` (`PublishDecoder::Ts`, `TsPrograms`, `TsPassthrough`),
      fail promptly once a bounded opening window (for example 64 KiB, enough
      to absorb a mid-packet start or leading ID3 tag) passes without reaching
      confirmed 188-byte `0x47` TS sync, instead of hanging on a live non-TS
      stream.
    - Sniff well-known magic bytes on that opening buffer (`ftyp`/`styp`/
      `moov`/`moof` at offset 4 -> MP4/fMP4, suggesting `import fmp4` or
      `import mp4`; `FLV\x01` -> suggesting `import flv`; `0x47` at stride 188
      -> suggesting `import ts`; Annex-B `00 00 00 01` / `00 00 01` ->
      suggesting `import h264`; EBML `1A 45 DF A3` -> Matroska/WebM, noting
      stdin import does not support it).
    - Attach the format hint both to the early TS no-sync failure and to any
      pre-track decode or EOF failure (`rs/moq-cli/src/publish.rs:1428`) across
      stdin `import` formats (`ts`, `fmp4`, `mp4`, `flv`, `h264`).
- **3. Listener (`moq --listen`) reporting the real grant**:
  - Root-cause first: reproduce `#12949`'s exact `moq --listen` scenario with a
    restricted token (for example a token scoped to `other` vs unrestricted) on
    both `import` and `export` listeners. In shipped code,
    `Serving::serve_client` (`rs/moq-cli/src/main.rs:226-247`) attaches scoped
    origin handles (`publish` scoped to `token.root` + `token.subscribe.path`,
    `subscribe` scoped to `directions.consume` then `token.root` +
    `token.publish.path`) and leaves `moq-net`'s `DefaultGrant` active without
    calling `request.auth().authorize(...)`. `rs/moq-net/src/lite/session.rs:297-302`
    builds `DefaultGrant`'s `peer_grant` from each attached handle's
    `allowed()` prefixes, EXCEPT when `subscribe` is `None` (a publish-only
    listener such as `moq --listen ... import ts`), where
    `.unwrap_or_else(crate::Prefixes::all)` advertises `publish=[""]`. Also
    verify how `token.root` vs `origin.allowed()` (`OriginScope::relative` at
    `rs/moq-net/src/model/origin.rs:3025`) behaves in the repro so every cause
    of over-reporting `publish=[""] subscribe=[""]` is caught.
  - Fix the grant without widening unserved directions:
    - Do not blindly expose `Lease::preparing(handle, requests, role)`
      (`rs/moq-relay/src/auth.rs:472`): `Refresh` (`rs/moq-relay/src/auth/refresh.rs:175-182`)
      filters only by peer SETUP `role`, not by the CLI listener's `directions`,
      so it would still advertise `token.publish.path` on a publish-only
      `import` listener or `token.subscribe.path` on an `export`-only listener.
    - Instead, in `Serving::serve_client` (`rs/moq-cli/src/main.rs:226-256`),
      compute the exact direction-intersected grant (`publish` cleared to empty
      when `subscribe.is_none()`, otherwise `subscribe.allowed()`; `subscribe`
      cleared to empty when `publish.is_none()`, otherwise `publish.allowed()`,
      intersected with any peer `request.role()`) and apply it via
      `request.auth().authorize(&grant)` (`rs/moq-net/src/auth.rs:756`, already
      public) before `request.ok()` so `DefaultGrant::poll`
      (`rs/moq-net/src/auth.rs:3316`) reports the exact served grant.
    - Also ensure live lease re-checks in `Lease::gateway_ended`
      (`rs/moq-relay/src/auth.rs:622-637`) cannot re-widen an unserved
      direction on `subscribe.is_none()` listeners (where `DefaultGrant`'s base
      `publish` is `Prefixes::all()`): clamp re-authorization to the served
      directions (for example via an internal/crate-private mask or directional
      `supervise` wiring) so both initial auth and re-checks stay exact.

Test:
- Paused-clock and relay tests for `fetch`: unannounced name fails promptly
  with "not announced" and nearby visible names, respects token scope (never
  leaking unauthorized or hidden names), still resolves hidden `.stats/...`
  broadcasts and on-demand broadcasts, and waits when `--wait` is passed; plus
  tests that `Follower` waits for the first established `--connect` session
  before checking `poll_synced` (not firing prematurely during dial) and stays
  quiet on `--listen`-only startup before a peer connects.
- Stdin `import` tests: live (unclosed pipe) and finite fMP4 piped into
  `import ts` fail promptly naming `import fmp4`; TS piped into `import fmp4`
  and FLV piped into `import ts` fail naming the right subcommand; valid TS
  with leading garbage under the opening window still syncs and imports.
- `moq --listen` integration tests with restricted tokens across publish-only
  (`import`), subscribe-only (`export`), and bidirectional listeners (plus a
  live lease re-check): verify the connected client observes the real narrowed
  grant and empty prefixes for any unserved direction, never
  `publish=[""] subscribe=[""]`.

Public API: additive CLI flag (`--wait` on `moq fetch`) and CLI behavior change
(`moq fetch` fails on initial sync when unannounced instead of waiting 30s
unless `--wait` is passed; behavior-only, no Rust public API or wire change).
Wire: none.

## Closes

- [#12949](https://github.com/moq-dev/moq/issues/12949)

## Related

- [moq-dev/moq#12913](https://github.com/moq-dev/moq/issues/12913) - publishing outside a token's grant (sibling CLI grant UX)
