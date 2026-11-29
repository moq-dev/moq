# [S] The interop track replacement round flakes on js-native-node over WebTransport

## Goal

`just test interop --all`'s `track replacement js-native-node (webtransport)` case passes every
run, its flake fixed at the root rather than retried.

## Plan

Seen once in three `--all` runs on 2026-11-29 while validating
[moq-dev/moq#9830](https://github.com/moq-dev/moq/pull/9830) (the other two passed, as did the
websocket and Bun cases in all three). The client (`test/interop/clients/js-native/replace.ts`)
never printed its `replacement automatic=64 immediate=2 resumed=2 missing-group-fetch=2` marker
and logged no error: about 64 subscribe updates went through, then nothing until the harness
timeout. Reproduce by looping the case, find where the round stalls, and fix that.
