# [L] Audit invariants

## Goal

Run the `invariants` audit: `quest audit invariants` prints what it checks, what each finding becomes, and how to plan its next run.

## Plan

Check first for invariants and proof gaps outside the scopes already owned by
[the lite-07 wire audit](/quest/m2/lite07-wire-invariants.md) and
[the Rust core proof quests](/quest/m4/formal-invariants/README.md).

## Audit

- invariants

## Required

- [Release cut](/quest/m3/release/cut.md) - the release in flight ships before this run starts
