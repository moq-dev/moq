# [M] A live reader joining an empty history read through a relay gets the track's end without its group

## Goal

`late_tail_reader::an_empty_history_read_leaves_the_group_to_readers_joining_meanwhile` (`rs/moq-net/tests/integration/late_tail_reader.rs`) passes under every sim schedule: a relay never serves a live reader a track's end without the group the track ends after.

## Plan

Found by [moq-dev/moq#11530](https://github.com/moq-dev/moq/pull/11530), whose earlier lite-07 `ANNOUNCE_REQUEST` makes the default FIFO schedule hit the race every run. The race reproduces on `main` at c8a572b897: `KIO_SIM_SCHEDULE=random KIO_SIM_SEED=2 just rs test -p moq-net --all-features --test integration -E 'test(/late_tail_reader::an_empty/)'` fails on the `moq-lite-07` history reader with a `moq-lite-06` live reader at stagger 0. That reader gets no frames and a clean end instead of group 407's ten frames.

From a trace of the failing run: the first live read's relay copy is forgotten once it ends (`Unwanted` → `Forget` → `Retired`). The history read (ranges `Time(0)..Time(406)` ascending) then asks upstream again and learns only `SUBSCRIBE_START { start: 0, largest: 407 ended }`, `SUBSCRIBE_SKIP 0..407`, and `SUBSCRIBE_END 408`, without group 407 itself. The live reader that joins meanwhile is answered from that copy with `SUBSCRIBE_END 408` and no group. The copy holds the end but not the group, so it must fetch group 407 or ask upstream, per the cache rule in `AGENTS.md` (never serve a partial group as whole, and resolve `Live` only from held state that proves it).

Public API: none. Wire: none.
