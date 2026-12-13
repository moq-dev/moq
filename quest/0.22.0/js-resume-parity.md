# [S] @moq/net's resumed reader matches Rust after a park, a switch past an unheld group, and an aborted owed group

## Goal

`@moq/net`'s resumed reader ends a read with the same outcome as Rust in three sequences,
each covered by a `js/net` test ported from or matching Rust's.

## Plan

1. **Cutoff after a park.** When the reader's copy drains to its cutoff while the front is
   parked and the front then concludes with no replacement, `#end` and `finished()`
   (`js/net/src/resume.ts`) fail with `dropped()` instead of the cutoff's error, so a JS hop
   downstream has no cutoff to forward. Judge the last copy's settled cutoff on a concluded
   route with no serving copy. [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492)
   accepted the mismatch and deleted the test ("a cutoff met while parked..."); bring the
   test back.
2. **Route switch past an unheld group**
   ([moq-dev/moq#10176](https://github.com/moq-dev/moq/pull/10176)). An unbounded reader
   switches routes after the old route drained without ever holding group 3; Rust asks the
   new route for it (`owed`/`ran_short` in `rs/moq-net/src/model/resume.rs`). JS re-arms only
   groups a copy holds. Port the Rust test to `js/net/src/resume.test.ts`; fix JS if it
   reports a gap or waits.
3. **Aborted group owed unread, credit-gated**
   ([moq-dev/moq#10447](https://github.com/moq-dev/moq/pull/10447)). A group opened while
   waiting on stream credit, a newer group written, then the first aborted: test that JS
   names it dropped (`lose()`, `#publishEnded` in `js/net/src/track.ts`).

If a ported test passes unchanged, keep it only when it guards a sequence no other test
reaches.

Public API: none. Wire: none.

## Closes

- [#10532](https://github.com/moq-dev/moq/issues/10532)
- [#10538](https://github.com/moq-dev/moq/issues/10538)

## Related

- [A front's ordered read never passes a lost group a copy still owes](/quest/0.22.0/resume-owed-gap-fixes.md) - the owed-group rules in both languages
- [Withhold aborted live groups in @moq/net recvGroup](/quest/0.22.0/js-withhold-aborted-live-group.md) - aborted-group delivery in JS
