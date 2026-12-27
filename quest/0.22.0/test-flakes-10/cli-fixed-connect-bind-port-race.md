# [S] Remove the CLI fixed connect-bind port race

## Goal

`a_fixed_connect_bind_with_a_cluster_peer_starts` starts deterministically on Linux, macOS, and Windows without dropping an OS-selected UDP socket before `--connect-bind` rebinds it. The real-socket check keeps production `--connect-bind` behavior, while fixed-port semantics stay covered without retries, a secondary loopback alias, or a privileged network namespace.

## Hosts

- linux - exercise the real loopback bind in ordinary and unprivileged sandboxes, plus the simulated fixed-port check.
- macos - the default `lo0` does not make `127.0.0.2+` a usable test address.
- windows - exercise the same explicit `127.0.0.1:0` configuration without Unix-only namespace assumptions.

## Plan

Imported 2026-12-27 from [#14506](https://github.com/moq-dev/moq/issues/14506). The current test at `rs/moq-cli/src/tests.rs:475-489` binds `127.0.0.1:0`, drops the probe at `:481`, and later asks the cluster to bind the numeric port. Any process can take that port in the gap.

- Keep the cross-platform startup regression on the real socket path, but pass `127.0.0.1:0` directly as `--connect-bind`. Port zero is resolved and bound by the client that `spawn_moq` attaches to the cluster, so there is no probe, release, or rebind window. The test still runs with no `--connect`, a static `--cluster-connect`, and the existing `spawn_moq` readiness assertion.
- Cover the fixed-port contract separately on `moq_tokio::quic::driver::sim::Network`, using `kio::clock::sim`. Build the test cluster with `moq_relay::cluster::Options::sim`, set `connect.bind` to a fixed address on the simulated host, and give the test `Net` the same `moq_tokio::client::Sim::Host` so every client `spawn_moq` could build binds through the same simulator. The simulator owns the address table and makes a duplicate bind fail deterministically without touching host sockets, preserving the regression that catches an accidental unconditional `Net::client` alongside the cluster client. Keep the first cluster alive while the duplicate-bind assertion runs, then abort and drop all tasks.
- Do not use `127.0.0.2+` or any secondary loopback address. `rs/moq-uring/tests/integration/local_addr.rs:6-21` documents that those addresses need host interface setup, and its `SECOND_V4` probe at `:19-36` is not a portable fallback. Do not use `CLONE_NEWNET`, which is unavailable in some unprivileged Linux sandboxes. Do not add bind retries or alter `--connect-bind` in production.
- Preserve the startup ordering in `rs/moq-cli/src/main.rs:705-746`: `spawn_moq` attaches the cluster at `:712`, builds any standalone `--connect` dialer only at `:719-722`, and starts the cluster at `:726`. The cluster's configured peer client remains the only binder in this test. `rs/moq-tokio/src/connect.rs:383-388` and `rs/moq-tokio/src/client.rs:202-203,570-604` are the production anchors for explicit and port-zero bind semantics.
- Deterministically check the real port-zero test and the simulator fixed-port test with the focused `moq-cli` test command, then run `quest check --fix --base origin/main`, `just ci`, and the applicable Rust cross-platform lint selected by CI. The test must pass without sleeps, retries, or host-load reproduction.

Public API: none. Wire: none.

## Closes

- [#14506](https://github.com/moq-dev/moq/issues/14506)
