# [S] Bring kuic's negotiated4 backup receive row back under its 8% multipath budget

## Goal

`nix develop --command just bench-kuic count` passes on `main` again: `receive_lease_counted_negotiated4_backup[read/streams_1/packets_2]` costs at most 8% more instructions than its one-path row `receive_lease_counted[read/streams_1/packets_2]`, or a maintainer records a different budget for it in `bench/kuic.py` and `bench/README.md`.

## Plan

- Found by [moq-dev/moq#11516](https://github.com/moq-dev/moq/pull/11516): its merge-base (`main` 2026-12-12) already measures 3,273,428 against 3,030,709 instructions (+8.01%, bound +8.00%), so every kuic PR's count run exits non-zero on a row it did not move.
- Attribute the extra instructions with the count run's Callgrind by-function table for the backup row against the one-path row, then remove the cause in the many-path receive route (recent candidates: [#11395](https://github.com/moq-dev/moq/pull/11395), [#11325](https://github.com/moq-dev/moq/pull/11325)).
