# [S] Fix stream_limits::javascript_over_websocket unroutable failure on macOS

## Goal

Diagnose and fix the repeatable `stream_limits::javascript_over_websocket` failure on macOS (arm64, Bun 1.4.4), where the JS reader receives `Stream: unroutable` (code 54) from `js/net/src/origin.ts` right after the `limits` announce arrives.

## Plan

- Reproduces deterministically on macOS with `cd test && bash ../sh/local.sh cargo nextest run --locked -p moq-tokio --test integration -E 'test(/^stream_limits::/)' --run-ignored only`.
- Trace why `js/net/src/origin.ts` (`#settled` -> `absent` -> `unroutable`) settles the subscription as absent before the announced route is usable, fix the root cause (never with sleeps or retries), and add a deterministic unit test reproducing the ordering.

## Hosts

- macos - reproduces repeatably on macOS arm64

## Closes

- [#10704](https://github.com/moq-dev/moq/issues/10704)
