# [M] A JS reader reaches a JS publisher through a Rust origin on lite-07

## Goal

Interop's `js-peers` step passes `stream_limits::javascript_over_websocket`
again: the JS reader in `test/stream-limits/client.ts` resolves the JS
publisher's `limits` broadcast through the Rust `moq_tokio` origin over
WebSocket on the default `moq-lite-07` and reads all 200 tracks, instead of
failing with `Stream: unroutable` (code 54).

## Plan

Found in scheduled Interop [47544385080](https://github.com/moq-dev/moq/actions/runs/47544385080)
(`4225487400`, 12-05). 12-04's run (`80db6dacda`) passed it in the old
`stream-limits` step. It fails in 0.13 s, every run:
`nix develop --command bash sh/local.sh cargo nextest run --locked -p moq-tokio
--test integration --run-ignored only -E
'test(=stream_limits::javascript_over_websocket)'` (after
`uv run --no-project python sh/js/install.py frozen`). A `git bisect` from
`80db6dacda` landed on `0681f842db`,
[moq-dev/moq#10595](https://github.com/moq-dev/moq/pull/10595) ("finalize
moq-lite-07 and make it the default").

The error comes from `absent` in `js/net/src/origin.ts`: the reader's
`origin.request(path)` reports absence once discovery of its path has synced
without a route, as Rust's request does. So on lite-07 the reader's session
syncs discovery before the publisher's announce reaches it through the relay,
or the relay never forwards it. The publisher's route is created `hidden` and
announced before it connects, but removing `hidden` still fails, so hiding is
not the cause. Find which side breaks the rule that a synced discovery
includes every announce the relay already holds:

- the Rust relay's announce stream to the reader (does it send the publisher's
  `active` before the sync marker on lite-07?), or
- the JS subscriber's handling of the lite-07 final announce stream (does it
  treat the sync as complete before applying the announces that precede it?).

Fix that side, mirror it in the other language if both share the rule
(Cross-Package Sync), and update `drafts/draft-lcurley-moq-lite.md` if the
announce stream's wire meaning changes. Run `just test js-peers` and
`just test interop --all` afterwards, since a browser on lite-07 talking to a
Rust relay is the default deployment.

Public API: none expected. Wire: none expected.

## Related

- [A JS relay copy refills what it evicted](https://github.com/moq-dev/moq/pull/10626) -
  planned in the 12-04 triage, the other `js-peers` failure
