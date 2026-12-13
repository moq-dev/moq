# [M] The lite-07 answer's model test passes at every seed

## Goal

`synced_follows_what_the_grant_shows` (`rs/moq-net/src/lite/publisher/routed/tests.rs`) passes at any `MOQ_ANSWER_SEED` with `MOQ_ANSWER_CASES` in the tens of thousands, by fixing the answer rather than the model, so a peer is never told SYNCED before a claim the grant shows, and never told a claim ended as withdrawn while its publisher still announces it.

## Plan

Found by [moq-dev/moq#11575](https://github.com/moq-dev/moq/pull/11575) and reproduced on `main` at f1400fc04d, so its changes did not cause it. Two shrunk failures:

- Default seed, `MOQ_ANSWER_CASES=4000`: `SYNCED for "" went out before a/x (i1) under grant None`. Case: no mount, no initial grant, claims `[(0, 1), (1, 0)]` (`a` through scope `["a/x", "b/x"]`, so shown at `a/x`, and `a/x` through scope `[""]`), ops `[Edit add "", Withdraw(1)]`: withdrawing the claim at `a/x` leaves the other claim shown there, and SYNCED goes out first.
- Seeds 1, 2, and 3 at 4000 cases: `a/x (i1) ended as withdrawn while its publisher still announces it`, in cases with no grant change.

Both involve two claims shown at one path where one is withdrawn, so start from how the session's key replaces the claim it showed there. Raise the default case count once the test passes, if it stays fast.

Public API: none. Wire: none.
