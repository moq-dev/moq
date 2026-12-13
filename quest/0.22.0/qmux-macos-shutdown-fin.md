# [XS] QMux TCP shutdown delivers FIN on macOS after peer half-close

## Goal

Closing a QMux TCP session on macOS delivers FIN (EOF) to a peer that has already half-closed even when a caller retains the `SharedSocketStats` from `qmux::tcp::stats` past driver teardown, while preserving two-way `SHUT_RDWR` shutdown on Linux. Non-goals: changing QMux session lifecycle or Linux linger behavior.

## Plan

Imported 2026-12-02 from [moq-dev/moq#10419](https://github.com/moq-dev/moq/issues/10419) (`m3` bug fix in shipped code).

`TcpStats::shutdown` (`rs/qmux/src/socket.rs:463`), called from `Run::release_socket` (`rs/qmux/src/driver.rs:463`), calls `libc::shutdown(self.fd.as_raw_fd(), libc::SHUT_RDWR)` and discards the return value. A macOS TCP loopback probe showed that after the peer sends FIN, `shutdown(SHUT_RDWR)` fails when a duplicate fd remains open and leaves the peer waiting for EOF, whereas `shutdown(SHUT_WR)` delivers EOF while the duplicate stays open.

Guidance:

- Reproduce with a macOS TCP loopback test where the peer half-closes and a caller holds the `SharedSocketStats` from `qmux::tcp::stats` across session teardown.
- Keep `SHUT_RDWR` on Linux (a separate loopback probe showed write-only shutdown admitted bytes into `TCP_INFO` during linger). On macOS (or when `SHUT_RDWR` fails on macOS), fall back to `SHUT_WR` so FIN is delivered cleanly.

Public API: none. Wire: none.

## Hosts

- macos - the `SHUT_RDWR` after peer FIN behavior is macOS-specific

## Closes

- [#10419](https://github.com/moq-dev/moq/issues/10419)
