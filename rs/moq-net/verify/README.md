# Model checks

What the `verify-*` skills in `.claude/skills/` share. Each skill names its own model, configs, and replay helpers.

Each `.tla` header states its model and scope, each rule and `.cfg` comment says what it checks, and an `\* Open finding:` line marks a config expected to fail: nightly runs every config and fails if one of those passes.

## Subscription and session checks

Run the Rust `kla` searches with the session driver enabled.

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

## Reading a failure

A counterexample is a path through the model, not yet a bug. Replay it on the code with the skill's helpers. If the code does not follow the path, decide which side is wrong: fix a model that misdescribes the code, and keep a model that states the intended behavior, reporting the gap in the code. If it does, report the path and the rule in the code's words. Do not weaken a rule, add a constraint, or shrink the bounds until the check passes.

## Coverage

After a change to a covered function, mirror it in the model, rerun every config, and move the sync commit forward only once the model describes the code at the new commit. `just check` fails when a function or type the table names no longer exists in its file (`sh/coverage-tables.py`), so each Code cell starts with a repo-relative path, then the symbols in it.

## Reconnect handover

Run `just rs test -p moq-tokio --lib -E 'test(connection::handover::)'` to check the Rust reconnect policy and the lifecycle a handle observes. The [environment](../src/reconnect/model.rs) explores one configured address, two permitted destinations, one refused host, independent deadline expiries and two reusable session slots. The [joint checks](../../moq-tokio/src/connection/handover.rs) exercise redial, restart handoff, per-dial credentials and direct peers. The direct case retries from startup, never probes or changes destination, and waits for a young session to close even when GOAWAY names a URI. They check safety after every publication and eventual retirement under weak fairness for polling, cap expiry and a restarting peer closing its session. A failure prints the input sequence and any repeating cycle.

## The route proof

`route-algebra/` is not a model check: it states the route rule `route::relay::Router` runs, and its claims, as increasing path algebras in Agda and applies Daggitt and Griffin's convergence theorem to it, checked nightly by `just test route-proof`. Its [README](route-algebra/README.md) holds the full coverage and the paper arguments. In short:

- Mechanized: the rule converges on every network, from every state, under loss, reordering, and duplication, to one fixed point, with ties broken by one fixed order, provided every node keeps acting and keeps hearing newer messages from each neighbour while the network holds still; the same for claims across trust boundaries; and the floor and the named drains leave that fixed point unchanged.
- Mechanized too: the rule as it runs, which puts the next hop in use ahead of the shorter path and the neighbour, settles on every finite network under delayed and reordered reads, so its stable state is not unique, and every state it settles in holds the rank and mark the fixed order gives each node, given that the settled routes fit their links (argued on paper: short of the 32-hop limit, no floor or named drain refusing them); only the next hop varies.
- Bound to the proof: Kani proves the router's own rank, extend, refuse, and order functions for routes and claims equal to the algebra for every input up to a bound (`just rs kani`), and the router's results sampled into Agda vectors must match by `refl`, both tracked in [route-algebra/README.md](route-algebra/README.md).
- Not given: the router's state machine around those functions, loop freedom at every instant, warmth (`verify-warm` model-checks that warm pulls settle), liveness under endless churn, the chain inside a domain, which claims a node knows of and which relays announce (both taken as labels fixed within an epoch), two sessions to one neighbour, and a claim cost saturated at the metric.
