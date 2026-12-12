# [M] Guard kio::clock::origin() in tests

## Goal

`kio::clock::origin()` (the anchor behind `moq_net::Timestamp` and `moq-stats`' `since_epoch`) is covered by the `KIO_DENY_HOST_WALL=1` guard, and every test it newly catches is fixed at the root.

## Plan

- Guard `origin()` the way `wall()` is guarded (still dormant), rerun the census with the variable set, and fix the new groups; file any group too large for this quest as a sibling quest.
