# [M] Eliminate avoidable handshake-flight loss and PTO waits on shallow reconnect links

## Goal

Identify what causes the ~14 drops/client and extra ~1 s reconnect recovery delay on `relay_reconnect_burst`'s shallow-buffered 1 Mbit/s access link and eliminate avoidable unpaced server handshake bursts or redundant PTO waits in `kuic` (or recalibrate the bench if the remaining drops are strictly unavoidable RFC 9002 recovery on a sub-MTU 625 B queue).

## Plan

Imported 2026-12-17 from [moq-dev/moq#12380](https://github.com/moq-dev/moq/issues/12380) (follow-up from [moq-dev/moq#12285](https://github.com/moq-dev/moq/pull/12285)).

Decided 2026-12-17 (maintainer, /quest-import): ✅ Trace Initial/Handshake flight bursts and PTO retransmits on `relay_reconnect_burst`'s shallow-buffered link (comparing immediate restart vs 1 s outage) and eliminate avoidable unpaced server handshake bursts or redundant PTO waits in `kuic` (or recalibrate the bench if drops are purely unavoidable RFC 9002 recovery on a sub-MTU 625 B queue) (rejected: narrowed to handshake pacing only, Close).

Evidence from `relay_reconnect_burst` (1 Mbit/s per-client link, fixed 1 s outage, flat from 100 to 10,000 clients):

- `10000-deep-close`: 1,274 ms recovery, 0 drops (274 ms after relay returns).
- `10000-shallow-close` (5 ms queue, ~625 B, under one full datagram): 2,287 ms recovery, 140,181 drops (~14/client).
- `10000-deep-reset` vs `10000-shallow-reset`: 374 ms (0 drops) vs 937 ms (120,152 drops).

Guidance:

- Reproduce with `nix develop --command just bench -- -p moq-relay --features test-support --bench relay_reconnect_burst` (`RECONNECT_BURST_CLIENTS=10000` for the large fleet).
- Compare immediate relay return against the fixed 1 s outage to separate handshake loss recovery from redials landing during the outage.
- Trace Initial/Handshake flight transmission and PTO timers on the shallow link in `kuic`, fix avoidable unpaced server handshake bursts or redundant PTO waits, and re-measure `relay_reconnect_burst` before/after (only recalibrating the shallow queue if the remaining delay is strictly unavoidable RFC 9002 loss recovery on a sub-MTU queue).
- Do not add redial jitter widening or server-side admission pacing unless the trace proves the herd itself is at fault.

Public API: none. Wire: none.

## Closes

- [#12380](https://github.com/moq-dev/moq/issues/12380)
