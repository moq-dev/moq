# [M] The QUIC Interop Runner checks moq-quic's multipath against picoquic

## Goal

`just test quic-interop` runs a `multipath` case between moq-quic and a
pinned picoquic, which implements RFC 10069 with its final codepoints, and
fails when either end stops negotiating multipath or the transfer does not
cross two paths at once. moq-quic as the server takes the paths picoquic's
client opens; as the client it opens a second path from a second socket.

## Plan

The pinned runner (`quic-interop/quic-interop-runner` at the commit
`test/quic-interop/cases.toml` names, and its `main` of 2026-11-27) has no
multipath case, and of the stacks it lists only picoquic speaks RFC 10069's
final codepoints: its `picoquic_tp_initial_max_path_id` is `0x3e` and its
frame types match the RFC's (`picoquic/picoquic.h`, `picoquic_internal.h` at
`ed3e25d9`). Its image, `docker.io/privateoctopus/picoquic@sha256:4d1da8e8557cbe526fda8ea7741ff9278aafb7f7c37d3f96a3e38441cfd9ccce`
(1.1.54.0, 2026-10-25, amd64 only), exits 127 for any case its endpoint
script does not list, but passes `$CLIENT_PARAMS` and `$SERVER_PARAMS` to
`picoquicdemo`: `-M` enables multipath, and `-A 0.0.0.0/0` makes its client
open a second path from the same IP on another port.

Recommended:

- A `TestCaseMultipath(TestCaseTransfer)` written into the runner checkout
  by `matrix.py prepare`, as it already patches `interop.py`
  (`sitecustomize.py` runs before the runner's directory is importable). Its
  check is the transfer's, plus, from the pcap's UDP layer, that the client
  sent from two source ports whose traffic overlaps in time, and that both
  handshakes carry transport parameter `0x3e`. The harness's tshark
  (`wireshark-cli` 4.6) knows only the draft codepoints, so it cannot decrypt
  a second path's packets; judge the paths from the 4-tuples.
- A three-line wrapper image `FROM` the picoquic digest that turns
  `multipath` into `transfer` with `-M -A 0.0.0.0/0` (client) or `-M`
  (server) before running its `/run_endpoint.sh`.
- The simulator gives the client one interface with one address, so the
  second path differs by port: a second socket on `0.0.0.0:0`.
- moq-tokio's `quic-interop` example sets `[quic]`'s path limit for the
  case. As the server it needs nothing else; as the client it needs the
  driver to send a path's packets from a second socket, which
  [paths on Linux](/quest/m3/quic-multipath/paths-linux.md) adds, so the
  client role lands with or after it.
- Run picoquic for the `multipath` case alone, so its results in the other
  cases need no `known` entries: a `cases` list per peer in `cases.toml`,
  which `run.sh` passes as `-t`.

## Waiting

- Maintainer: Should picoquic join the interop matrix for every case, or for the multipath case alone?
  - The multipath case alone (Recommended) - no new nightly job or `known` entries for the standard cases, and a picoquic regression elsewhere cannot fail moq-quic's nightly
  - Every case - one more nightly job, whose `known` entries come from a first full run
