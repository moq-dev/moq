# [S] Drop the buffered audio head hold

## Goal

`Order` (`js/watch/src/audio/order.ts`) keeps only `admit()` and the epoch `reset()`: the buffered head hold (wait until the head spans the ring's floor, then release it sorted, with a wall-clock cap) is deleted, since the container's ordered read already hands groups to the decoder in key order and the ring's startup waits for the same floor.

Before deleting it, add a decoder test that feeds a buffered subscription a newest-first head (as a relay serving a mixed live and buffered audience delivers it upstream) through the real ordered read, and shows the decoder still receives its opening oldest first. If that test fails without the hold, keep the hold and delete this quest. Update the mixed-audience claim in `doc/lib/js/watch.md` to whatever the test proves.

## Related

- [moq-dev/moq#11043](https://github.com/moq-dev/moq/pull/11043) - found it; kept the hold as the settled decision ([maintainer pick](https://github.com/moq-dev/moq/pull/11043#issuecomment-7635262857))
