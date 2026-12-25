# [L] Migrate workspace model checkers to klaw 0.7

## Goal

All workspace state-exploration models run on `klaw 0.7` with the same properties and named schedules still checked, redundant searches and thread-local witness workarounds removed, and memory/runtime verified before and after.

Non-goals: running `klaw 0.6` and `0.7` side-by-side or changing public API or wire behavior.

## Plan

Single PR updating the shared workspace `[workspace.dependencies]` entry `klaw = "0.6.0"` in `Cargo.toml:117` (used by 14 dev-dependency crates: `kixel-net`, `kuic`, `moq-archive`, `moq-audio`, `moq-hls`, `moq-json`, `moq-mux`, `moq-net`, `moq-relay`, `moq-tokio`, `moq-uring`, `moq-video`, `moq-webrtc`, and `test-env`):

1. **Bump `klaw` and port mechanical 0.7 API changes**:
   - Bump `klaw` in `Cargo.toml:117` to `0.7.x` and convert all 45 `klaw::Explore` impls across `rs/` (`rs/kio/src/model.rs` defines its own `kio::model::Explore` trait and is untouched), all 14 `klaw::History` impls, all 18 `klaw::Fair` impls, and all 13 `.exact()` call sites per [#13922](https://github.com/moq-dev/moq/issues/13922) and the [klaw 0.7 skill](https://github.com/kixel-ai/klaw/blob/main/skills/klaw/SKILL.md):
     - Fold `Explore` methods into `impl Machine` and delete `type Output`.
     - Port `step(&mut self, event, out)` to `step(&self, event, cx: &mut Step<'_, Self>)`: refuse disabled transitions with `Err(Disabled)` before mutating via `cx.mutate()` or `cx.replace(next)`, replace `out.push(x)` with `cx.emit(|| x)`, and check outputs with `cx.require`.
     - Port `Fair::fairness` to `Fairness::{Unfair, Weak(class), Strong(class)}`, remove `Fair::strong`, and ensure no `.live(&[])` call remains.
     - Remove `.exact()` calls (exact matching is now the default).
     - Port `klaw::history(model, d)` to `klaw::history(model).up_to(d)` (or `.max_depth(d)` where bounded histories must fail past `d`), update `replay` to take `&mut ReplayCx`, and replace `klaw::history::{Error, Broken, Exceeded}` with `klaw::{Error, Violation, Exceeded}`.
     - Update `check` / `live` `Report` handling (`.stats`, lazy `.witness(name)`), drop the `quiet` argument from goal closures (using `.cover_quiet` / `.find_quiet` where needed), place `.parallel()` / `.threads(n)` before `.cover()`, and update `Violation::trace()` and boxed `Error` payloads.
2. **Apply the cleanups from [#13922](https://github.com/moq-dev/moq/issues/13922) and [#14134](https://github.com/moq-dev/moq/issues/14134)**:
   - `rs/moq-net/src/model/resume/test/stale_model.rs:895-930`: first remove the `RefCell` (`unmet`) tracking inside `.canonical(...)` and register the goals directly with `.cover(...)` on `.check()`, making the canonical closure `Sync`/shareable.
   - `rs/moq-net/src/model/resume/test/stale_model.rs:218-292,752-754,841-843`: once the `RefCell` is gone, delete the local scoped-thread replay workaround (`THREADS`, `QUEUED`, `AHEAD`, `Stale::threaded`, `Stale::replay_queued`, the `AHEAD` lookup in `Stale::replay`, the `QUEUED` push in `Stale::invariant`, and the `replay_queued()` call in `Explore::events`) and switch the wide-reader searches onto `klaw`'s built-in `.threads(4)` (placed before `.cover(...)`; [kixel-ai/klaw#88](https://github.com/kixel-ai/klaw/issues/88) is closed for `0.7.0`, letting `.threads()` use every thread on small levels of expensive steps). Keep or adjust `threads-required = 4` in `.config/nextest.toml:27-30` to match the final thread count, and measure runtime before and after.
   - `rs/kixel-net/src/route/relay/tests/copies.rs:21,289,358-360`: replace the `HELD_WITNESS` thread-local `Cell<bool>` workaround (already collapsed from separate `find` + `check` into one `.check()` on `main`) with `.cover("held", ...)` on `.check()`.
   - `rs/moq-net/src/lite/subscriber/tests/relay_model.rs:12,253,316-328`: replace the `WITNESSES` thread-local `Cell<u8>` bitmask workaround (already collapsed from `live` + `find` into one `.live()` on `main`) with `.cover(...)` goals on `.live(...)`.
   - `rs/test-env/src/schedule.rs:44-119`: move `Schedule<E>` off whole-history `Machine` + `.live(...)` onto `klaw::history(...).max_depth(d)` with the concrete `Completes` replacement in step 4.
3. **Migrate the four direct `step` call sites** onto the fixed-schedule API from [kixel-ai/klaw#81](https://github.com/kixel-ai/klaw/issues/81) (keeping named-schedule coverage intact):
   - `rs/moq-relay/src/shutdown/model.rs:223` (`drain.step(event, &mut Vec::new())`)
   - `rs/moq-relay/src/cluster/model/handoff.rs:193` (`handoff.step(event, &mut Vec::new())`)
   - `rs/moq-tokio/src/connection/handover.rs:552` (`self.step(event, &mut writes)` inside `Connection::walk`)
   - `rs/test-env/src/schedule.rs:71` (`state.step(step, &mut Vec::new())`, or replay the named paths directly through `Scenario::replay` once `Schedule<E>` moves to `klaw::History`)
4. **Replace `rs/test-env/src/schedule.rs`'s `Completes` liveness property with `History::quiet` + `.max_depth(d)`**:
   - Why this is equivalent: `Schedule<E>` includes the full `trace: Vec<E>` in its state, so its state graph is a strict tree with no non-stuttering cycles. Under `klaw 0.6`, weak fairness (`Fair::fairness = Some(())`) with `Property::settles("Completes", |s| s.done)` holds if and only if (a) no schedule grows without bound and (b) every quiescent state (`enabled.is_empty()`) has `done == true`.
   - Concrete `klaw 0.7` replacement: implement `klaw::History` for `Scenario` with observation `(Vec<E>, bool)` (enabled steps + `done`), run `klaw::history(...).max_depth(d).check()` with a finite depth backstop `d` (e.g., default `Scenario::MAX_DEPTH = 64`), return `obs.done.then_some(()).ok_or("Completes")` from `History::quiet`, and assert `report.stats.quiet > 0` (`.max_depth(d)` fails with `klaw::Error::Exceeded` if any history still has enabled steps at depth `d`, so every terminating schedule reaches `History::quiet` and must satisfy `done == true`).
   - Verify all 16 `Scenario` impls across `rs/kio`, `rs/moq-tokio`, and `rs/moq-uring` pass, and add negative-control tests in `rs/test-env/src/schedule.rs` proving both a stalled schedule (`enabled.is_empty()` with `done == false`) fails with `"Completes"` and an unbounded schedule fails with `Exceeded`.
5. **Measure memory, state counts, and runtime before and after**:
   - Watch memory usage under `klaw 0.7`'s new exact-matching default on large models; opt specific models into `.fingerprint()` only if exact matching regresses memory or runtime materially, documenting the measurement.
   - Compare before-and-after state counts and wall-clock runtimes for the heavy model suites (including `copies.rs`, `stale_model.rs`, and `relay_model.rs`). Note that [#13553](https://github.com/moq-dev/moq/issues/13553) may improve, but do not close `#13553` without measurement confirming the timeout issue is resolved.
6. **Verify**: run `just check` and `just ci`.

## Waiting

- kixel-ai/klaw: publish `klaw 0.7.0` on crates.io (currently blocked on [kixel-ai/klaw#85](https://github.com/kixel-ai/klaw/pull/85)); verify with `cargo search klaw --limit 1`.

## Closes

- [#13922](https://github.com/moq-dev/moq/issues/13922)
- [#14134](https://github.com/moq-dev/moq/issues/14134)
