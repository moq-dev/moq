# [S] Give kuic's sans-io harness a wall clock

## Goal

No `kuic` test reaches the host wall under `KIO_DENY_HOST_WALL=1`: `kuic::connection::Conn::populate_packet` (388) and `kuic::endpoint::Endpoint::retry` (11) stamping NEW_TOKEN and Retry tokens, and `kuic::bloom_token_log` tests (4) calling `Wall::now()`.

## Plan

- The `Pair` harness drives explicit instants but installs no wall clock; install one that advances with those instants so token stamping reads the harness's time.
- Give the `bloom_token_log` tests an explicit wall time instead of `Wall::now()`.
