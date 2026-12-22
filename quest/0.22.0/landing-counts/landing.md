# [S] Verify automatic kuic landing filings on main

## Goal

Every unaccepted kuic control movement or failed count files a release
blocker in `0` naming the landing. Verify the [landing count](/bench/README.md#kuic)
on protected main without gating the merge queue.

## Plan

Verify that a scratch control change files a blocker naming its PR within
minutes, its revert passes, and an unrelated landing runs nothing. Check
that the count uses `public-async` and only the hosted reporter writes.

Decided 2026-12-19 (maintainer,
[dotfiles rollout quest](https://github.com/kixel-ai/dotfiles/blob/main/quest/m0/admit-moq-kuic-landing.md)):
✅ run the count on `public-async`, so it never competes with merge-queue
candidates (rejected: the `public` pool; GitHub-hosted runners). For this
workflow it supersedes the measurement-job exclusion in
[public-async CI](/quest/0.22.0/ci-public-async-runners.md).

Quest checks the artifact SHA against the push head. The queue lands one
squash at a time. Cover earlier affected commits in multi-commit pushes
without attributing them to an unrelated head. Until then, check their PR
reports and file misses manually, preserving the batch deduplication rule.

## Waiting

- kixel-ai/dotfiles: Admit the workflow at `refs/heads/main` to the live `public-async` group and verify its first run ([dotfiles#1244](https://github.com/kixel-ai/dotfiles/issues/1244)). GitHub refuses the entry until the file is on `main`, so this follows the landing. Until then each count queues without a runner for up to 24 hours. Rerun any that expired.
