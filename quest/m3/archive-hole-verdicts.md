# [S] Answer an archive's holes the same live and historical

## Goal

`moq-archive` answers a key between two archived entries the same way whether a reader gets it from a live replay or from a historical fill: skipped when the source skipped it, not found when the archive lost it.

## Plan

Split from [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md). A live replay skips the keys between archived entries, while a historical fill of the same hole reports it not found. The index stores entries only, so it cannot tell a skipped key from a lost one. Record the source's skips in the index (as runs, so a sparse track costs one record per run), then have the replay and the fill both answer from it.

## Related

- [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) - the publisher accounting archive replay follows
