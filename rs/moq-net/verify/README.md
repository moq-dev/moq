# Model checks

The model checks for `moq-net` run as Rust tests with `kla`. Each machine replays the
implementation it covers, so a proof cannot drift from the state transitions used by the
protocol.

## Subscription and session checks

Run the Rust `kla` searches with the session driver enabled.

```sh
quest gate just rs test -p moq-net --lib --features async -E 'test(accounting_model) | test(pressure_model) | test(fold_model) | test(shed_model) | test(relay_model) | test(tail_model) | test(announce_model) | test(lifecycle_model)'
```

Resume, front failover, and track recovery are checked by
`formal_model::resume_front_and_track_are_exhaustively_checked` and
`formal_model::failover_liveness_reaches_a_terminal_action` in the same command.

- [Publisher accounting](../src/lite/publisher/accounting_model.rs) checks the wire, replays retained bytes through the group reader, and once the track ends requires every owed start, gaps included, to be covered by a header, a delivered `GROUP_END` span, or a verdict. Overlapping live joins check the policy and `Max Age` the publisher actually picks as a group ages. [Record pressure](../src/model/record/pressure_model.rs) checks compaction. [Subscriber tails](../src/lite/subscriber/tests/tail_model.rs) race verdicts against a stalled real group stream, unsubscribe, and abort, checking that its writer and receive credit are released.
- [Demand folding](../src/model/track/demand/tests/fold_model.rs) compares each group's budget and scheduling policy with the original ranges. [Held verdicts](../src/lite/publisher/serve_group_test/shed_model.rs) check retunes before START. [Relay recovery](../src/lite/subscriber/tests/relay_model.rs) assumes an opened request eventually gets a reply, and lets readers join after a recovery is answered, to check cache reuse, asking again after a refusal, and at most one delivery per reader.
- [TRACKS](../src/model/listing/lifecycle_model.rs) checks sync under continuous churn with fair reads. [Announcements](../src/lite/subscriber/tests/announce_model.rs), [AUTH](../src/lite/session/tests/lifecycle_model.rs), and [session drain](../src/session/tests/lifecycle_model.rs) check failure isolation and teardown.

## Stream credit

Both credit models run in Rust. For receive credit, see [kuic's invariant checks](../../kuic/README.md#invariant-checks).
Run the [send-credit checks](../src/transport/open/model.rs) with the async session driver enabled.

```sh
quest gate nix develop --command just rs test -p moq-net --lib --features async -E 'test(transport::open) | test(serve_group_test)'
```

The five `send_credit*` tests run the queue and cursor through exhaustive search and weakly
fair liveness checks. They pin the distinct-state counts for the base, priority, two-stream,
live and mixed-range configurations. The witnesses cover preemption, waiting, give-back and
blocking behind a live stream.

Keep `World::poll` in step with `TrackRun::poll_step` and `poll_track` in
[the publisher](../src/lite/publisher.rs). Refresh ranks, skip the open for a rank change,
then check the cache before retrying. The model supplies the peer and cache. The driver
tests cover the boundary, including wake delivery, registration, cancellation, listing
streams under the lock and returning displaced groups unread.

## Coverage

After a change to a covered function, rerun the Rust machine and its focused integration
tests. The machine is intentionally in `src/model` beside the implementation it exercises.

## Reconnect handover

Run `just rs test -p moq-tokio --lib -E 'test(connection::handover::)'` to check the Rust reconnect policy and the lifecycle a handle observes. The [environment](../src/reconnect/model.rs) explores one configured address, two permitted destinations, one refused host, independent deadline expiries and two reusable session slots. The [joint checks](../../moq-tokio/src/connection/handover.rs) exercise redial, restart handoff, per-dial credentials and direct peers. The direct case retries from startup, never probes or changes destination, and waits for a young session to close even when GOAWAY names a URI. They check safety after every publication and eventual retirement under weak fairness for polling, cap expiry and a restarting peer closing its session. A failure prints the input sequence and any repeating cycle.
