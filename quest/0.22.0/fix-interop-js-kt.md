# [S] Fix js -> kt moq-transport interop protocol violation

## Goal

Diagnose and fix the `js -> kt` `protocol violation` on `moq-transport-18` and `moq-transport-22` so `Interop (moq-transport)` passes on `main`.

## Plan

From Interop run `52128098625` (`5fc9d321cd`), job `161188260019` (`Interop (moq-transport)`):

- `FAIL js -> kt` on `moq-transport-18` and `moq-transport-22` with `WARN moq_net::ietf::session: session error err=protocol violation` and Kotlin failure at `MainKt.decode(Main.kt:130)` (`test/interop/clients/kt/src/main/kotlin/Main.kt:130`, `check(item is AudioFrameRead)`).
- Ignore the negative-control harness self-test lines (`FAIL` followed by `relay log regression passed`), and rule out host port-reservation exhaustion (`no free ports for request 4500`) by running with a clean private port root.

Steps:

1. **Re-verify on current `main`**: several JS/IETF/relay fixes have landed since `5fc9d321cd` ([moq-dev/moq#14593](https://github.com/moq-dev/moq/pull/14593), [moq-dev/moq#14615](https://github.com/moq-dev/moq/pull/14615), [moq-dev/moq#14550](https://github.com/moq-dev/moq/pull/14550), [moq-dev/moq#14646](https://github.com/moq-dev/moq/pull/14646)). Run `just test interop --all --versions ietf` (or the `js -> kt` pair across `moq-transport-18` and `moq-transport-22`) with a clean port root and preserved relay/client logs.
   - If the failure no longer reproduces on `main`, confirm which landed PR fixed it (e.g., via git bisect or inspecting the wire/session change) and delete this quest with that evidence.
2. **Diagnose and fix**: if `js -> kt` still fails, inspect the relay and client logs around the `protocol violation` warning to isolate whether the bug is in `js/net` (IETF draft 18/22 publisher wire framing or session state), `rs/moq-net` / `rs/moq-ffi` (the Rust core behind Kotlin), or `test/interop/clients/kt/src/main/kotlin/Main.kt`.
   - Per `AGENTS.md`, `kt/` is bug-fix and compile-compat only: fix bugs cleanly, do not add new Kotlin wrapper features, and do not drop `kt` from the interop matrix.
   - If the bug is in `js/net` or `rs/moq-net`, keep Rust and JS counterparts in sync per `AGENTS.md`.
3. **Regression coverage and validation**: add a focused unit/integration test for the root cause, and run `just test interop --all --versions ietf` (plus full `just test interop --all` if wire or `moq-ffi` code changed).

Public API: none. Wire: none.

## Closes

- [#14617](https://github.com/moq-dev/moq/issues/14617)

## Related

- [Move Interop's interop job to public-async runners](/quest/0.23.x/ci-interop-public-async.md) - sibling Interop CI quest
