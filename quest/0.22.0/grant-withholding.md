# [L] Withhold broadcasts outside the session publish grant

## Goal

When a session's publish grant does not cover a broadcast published on its
origin, hold back only that broadcast while keeping the connection up and
logging an error naming the broadcast, in both Rust (`moq-net`) and JS
(`@moq/net`). The `moq` CLI exits non-zero naming the broadcast when an
explicit publish broadcast is uncovered, and logs a warning while keeping
playback/export running when only optional `--echo` viewer feedback is
uncovered.

Non-goals: CLI `--listen` grant errors (tracked separately in
[#12949](https://github.com/moq-dev/moq/issues/12949)), changing how a grant
shrink withdraws previously admitted broadcasts, or adding a separate grant
check inside `@moq/watch`'s `Echo`.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` of
[#12913](https://github.com/moq-dev/moq/issues/12913) and
[#12918](https://github.com/moq-dev/moq/issues/12918)): ✅ hold back only the
uncovered broadcast, keep the connection up, log an error naming the broadcast
in both Rust and JS, and make `moq` CLI exit naming the broadcast (rejected:
closing the session without reconnecting; fixing only the CLI).

Decided 2026-12-22 (maintainer, `/quest-import`): ✅ in `moq` CLI, warn and
keep playing/exporting when only optional viewer feedback (`--echo`) is
uncovered; exit non-zero naming the broadcast when an explicit publish
broadcast is uncovered.

Decided 2026-12-22 (maintainer, `/quest-import`): ✅ fold
[#12918](https://github.com/moq-dev/moq/issues/12918) into this quest: library
withholding already covers `@moq/watch` `Echo` (`js/watch/src/echo.ts:86-101,127-130`)
under a view-only token without needing a separate grant check in `Echo`.

Outbound announcement filtering already withholds uncovered broadcasts in both
Rust (`rs/moq-net/src/lite/publisher/routed.rs` `Answer`,
`AnnounceRun::permitted` in `rs/moq-net/src/lite/publisher.rs:1187`,
`Namespaces::permitted` / `offer` in `rs/moq-net/src/ietf/publisher.rs:1287,4248`)
and JS (`js/net/src/lite/publisher.ts:1213`, `js/net/src/ietf/publisher.ts:2173`),
already tested in `rs/moq-net/src/lite/publisher/announce_test.rs:183`,
`js/net/src/lite/publisher.test.ts:5940`, and
`rs/moq-net/tests/integration/auth.rs:629`. Today's session close is isolated to
dialing non-link sessions (`rs/moq-net/src/lite/publisher.rs:295-298`,
`rs/moq-net/src/ietf/session.rs:410`).

- **Rust `moq-net`**: in `Enforce` (`rs/moq-net/src/lite/publisher.rs:765-797`),
  `EnforceGrant` (`rs/moq-net/src/ietf/session.rs:1819-1858`), and shared
  `crate::auth::Enforce` (`rs/moq-net/src/auth.rs:3339-3435`), log an error
  naming the broadcast instead of closing the session, and keep polling across
  the session's lifetime:
  - Preserve the wait for unanswered tokens (`Gate`) so a broadcast published
    while a non-empty token is pending never logs a false error.
  - Track withheld broadcasts so repeated `Update` events do not spam logs, and
    clear withheld state when a broadcast ends (`End` / `Offline`).
  - When a later refreshed token widens the grant to cover a withheld broadcast,
    let the publisher's existing regrant path announce it and promote the path
    to admitted/live in `Enforce` so a later grant shrink retracts it normally
    without logging it as a new unauthorized publish.
- **JS `@moq/net`**: apply the same change in `enforceGrant`
  (`js/net/src/auth_session.ts:1355,1436-1446`, called from
  `js/net/src/lite/publisher.ts:3921` and `js/net/src/ietf/publisher.ts:2139`):
  log `console.error` naming the broadcast without calling `quic.close`, keep
  the unanswered-token wait (`auth?.ready`), avoid repeated logs while withheld,
  and wake on grant changes while any broadcast is withheld so a refreshed token
  promotes and announces it.
- **`moq` CLI (`rs/moq-cli`)**: read the connection's grant via
  `Connection::auth()` (`rs/moq-tokio/src/connection.rs:1261`) once setup and
  pending tokens settle:
  - Exit non-zero naming the broadcast when an explicit publish broadcast
    (`import` stages in `rs/moq-cli/src/main.rs` and `transcode` output in
    `rs/moq-cli/src/transcode.rs`) is outside the publish grant.
  - When only optional viewer feedback (`--echo` in `play` or `export`,
    `rs/moq-cli/src/report.rs`) is outside the publish grant, warn naming the
    feedback path and keep playing/exporting.
- **Tests**:
  - Update Rust integration tests pinning the old close
    (`rs/moq-net/tests/integration/auth.rs:589-625,674-790,1965-1987,2045-2068,2730-2750`,
    including `a_broadcast_published_before_the_grant_is_checked` and the
    `still-bad` cases) and JS tests (`js/net/src/auth.test.ts:310-350`,
    `js/net/src/auth_session.test.ts`)
    to verify the session stays up, uncovered broadcasts are withheld while
    covered siblings cross, unanswered tokens do not log prematurely, and a
    later refreshed token announces a previously withheld broadcast.
  - Add a `#12918` regression test for `@moq/watch` with `Echo` under a
    view-only token: one dial (no reconnect loop), session stays up, `.echo`
    is withheld, and all video frames play.
  - Add `moq-cli` tests covering explicit publish exit vs `--echo` warning on
    an insufficient grant.
  - Update `test/interop/interop.sh:311,2390-2465` (`enforces_grant` /
    `check_denied`) for withholding + error logs (and `rust` CLI exit), and run
    `just test interop --all`.
- **Docs & draft** (update in the same PR per Rust/JS/draft parity):
  - `doc/concept/moq-lite.md:270`, `doc/lib/rs/moq-net.md:36`,
    `doc/lib/js/net.md:70`, and `drafts/draft-lcurley-moq-lite.md:254`:
    document withholding + error logging instead of closing with `UNAUTHORIZED`
    while preserving the unanswered-token wait rule.
  - `doc/bin/cli.md:629` and `doc/bin/relay/auth.md:182`: update both quick-start
    examples to sign `--publish alice.hang` and document CLI exit vs `--echo`
    warning on uncovered broadcasts.

Public API: none (behavior fix). Wire: none (draft prose update only; wire
format unchanged).

## Closes

- [#12913](https://github.com/moq-dev/moq/issues/12913)
- [#12918](https://github.com/moq-dev/moq/issues/12918)

## Related

- [Show LIVE in moq-publish-ui only when announced, granted, and encoding](/quest/0.22.0/publish-ui-live-badge.md) - reads the session grant directly in the UI badge once ungranted publishes stop closing the connection
