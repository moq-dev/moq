# [S] The QUIC interop runner opens a second path

## Goal

`test/quic-interop` gains a multipath case: a kuic client and server, each
against an RFC 10069 peer in the other role, negotiate multipath, open a
second path from a second socket, validate it at both ends, and carry a
transfer through a cut of path 0, in CI beside the existing cases. kuic is
checked against another implementation of the final RFC on every run,
rather than once by hand against noq-proto, which shares its lineage.

## Plan

[Failover](https://github.com/moq-dev/moq/pull/11395) checked kuic against a
pinned noq-proto in process; a runner case needs the driver that sends from
a second socket, which [paths on Linux](/quest/0.23/quic-multipath/paths-linux.md)
builds. Add the case to `cases.toml` with its peer pinned by digest, as the
others are, and teach `run_endpoint.sh` to open the second path from a
second local address the runner's network gives the client.

Test, not copy, how each peer acknowledges an idle backup. noq-proto
acknowledges a path only in packets it sends data in, so an idle backup it
sends nothing on hears no acknowledgement from it, and kuic's per-path idle
timer abandons a working backup it never hears from. The case holds an idle
backup open past kuic's path idle timeout against each peer and records
whether it survives; kuic implements RFC 10069 and tunes its own behavior,
so a peer's choice there is a finding to weigh, not a behavior to match.

## Waiting

- Maintainer: which peer does the multipath case run against?
  - picoquic (Recommended) - implements RFC 10069's final codepoints, ships an interop image, and shares no code with kuic
  - noq-proto through a small endpoint of its own - already checked in process, but shares kuic's quinn lineage and needs an image built here

## Required

- [Paths on Linux](/quest/0.23/quic-multipath/paths-linux.md) - the driver that sends from a second socket
