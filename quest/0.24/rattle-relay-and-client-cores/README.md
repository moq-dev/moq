# [XS] Rewrite relay orchestration, client reconnect/dialer, shaper, bench, and CLI cores in native Rattle

## Goal

Move all remaining pure state machines across `rs/moq-relay`, `rs/moq-net` (`reconnect`), `rs/moq-tokio`, `rs/moq-shaper`, `rs/moq-bench`, and `rs/moq-cli` into proven `#![never_panics]` `#![total]` native Rattle crates (`rattle/`), graduating `kixel-ai/snek`'s proven `moq_reconnect`/`moq_dial*`/`moq_redial` and `moq_relay`/`moq_handoff`/`moq_rotate`/`moq_drain` shadow ports and shrinking `rs/moq-tokio` down to a razor-thin optional `crates.io` Rust-Tokio adapter over `kuic-tokio` + `mir2rs` Rattle cores.

Once all four child quests merge, verify combined proofs (`snek prove --check`, `snek upload --check`, `snek rs verify-package`), confirm retirement of `kixel-ai/snek`'s superseded `moq_relay`, `moq_handoff`, `moq_rotate`, `moq_drain`, `moq_reconnect`, `moq_dial`, `moq_dialer`, and `moq_redial` shadow ports, and delete this epic `README.md`.

Non-goals: compiling standalone native Rattle `moq-relay` / `moq-cli` / `moq-bench` / `moq-shaper` executables without Tokio/Rust (tracked in [native-relay-binary.md](/quest/parked/rattle-native-exit/native-relay-binary.md) and [native-cli-bench-shaper-binaries.md](/quest/parked/rattle-native-exit/native-cli-bench-shaper-binaries.md) once upstream `io_uring`/Windows/HTTP/CLI Rattle issues land); breaking published `rs/moq-tokio` or `rs/moq-relay` public APIs outside a breaking cycle.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ graduate `kixel-ai/snek`'s proven reconnect/dialer and relay handoff/cluster/drain shadow ports into `moq-dev/moq/rattle/` and rewrite `moq-shaper`, `moq-bench`, and `moq-cli` pure cores in `0.24` (ahead of full native executable assembly in `parked/rattle-native-exit/`), while shrinking `rs/moq-tokio` strictly to a thin external Rust-Tokio adapter (rejected: leaving relay handoff/cluster/reconnect and CLI/shaper/bench logic in Rust).

Parallel child quests:

1. [reconnect-and-dialer.md](/quest/0.24/rattle-relay-and-client-cores/reconnect-and-dialer.md) (`[M]`): graduate `snek`'s `moq_reconnect` / `moq_dial` / `moq_dialer` / `moq_redial` into `rattle/` and cut `rs/moq-net` + `rs/moq-tokio` over via `mir2rs`.
2. [relay-handoff-and-cluster.md](/quest/0.24/rattle-relay-and-client-cores/relay-handoff-and-cluster.md) (`[M]`): graduate `snek`'s `moq_relay` / `moq_handoff` / `moq_rotate` / `moq_drain` into `rattle/` and cut `rs/moq-relay` over via `mir2rs`.
3. [cli-parsers-and-shaper-core.md](/quest/0.24/rattle-relay-and-client-cores/cli-parsers-and-shaper-core.md) (`[M]`): rewrite `rs/moq-shaper`, `rs/moq-bench`, and `rs/moq-cli`'s pure media/config/command cores in native Rattle.
4. [moq-tokio-thin-adapter.md](/quest/0.24/rattle-relay-and-client-cores/moq-tokio-thin-adapter.md) (`[M]`): shrink `rs/moq-tokio` strictly to a thin optional `crates.io` Rust-Tokio adapter over `kuic-tokio` + `mir2rs` Rattle cores.

Public API: none. Wire: none.

## Related

- [Assemble and cut over native Rattle moq-relay server binary](/quest/parked/rattle-native-exit/native-relay-binary.md) - consumes these Rattle relay cores in the standalone native Rattle relay executable
- [Compile moq-cli, moq-bench, and moq-shaper as cross-platform native Rattle binaries](/quest/parked/rattle-native-exit/native-cli-bench-shaper-binaries.md) - consumes these Rattle CLI/shaper/bench cores in standalone native Rattle executables

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
