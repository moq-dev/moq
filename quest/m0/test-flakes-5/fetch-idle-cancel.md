# [S] A relay keeps its upstream subscription while a one-shot fetch waits

## Goal

`CLI FETCH rust -> rust` in `just test interop` never fails because the relay cancelled its upstream subscription as idle while a one-shot fetch still waited on it. The race is reproduced deterministically (by slowing the fetch, never by loading the host), checked against `main`, and fixed at its cause.

## Plan

Seen once on [moq-dev/moq#9969](https://github.com/moq-dev/moq/pull/9969) after a merge of `main`: the relay cancelled its upstream subscription as idle while the fetch was pending, then three reruns and the final `just test interop --all` passed. Unknown whether `main` has it. A pending fetch should count as demand for the idle check, or the fetch should hold its own upstream request; find which path drops it.

Decided 2026-12-01 (maintainer, /quest-run): ✅ an m0 quest, since a green Interop gates the 0.22 cut (rejected: an m3 flake quest). It follows this epic's rules: if it no longer reproduces on `main`, find the fixing PR and delete it. Since the 2026-12-01 release model Interop no longer gates the cut; whether this epic moves to m3 waits on [interop green](/quest/m0/interop-green/README.md).
