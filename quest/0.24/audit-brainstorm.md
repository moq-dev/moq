# [L] Brainstorm simplifications and bold bets

## Goal

Step back across the codebase, `quest/` tree, recent history, and telemetry to surface what to delete, simplify, unify, or replace, challenge settled decisions or undercut quests that clash with reality, and propose concrete bold bets or throwaway spikes. Look for deletable layers, shims, duplicate subsystems, and legacy paths; open quests or settled decisions that clash with how the code evolved; repeated pain (multi-round review churn, mid-PR `quest advise` calls, closed-unmerged PRs, recurring `## Caused by` escapes via `quest query`); and state-of-the-art rewrites testable by a quick measurable spike. Filter out tracked or in-flight work (`quest pr list`, open quests). Never delete open quests or rewrite settled plans yourself: put every proposed deletion, plan rewrite, decision reversal, or spike as a `Maintainer:` choice list under PR `## Waiting` or as a `## Waiting` follow-up quest with rationale and measurable outcome. This is a headless audit, distinct from interactive `/quest-brainstorm`. Run per [Recurring audits](/quest/README.md).

## Plan

Decided 2026-12-14 (afk, /quest-afk): use the last three complete weeks
(Monday through Sunday, UTC) for comparison. Also scan history since the last
[audited tree](https://github.com/moq-dev/moq/commit/535ea8baac85b973bc856d4cad6cb34e1302f325)
for older decisions a short sample could miss.

In [the last run](https://github.com/moq-dev/moq/pull/11879), 949 merged or
closed PRs opened November 23 through December 13 had review records.
Of those, 708 had multiple rounds. Recount with `quest query` on
`moq-dev/moq`, joining `v_pulls` to `v_pr_review_rounds` by repository and
number. Count distinct `(head, run, round)` per PR so two reviewers count
once. Check closed PRs against later landings before treating them as
abandoned work.

Look for `v_session_pulls` advising sessions between opening and closing,
especially after review started. Confirm calls against the PR before
inferring why. Group `v_escaped_bugs` by culprit and distinct fix PRs in
the same window by `found_at`. One incident can produce several fixes.

## Role

- advice

## Scheduled

- 2026-12-21 - one week after the previous audit

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - run again after the breaking release
