# [S] Bound kuic's per-packet reassembly, ACK, and CID work

## Goal

`kuic` does work proportional to what a packet carries: a stream returns its reassembly storage with its credit, a datagram larger than we advertise is dropped, an ACK costs its ranges plus the packets it covers, and only a connection ID that was still active queues an endpoint event.

Non-goal: the reassembly redesign, in [kuic-assembler](/quest/0.22.0/oss-scan/kuic-assembler.md).

## Plan

From the 2026-12-15 security scan (ANT-2026-KZD85923, H42XX5I4, 1OWMNYZI, T2JIXDH9, I63T8AJT). The fix plan is in private advisories [GHSA-rgp6-92fr-479w](https://github.com/moq-dev/moq/security/advisories/GHSA-rgp6-92fr-479w), [GHSA-jv37-26h5-2j99](https://github.com/moq-dev/moq/security/advisories/GHSA-jv37-26h5-2j99), [GHSA-p542-wf4g-hw44](https://github.com/moq-dev/moq/security/advisories/GHSA-p542-wf4g-hw44), [GHSA-cchp-64r2-mmw4](https://github.com/moq-dev/moq/security/advisories/GHSA-cchp-64r2-mmw4), and [GHSA-5m4r-7r6f-4jxj](https://github.com/moq-dev/moq/security/advisories/GHSA-5m4r-7r6f-4jxj). Keep their details out of the PR, commits, and test comments until they publish.

Keep the change small enough to backport. Explain `just bench-kuic count`, and record each change in `rs/kuic/README.md`. Public API: none. Wire: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-KZD85923.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-H42XX5I4.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-1OWMNYZI.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-T2JIXDH9.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-I63T8AJT.
```
