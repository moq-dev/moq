# [S] Resume an archive from object tables alone

## Goal

A recorder that resumes a broadcast, in the same process or after a restart, never downloads stored media to find where it left off.

## Plan

From the 2026-12-15 security scan (ANT-2026-PID1SMTJ). `rs/moq-archive/src/producer/resume.rs` downloads and decodes each track's newest object to learn four fields, all of which its table holds.

Read just the table with a ranged GET, sharing the reader `moq_archive::Consumer` serves metadata from ([moq-dev/moq#13563](https://github.com/moq-dev/moq/pull/13563)). [archive-cut](/quest/0.22.x/archive-cut.md) bounds a table's size with the object's. With `info_refresh` set, the first rewrite still reads each newest object, since it stores those exact bytes again.

Don't keep resume state in memory instead: another recorder may have advanced the prefix (`Config::exclusive` is off by default), and identities that never return would pile up. Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-PID1SMTJ.
```
