# [S] moq-cli: a_player_follows_a_cold_claim_onto_its_jobs hangs on its catalog

## Goal

Find and fix the race that can leave `moq-cli`'s
`integration::identities::a_player_follows_a_cold_claim_onto_its_jobs`
waiting past its 10 s watchdog for the catalog (`the catalog hung: Elapsed`,
`rs/moq-cli/src/integration/identities.rs`). Add a deterministic regression
test that fails before the fix.

Keep the watchdog; add no retries.

## Plan

Seen once in a local `just check` on macOS aarch64, on the branch of the PR
that added this quest, while
the full Rust suite ran (19.7 s, with `integration::identities::ietf22` past
30 s beside it); alone it passed in 0.12 s. The branch's only runtime change
boxed `driver::Protocol::Ietf`, which cannot alter ordering, and this test runs
lite-07 only.

The catalog resolves through a cold claim over a real lite-07 relay, then
follows onto the job's route that supersedes the claim's broadcast
(`moq_mux::Source::catalog`). Look for a wakeup lost while the source switches
from the claim's broadcast to the job's under scheduler delay, such as a
supersede landing between the request and the source's subscription.

Public API: none. Wire: none.
