# Security scan: urgent fixes

## Goal

The fixes from the 2026-12-15 security scan (`moq-20261215-012`) that can't wait for a milestone are on `main`, each small enough to port to `release`.

## Plan

The quests are independent and can run in parallel. Some link a private advisory that only maintainers can read. Their PRs describe the rule being enforced, never what a peer could do without it. [Backport](/quest/0.22.0/oss-scan/backport.md) ports them, and [publish-advisories](/quest/0.22.0/oss-scan/publish-advisories.md) publishes the details afterwards.
