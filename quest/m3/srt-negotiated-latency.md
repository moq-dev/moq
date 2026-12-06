# [S] Size moq-srt export delay from negotiated TSBPD latency

## Goal

`moq-srt` `Play::accept` and `Client::publish` pass the SRT handshake's negotiated send TSBPD latency (clamped at the existing minimum floor) into `ts::Options::latency` instead of the locally configured `Config::latency`, so a peer requesting a longer receive latency gets a matching MPEG-TS export delay.

Non-goals: changing public `moq-srt` config types or wire protocols.

## Plan

Follow-up of [moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185) (`srt-fork`), tracked in [moq-dev/moq#10342](https://github.com/moq-dev/moq/issues/10342).

Steps:
- Pass the connection's negotiated send latency into `ts::Options::latency` in `Play::accept` (`rs/moq-srt/src/server.rs`) and `Client::publish` (`rs/moq-srt/src/dial.rs`), keeping `MIN_DELAY` in `rs/moq-srt/src/ts.rs`.
- Remove unused `Pending::latency` and `Client::latency` fields if nothing else reads them.
- Add an end-to-end test where a caller requests a longer latency than the server and verify the export delay follows the negotiated value.

Public API: none. Wire: none.

## Required

- [The SRT stack lives in kodecs as kodecs-srt](/quest/m3/srt-fork.md) - exposes negotiated TSBPD latencies on the SRT driver connection

## Closes

- [#10342](https://github.com/moq-dev/moq/issues/10342)
