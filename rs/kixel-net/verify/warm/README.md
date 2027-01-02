# Verify warm pulls settle

`rs/kixel-net/verify/warm/WarmSettle.tla` checks that relays choosing between their route and a neighbour's warm copy stop moving their pulls and feed every reader once outside events stop. Its header states the model, each `Rule`, and the scope; each rule and `.cfg` carries its own comment.

## Run

Run `quest gate just test tla rs/kixel-net/verify/warm` for the eight Weekly configs. The two marked `\* Open finding:` must still fail. This command runs just the drones case.

```sh
quest gate just rs tla kixel-net/verify/warm/WarmSettle.tla -config rs/kixel-net/verify/warm/Drones.cfg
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

Recreate the topology and reader changes on [`WarmSim`](../../src/route/tests/warm.rs) using `link`, `publish`, `read`, `close` and `reopen`. The [warmth tests](../../src/route/tests/warmth.rs) define the simulator arms and replay mesh 503 in `ranked_pulls_settle_random_case_503`. Compare the first differing decision with the intended rule. A TLC `Deliver` updates a whole register, while `WarmSim::deliver` chooses a queue and delivers one message. A trace may need several simulator steps per delivery.

## Coverage

Sync commit: `9dd3241656edb30e1981e8c5eaa56519959e6092`. Run `git log 9dd3241656.. -- rs/kixel-net/src/route/tests/warm.rs` to see what changed since. After a covered change, mirror it in the model, run every config and advance the sync commit only once they agree. `just check` checks the paths and symbols in the table. The rule lives in the simulator until the [relay port](../../../../quest/0.24/cache-routing/select.md) replaces this model with a `klaw` check.

| Code | Model |
| --- | --- |
| `rs/kixel-net/src/route/tests/warm.rs` `WarmSim::ordered`, `pull`, `toward` | `Decide` (`Ordered`), `Next1`, `Toward` |
| `rs/kixel-net/src/route/tests/warm.rs` `WarmSim::options`, `copy`, `best` | `Options`, `Heard`, `CopyCost`, `Best`, `Better` (relay IDs for rendezvous hashes) |
| `rs/kixel-net/src/route/tests/warm.rs` `WarmSim::rank`, `own`, `ranked` | `RankOf`, `Own`, `Pub` (`pull`) |
| `rs/kixel-net/src/route/tests/warm.rs` `WarmSim::offer`, `warm`, `answer`, `advertise`, `scoped` | `Offer`, `Answer`, `Advert`, `Useful` |
| `rs/kixel-net/src/route/tests/warm.rs` `WarmSim::stay` | `Decide` (`"stay"`), `Chose` |
| `rs/kixel-net/src/route/tests/warm.rs` `WarmSim::close`, `reopen` | `Close`, `Reopen` |

## Not covered

Beyond the header's scope: relays never restart, and a pull replaced by one through the same neighbour is the same pull. A reader change during the flap passed 2M states without finishing, so `Flap.cfg` fixes its readers.
