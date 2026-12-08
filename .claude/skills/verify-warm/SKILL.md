---
name: verify-warm
description: Model-check warm-pull routing convergence (`rs/moq-net/verify/warm/WarmSettle.tla`) with TLA+. Use when changing relay route/warm-copy selection, warm adverts, or neighbor ranking in `rs/moq-net`.
paths:
  - "rs/moq-net/**"
---

# Verify warm pulls settle

`rs/moq-net/verify/warm/WarmSettle.tla` checks that relays choosing between their route and a neighbour's warm copy stop moving their pulls and feed every reader once outside events stop. Its header states the model, each `Rule`, and the scope; each rule and `.cfg` carries its own comment.

## Run

```sh
quest gate just rs tla moq-net/verify/warm/WarmSettle.tla -config rs/moq-net/verify/warm/Drones.cfg
```

| Config | States, time at four workers |
| --- | --- |
| `Drones.cfg`, `Hash.cfg` | 158,198, 5 minutes each |
| `Flap.cfg` | 44,427, under a minute |
| `Mesh503.cfg` | 490,125, 20 minutes |
| `Settled.cfg` | 407,526, 6 minutes |
| `SettledDrones.cfg` | 6,852, seconds |
| `Pick.cfg`, `Orderless.cfg` | fail `PullsQuiet` within 9 minutes (open findings, not to be fixed) |

## Reading a failure

Follow `rs/moq-net/verify/README.md`. Replay on the simulator in `route/tests/warmth.rs`: `WarmSim::link`, `publish`, `read`, `close`, and `deliver` at each of the trace's `Deliver` steps in order, under the arm the config's `Rule` names (`ORDER_ROUTE`, `ORDER_HASH`, `REROUTE_UNQUERIED`, `NOT_DOWN_QUERY`). `ranked_pulls_settle_random_case_503` replays case 503.

## Coverage

Sync commit: `7cab21e65bd3dfd031d76e02a1a2f62df3918faf`. Run `git log 7cab21e65b.. -- rs/moq-net/src/route/tests/warm.rs` to see what changed since. Follow Coverage in `rs/moq-net/verify/README.md` after a change to a covered function. The rule lives in the simulator only; settling and retiring this model happens in `quest/m3/cache-routing/warm-model-kla.md` and porting it into the relay happens in `quest/m3/cache-routing/warm-kixel-impl.md`.

| Code | Model |
| --- | --- |
| `rs/moq-net/src/route/tests/warm.rs` `WarmSim::ordered`, `pull`, `toward` | `Decide` (`Ordered`), `Next1`, `Toward` |
| `rs/moq-net/src/route/tests/warm.rs` `WarmSim::options`, `copy`, `best` | `Options`, `Heard`, `CopyCost`, `Best`, `Better` (relay IDs for rendezvous hashes) |
| `rs/moq-net/src/route/tests/warm.rs` `WarmSim::rank`, `own`, `ranked` | `RankOf`, `Own`, `Pub` (`pull`) |
| `rs/moq-net/src/route/tests/warm.rs` `WarmSim::offer`, `warm`, `answer`, `advertise`, `scoped` | `Offer`, `Answer`, `Advert`, `Useful` |
| `rs/moq-net/src/route/tests/warm.rs` `WarmSim::stay` | `Decide` (`"stay"`), `Chose` |
| `rs/moq-net/src/route/tests/warm.rs` `WarmSim::close`, `reopen` | `Close`, `Reopen` |

## Not covered

Beyond the header's scope: relays never restart, and a pull replaced by one through the same neighbour is the same pull. A reader change during the flap passed 2M states without finishing, so `Flap.cfg` fixes its readers.
