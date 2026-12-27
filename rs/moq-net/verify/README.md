# Model checks

What the `verify-*` skills in `.claude/skills/` share. Each skill names its own model, configs, and replay helpers.

Each `.tla` header states its model and scope, each rule and `.cfg` comment says what it checks, and an `\* Open finding:` line marks a config expected to fail: nightly runs every config and fails if one of those passes.

## Subscription and session checks

Run the Rust `klaw` searches with the session driver enabled.

```sh
quest gate just rs test -p moq-net --lib --features async -E 'test(accounting_model) | test(pressure_model) | test(fold_model) | test(shed_model) | test(relay_model) | test(tail_model) | test(announce_model) | test(lifecycle_model)'
```

- [Publisher accounting](../src/lite/publisher/accounting_model.rs) checks the wire, replays retained bytes through the group reader, and once the track ends requires every owed start, gaps included, to be covered by a header, a delivered `GROUP_END` span, or a verdict. Overlapping live joins check the policy and `Max Age` the publisher actually picks as a group ages. [Record pressure](../src/model/record/pressure_model.rs) checks compaction. [Subscriber tails](../src/lite/subscriber/tests/tail_model.rs) race verdicts against a stalled real group stream, unsubscribe, and abort, checking that its writer and receive credit are released.
- [Demand folding](../src/model/track/demand/tests/fold_model.rs) compares each group's budget and scheduling policy with the original ranges. [Held verdicts](../src/lite/publisher/serve_group_test/shed_model.rs) check retunes before START. [Relay recovery](../src/lite/subscriber/tests/relay_model.rs) assumes an opened request eventually gets a reply, and lets readers join after a recovery is answered, to check cache reuse, asking again after a refusal, and at most one delivery per reader.
- [TRACKS](../src/model/listing/lifecycle_model.rs) checks sync under continuous churn with fair reads. [Announcements](../src/lite/subscriber/tests/announce_model.rs), [AUTH](../src/lite/session/tests/lifecycle_model.rs), and [session drain](../src/session/tests/lifecycle_model.rs) check failure isolation and teardown.

## Stream credit

Both credit models run in Rust. For receive credit, see [kuic's invariant checks](../../kuic/README.md#invariant-checks).
Run the [send-credit checks](../src/transport/open/model.rs) with the async session driver enabled.

```sh
quest gate just rs test -p moq-net --lib --features async -E 'test(transport::open) | test(serve_group_test)'
```

The five `send_credit*` tests run the queue and cursor through exhaustive search and weakly
fair liveness checks. They pin the distinct-state counts for the base, priority, two-stream,
live and mixed-range configurations. The witnesses cover preemption, waiting, give-back and
blocking behind a live stream.

Keep `World::poll` in step with `TrackRun::poll_step` and `poll_track` in
[the publisher](../src/lite/publisher/run.rs). Refresh ranks, skip the open for a rank change,
then check the cache before retrying. The model supplies the peer and cache. The driver
tests cover the boundary, including wake delivery, registration, cancellation, listing
streams under the lock and returning displaced groups unread.

## Resumed reader

One reader of a logical track, served across route switches, gets each group once, ends cleanly only when complete, and leaks no copies. Run it after changing switch boundaries, copy caps, backfill, copy retention, skips, or track-end ordering.

```sh
quest gate just rs test -p moq-net --lib --features async -E 'test(reader_model) | test(release_model) | test(resume_model)'
quest gate just test resume-reader
```

- [`reader_model`](../src/model/resume/test/reader_model.rs) replays every order of deliveries, skips, ends, failures, evictions and switches on the real front, tracks and one persistent subscriber, in arrival and group order. Its header states each rule and what is left out. The first command searches each scope's first four events; the second searches the scopes whole, in about 4 hours of CPU, and Weekly release runs it. Two scopes are too large for that, so it searches a smaller bound of each and takes 200,000 random walks through the rest, from a fresh seed it prints: a skip over three routes, and three groups held across two switches. The latter last passed whole on 2026-12-25, over 12.1M states in 5 hours of CPU.
- [`resume_model::history`](../src/model/resume_model/history.rs) covers what that model leaves out: ranges and bounds a reader edits as it goes, groups a route gives up or refuses, the drops reported for them, and expiry, across a switch. The oracle is one plain cursor on the track. The first command plays every history of two events, the second of five, in about an hour of CPU. Add a counterexample to the [cases](../../../vectors/resume-model/regressions.json) Rust and JS both replay.
- `every_fault_breaks_its_rule` records what broken code would have: a drain lost to an eviction not asked of the serving route, a skip forgotten with the copy that told it, a group offered twice, and a replaced copy uncapped or capped late.
- [`release_model`](../src/model/resume/test/release_model.rs) has the cache let go of a group past its max age: a reader holding it reads on, and a new one asks the serving route again.

A live reader can join after a reset and drain a settled tail even when the whole copy fails.
This needs no transition in [FailoverChain](failover/FailoverChain.tla), where one reader follows
the track from the start and no group goes stale, or in `reader_model`, where groups arrive whole.
[`a_received_end_settles_only_past_an_unfinished_group`](../src/model/track/test.rs) checks the
two readers across cache expiry. [The QUIC relay test](../../moq-relay/tests/integration/quic_sim.rs)
checks the reset and clean close on the wire.

A new field the reader can observe belongs in `Seen`, the key histories merge on: one left out hides whatever follows from it.

## Stale-copy recovery

A copy's too-old (`OLD`) verdict ends a reader's group only when the reader's own request upstream would be answered the same. Run it after changing `Recover`, how a route's asked budgets or `OLD` drops are recorded, or how a fill lands.

```sh
quest gate just rs test -p moq-net --lib --features async -E 'test(stale_model) | test(judging_model)'
```

- [`stale_model`](../src/model/resume/test/stale_model.rs) replays every history of one group across two routes on the real tracks, fills and reader, for a reader no wider than any budget its route asked, a wider one, and a wider one whose live copy lacks its head. `AnswersAsUpstream` is the rule above, `AsksOnlyWhenWider` spends no request a verdict already answered, `BoundedRequests` asks the serving route alone and at most twice, and `NoStrandedRead` leaves no read waiting on nothing. Its header lists what is left out.
- `every_fault_breaks_its_rule` records what broken code would have: verdicts that always or never stand, the last budget asked in place of the narrowest, and live deliveries passing for fills or the reverse.
- [`judging_model`](../src/lite/subscriber/tests/judging_model.rs) drives a session's demand and checks that the copy records the narrowest live join ever asked, which `stale_model` takes as given.

After adding an event or a field the reader can observe, add `.max_depth(4).audit()` to the search once: it panics if the state key merges histories that go on to differ.

## Reading a failure

A counterexample is a path through the model, not yet a bug. Replay it on the code with the skill's helpers. If the code does not follow the path, decide which side is wrong: fix a model that misdescribes the code, and keep a model that states the intended behavior, reporting the gap in the code. If it does, report the path and the rule in the code's words. Do not weaken a rule, add a constraint, or shrink the bounds until the check passes.

## Coverage

After a change to a covered function, mirror it in the model, rerun every config, and move the sync commit forward only once the model describes the code at the new commit. `just check` fails when a function or type the table names no longer exists in its file (`sh/coverage-tables.py`), so each Code cell starts with a repo-relative path, then the symbols in it.

## Reconnect handover

Run `just rs test -p moq-tokio --lib -E 'test(connection::handover::)'` to check the Rust reconnect policy and the lifecycle a handle observes. The [environment](../src/reconnect/model.rs) explores one configured address, two permitted destinations, one refused host, independent deadline expiries and two reusable session slots. The [joint checks](../../moq-tokio/src/connection/handover.rs) exercise redial, restart handoff, per-dial credentials and direct peers. The direct case retries from startup, never probes or changes destination, and waits for a young session to close even when GOAWAY names a URI. The `target_updates_*` searches let the caller replace its targets twice, at any point, with either destination or both in either order, under `Keep` and `Failback`. They run handovers and fallback probes apart, leave out the peer inputs no update reads (a refused redirect, a session with no answer to the credential, a close its watcher misses, and an early graceful close), and check safety only. The others check safety after every publication and eventual retirement under weak fairness for polling, cap expiry and a restarting peer closing its session. A failure prints the input sequence and any repeating cycle.
