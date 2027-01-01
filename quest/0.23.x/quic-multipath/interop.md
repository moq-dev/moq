# [S] The QUIC interop runner tests RFC 10069 multipath against picoquic

## Goal

`test/quic-interop` runs RFC 10069 multipath cases in CI: a `kuic` client and
server, each against `picoquic` in the other role, negotiate multipath, open a
second path from a second local address, validate it at both ends, and carry a
transfer through a cut of path 0. `kuic` is verified continuously against an
independent RFC 10069 implementation rather than only in-process against
`noq-proto`.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan`): ✅ run the multipath interop
cases against `picoquic` (implements RFC 10069 final codepoints, ships an
interop Docker image, and shares zero code with `kuic`; rejected: custom
`noq-proto` endpoint image; running both).

- Pin `picoquic`'s interop image by digest in `test/quic-interop/cases.toml`,
  matching the existing peers.
- Teach `test/quic-interop/run_endpoint.sh` (and the interop test endpoint) to
  enable `max_paths` and open a second path from the runner's second local
  address in client mode, and accept extra paths in server mode.
- Verify both roles (`kuic` client -> `picoquic` server and `picoquic` client
  -> `kuic` server): handshake negotiation, second-path validation, `PATH_STATUS`,
  and transfer completion across a cut of path 0.
- Also test how `picoquic` acknowledges an idle `Backup` path held open past
  `kuic`'s path idle timeout, and record whether the backup survives (as a
  finding to weigh against RFC 10069, not a behavior to copy blindly).

Public API: none. Wire: none.

## Required

- [moq-tokio and moq publish open extra paths on Linux](/quest/0.23.x/quic-multipath/client-linux.md) - driver support for opening a second path from a second local address
