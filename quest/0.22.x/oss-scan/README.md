# Security scan: hardening

## Goal

The remaining findings of the 2026-12-15 security scan (`moq-20261215-012`), which need an additive API, a new documented limit, or a change of behavior, are fixed at their root cause.

## Plan

Each quest names the scan findings it closes, and they are independent unless they say otherwise. Start with [catalog limits](/quest/0.22.x/oss-scan/catalog-limits.md), which bounds the input of several others. The archive quests share files, and conflict least in this order: loader, stream, scan.
