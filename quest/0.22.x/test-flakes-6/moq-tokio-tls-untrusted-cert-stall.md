# [S] Root-cause intermittent macOS stall in moq-tokio untrusted-cert TLS test

## Goal

The TLS/QMux untrusted-certificate test (`tcp::tests::tls_carries_qmux_and_refuses_an_untrusted_certificate` in `rs/moq-tokio/src/tcp.rs`) reports a dial timeout separately from an unexpected certificate accept, and the intermittent macOS 5 s stall is root-caused and fixed while still proving untrusted certificates are refused.

## Plan

Imported 2026-12-20 from [#12696](https://github.com/moq-dev/moq/issues/12696).

Observed on macOS during `just ci` for [moq-dev/moq#12688](https://github.com/moq-dev/moq/pull/12688): `rs/moq-tokio/src/tcp.rs:693` failed after 5.059 s with `"an untrusted certificate must be refused"`. Because `matches!(untrusted, Ok(Err(_)))` collapses `Err(_)` (5 s timeout) and `Ok(Ok(_))` (unexpected accept) into one failure message, the output could not distinguish a stalled dial from an accepted untrusted cert.

Lead suspect: `tls_carries_qmux_and_refuses_an_untrusted_certificate` (`rs/moq-tokio/src/tcp.rs:493`) binds `127.0.0.1:0` (IPv4 only), while `tls_round_trip` (`rs/moq-tokio/src/tcp.rs:672`) dials `tls://localhost:{port}`, which resolves to both `::1` and `127.0.0.1`. Also check how the server accept loop and client race behave when the first (untrusted) TLS handshake fails before the second (trusted) dial.

Steps:
- Split timeout (`Err(_)`) vs unexpected connection (`Ok(Ok(_))`) in `tls_round_trip`'s assertion diagnostics so failures always report which occurred.
- Root-cause and fix the intermittent 5 s stall (checking the `127.0.0.1` bind vs `localhost` dual-family dial and server-side rejection handling) without raising the timeout or weakening certificate rejection.
- Verify the test reliably refuses untrusted certificates and completes promptly across repeated runs.

Public API: none. Wire: none.

## Closes

- [#12696](https://github.com/moq-dev/moq/issues/12696)
