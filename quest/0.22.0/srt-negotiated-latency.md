# [S] Size moq-srt export delay from negotiated TSBPD latency

## Goal

`moq-srt` `Play::accept` and `Client::publish` pass the SRT handshake's negotiated send TSBPD latency (clamped at the existing minimum floor) into `ts::Options::latency` instead of the locally configured `Config::latency`, so a peer requesting a longer receive latency gets a matching MPEG-TS export delay.

Non-goals: changing public `moq-srt` config types or wire protocols.

## Plan

Follow-up of [moq-dev/moq#10185](https://github.com/moq-dev/moq/pull/10185), tracked in [moq-dev/moq#10342](https://github.com/moq-dev/moq/issues/10342). moq-srt's driver exposes the negotiated latencies through `Connection::settings()` and logs them at accept and dial. TSBPD negotiates each direction to the larger of the two sides' requests, so the delay only grows, and only for a peer that asked for more.

Steps:
- Pass the connection's negotiated send latency into `ts::Options::latency` in `Play::accept` (`rs/moq-srt/src/server.rs`) and `Client::publish` (`rs/moq-srt/src/dial.rs`), keeping `MIN_DELAY` in `rs/moq-srt/src/ts.rs`.
- Remove unused `Pending::latency` and `Client::latency` fields if nothing else reads them.
- Add an end-to-end test where a caller requests a longer latency than the server and verify the export delay follows the negotiated value.

Public API: none. Wire: none.

## Closes

- [#10342](https://github.com/moq-dev/moq/issues/10342)
