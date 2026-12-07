# [S] Start each moq-srt --program all clock at send time

## Goal

`moq import srt --program all` passes chunk send times through `ts::Programs` so each program's broadcast clock starts at the sender's send time rather than after SRT receive latency, matching single-program SRT from [moq-dev/moq#10676](https://github.com/moq-dev/moq/pull/10676).

Non-goals: adding `ts::Republish` on clock steps for `--program all` (unless trivially shared without broadening scope).

## Plan

Imported 2026-12-06 from [moq-dev/moq#10882](https://github.com/moq-dev/moq/issues/10882) (follow-up from [moq-dev/moq#10676](https://github.com/moq-dev/moq/pull/10676)).

In `rs/moq-srt/src/ts.rs`, `Publisher::set_lag` only reaches `Importer::One`; `Importer::All(Box<ts::Programs>)` still anchors each program's `sync.clock` at arrival (+70 to 367 ms late across 20-300 ms SRT latency).

Steps:
- Pass payload send times through `ts::Programs` -> `Demux::push`, and have each program's `Import` place its first timestamp at the send time of the chunk carrying it.
- Add a regression test in `moq-srt` verifying that `--program all` anchors each program's `sync.clock` at send time across non-zero SRT receive latency.

Public API: none (or additive internal plumbing on `ts::Programs` if exposed). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10676](https://github.com/moq-dev/moq/pull/10676) merges to `main`. Check with `gh pr view 10676 --repo moq-dev/moq --json state`.

## Closes

- [#10882](https://github.com/moq-dev/moq/issues/10882)
