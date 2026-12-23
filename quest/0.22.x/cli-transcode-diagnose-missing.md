# [XS] Diagnose unannounced source broadcast in moq transcode

## Goal

`moq transcode --broadcast <name>` promptly logs a diagnostic warning (with
nearby broadcast suggestions when available) if the source broadcast is not
announced after connecting, instead of waiting silently after `connected`.

Non-goals: changing `moq transcode` CLI flags, making `transcode` exit on an
unannounced source (it keeps waiting for the source, matching `export` and
`play`), or changing public APIs.

## Plan

Decided 2026-12-22 (afk, /quest-afk): plan adding missing-source diagnosis to
`moq transcode` in `0.22.x` by reusing `follow::diagnose` from
[moq-dev/moq#13104](https://github.com/moq-dev/moq/pull/13104) (alternatives:
fold into PR `#13104` directly; leave `transcode` silent).

Verified locations (`rs/moq-cli/src/transcode.rs:290-297,335-336`):

- `transcode::run` currently builds `net.client(&moq)?`, attaches `publish` and
  `remote`, immediately `.await`s `.connect(url)`, and runs `Following::run`,
  which waits in `follow::Follower::next` with no diagnostic when the source
  path is not announced.
- Note that [moq-dev/moq#13071](https://github.com/moq-dev/moq/pull/13071) also
  edits `transcode::run` around `dialing` (`Connecting`) and `tokio::select!`
  for publish-grant checks; merge cleanly with it if it lands first.

Steps:

1. **Keep the client and `Connecting` handle in `transcode::run`:** build the
   base `client = net.client(&moq)?` before attaching `publish`/`remote` (so
   the clone passed to `follow::diagnose` can open its short listing session
   cleanly without the long-lived session's origins) and keep the `Connecting`
   handle from `.connect(url.clone())`.
2. **Run `follow::diagnose` beside `Following::run`:** call
   `crate::follow::diagnose(remote.consume(), source_path.clone(), dialing.clone(), client, url)`
   from [moq-dev/moq#13104](https://github.com/moq-dev/moq/pull/13104)
   concurrently with `Following::run` (via `tokio::select!`, since
   `follow::diagnose` warns once and then pends forever, so it drops cleanly
   when `Following::run` ends).
3. **Verify:** add a test covering `transcode` against a relay where the source
   is not announced (confirming the "`<name>` is not announced; waiting"
   warning with nearby suggestions), where it is announced (no warning), and
   where it appears later. Run `cargo test -p moq-cli` and `just ci`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: https://github.com/moq-dev/moq/pull/13104 to merge, which adds `follow::diagnose` in `rs/moq-cli/src/follow.rs`

## Closes

- [#13109](https://github.com/moq-dev/moq/issues/13109)

## Related

- [moq-dev/moq#13104](https://github.com/moq-dev/moq/pull/13104) - introduces `follow::diagnose` for `export`, `play`, and `fetch`
- [moq-dev/moq#13071](https://github.com/moq-dev/moq/pull/13071) - also edits `rs/moq-cli/src/transcode.rs` `run()` around `Connecting` and `tokio::select!`
