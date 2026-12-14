# [S] Bring kuic's negotiated4_backup row back under its 8% bound on main

## Goal

`nix develop --command just bench-kuic count` passes on `main` again: `receive_lease_counted_negotiated4_backup[read/streams_1/packets_2]` costs at most 8% more instructions than its one-path row, `receive_lease_counted[read/streams_1/packets_2]` (`NEGOTIATED_BOUND` in `bench/kuic.py`, set by the maintainer on [moq-dev/moq#11395](https://github.com/moq-dev/moq/pull/11395)). Until then every kuic PR's per-PR count exits 1 on a miss it did not cause.

## Plan

Found on [moq-dev/moq#11528](https://github.com/moq-dev/moq/pull/11528): on azure-x64 (Intel Xeon 6973P-C), base `c8a572b89744` counts 3273428 for the backup row against 3030709 for the one-path row, +8.009%, already over the bound with no change applied. Bisect the commits since #11395 with `bench/kuic.py count --base <commit>` to find what pushed the row over, attribute the functions that moved (`rs/kuic/AGENTS.md`), and remove the cause. Don't raise the bound without a maintainer's call on the PR.
