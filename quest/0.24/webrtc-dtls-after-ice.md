# [S] Bump str0m past 0.26 and drop its workarounds

## Goal

`moq-webrtc` runs on the first `str0m` release after 0.26.0 carrying all five
merged upstream fixes (`str0m#1183`, `#1187`, `#1207`, `#1217`, `#1249`) with
`rind-str0m` supplying the crypto provider's random source, every superseded
workaround in `moq-webrtc` is deleted (or documented where a piece must stay),
and DTLS starts only once ICE has an outbound address so late ICE nomination
near the 30 s deadline still completes DTLS while a never-connecting session
ends with `IceTimeout`.

## Plan

`str0m`'s `main` has five merged fixes that `moq-webrtc` currently works around
or waits on, none of which is in `0.26.0`:

- **[str0m#1217](https://github.com/algesten/str0m/pull/1217) (DTLS starts when ICE has an outbound address):**
  solves DTLS-after-ICE upstream. Drop [moq-dev/moq#7379](https://github.com/moq-dev/moq/pull/7379)'s
  pre-connection `RtcError::Dtls` to `Error::Timeout` remapping in
  `Error::output` (`rs/moq-webrtc/src/ice/agent.rs`) and its `PreIceTimeout`
  expectation in `rs/moq-webrtc/src/ice/agent/model.rs` if nothing else needs
  it. Keep the paused-clock tests from the original plan (decided 2026-10-30
  and 2026-10-31): ICE nominating at 29 s still completes DTLS, and a DTLS
  failure after ICE connects still reports a DTLS error (`ice::Error::Rtc` or
  the [typed handshake timeout](/quest/0.24/webrtc-dtls-timeout.md)), not
  `Timeout` (`IceTimeout`).
- **[str0m#1183](https://github.com/algesten/str0m/pull/1183) (port-0 data channel outside BUNDLE answered rejected with SCTP off):**
  simplify `refuse` in `rs/moq-webrtc/src/sdp.rs:161` for data channels so it
  no longer has to strip `m=application` sections out of the offer and splice
  them back into the answer if narrowing them to port 0 outside BUNDLE works
  directly. `refuse` in `rs/moq-webrtc/src/sdp.rs:161` still has to drop
  surplus audio and video sections (`Lines::FirstOfKind`) and unknown media
  kinds such as `m=text`.
- **[str0m#1187](https://github.com/algesten/str0m/pull/1187) (candidates go on the first enabled section in the BUNDLE group):**
  delete `candidates_on_accepted` in `rs/moq-webrtc/src/sdp.rs` and keep its
  regression test (`candidates_skip_a_rejected_first_section`).
- **[str0m#1249](https://github.com/algesten/str0m/pull/1249) (full ICE schedules its first check at once, including facing an ICE-lite peer):**
  delete the initial `Input::Timeout` call in `Agent::with_raw_packets`
  (`rs/moq-webrtc/src/ice/agent.rs`, called by `Agent::new`) if its ICE-lite
  test still passes, confirming that anything signaling produced is still
  drained.
- **[str0m#1207](https://github.com/algesten/str0m/pull/1207) (random identifiers come from the crypto provider):**
  `Cargo.toml` builds `str0m` with `default-features = false` (omitting the
  `fastrand` fallback), so bump `rind-str0m` to a release that supplies the
  random source and ensure it is installed before `str0m`'s first draw.

For any workaround above that still has to stay after upgrading, leave a brief
comment explaining why.

Public API: none. Wire: none.

## Waiting

- algesten/str0m: a release after `0.26.0` containing `#1183`, `#1187`, `#1207`, `#1217`, and `#1249` is published (check `gh release list -R algesten/str0m --limit 5`)
- kixel-ai/rind: `rind-str0m` supplies `str0m`'s crypto-provider random source for `str0m#1207` and is published for the new `str0m` release (check `Cargo.toml` / `crates.io` for `rind-str0m`)

## Closes

- [#13701](https://github.com/moq-dev/moq/issues/13701)

## Related

- [A typed DTLS handshake timeout error](/quest/0.24/webrtc-dtls-timeout.md)
- [Report approved upstream bugs](/quest/0.24/upstream-reports.md)
