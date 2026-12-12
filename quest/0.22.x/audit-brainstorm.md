# [L] Brainstorm simplifications and bold bets

## Goal

Step back across the codebase, `quest/` tree, recent history, and telemetry to surface what to delete, simplify, unify, or replace, challenge settled decisions or undercut quests that clash with reality, and propose concrete bold bets or throwaway spikes. Look for deletable layers, shims, duplicate subsystems, and legacy paths; open quests or settled decisions that clash with how the code evolved; repeated pain (multi-round review churn, mid-PR `quest advise` calls, closed-unmerged PRs, recurring `## Caused by` escapes via `quest query`); and state-of-the-art rewrites testable by a quick measurable spike. Filter out tracked or in-flight work (`quest pr list`, open quests). Never delete open quests or rewrite settled plans yourself: put every proposed deletion, plan rewrite, decision reversal, or spike as a `Maintainer:` choice list under PR `## Waiting` or as a `## Waiting` follow-up quest with rationale and measurable outcome. This is a headless audit, distinct from interactive `/quest-brainstorm`. Run per [Recurring audits](/quest/README.md).

## Plan

Recreate this audit in `quest/0.24/` gated on `/quest/0.24/cycle-cut.md`
once the versioned milestone resplit creates the cycle cut.

## Role

- advice
