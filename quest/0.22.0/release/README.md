# Publish and adopt the 0.22 line

## Goal

The `0.22` line's published artifacts are verified from their registries,
publication-dependent cleanup and downstream adoption finish, and on-demand
patch cuts ship from `release` through the recurring
[on-demand cut](/quest/0.22.0/release/cut.md).

## Plan

Readiness, publication, adoption, and rollout are distinct stages (decided
2026-10-13). Each child here is a post-publication proof or adoption step for
artifacts a cut already shipped, or the recurring on-demand cut itself.
Post-publication proofs whose artifacts wait on the next breaking cut (such as
[c-publish](/quest/parked/c-publish.md)) live in the holding milestone behind
[the cycle cut](/quest/0.24/cycle-cut.md), which moves them here (into its
successor fixes milestone's `release/`) once it publishes them.

Verify artifacts from their registries before downstream pin migrations.
Before each bump, check the [0.22 downstream consumer audit](https://github.com/moq-dev/moq/blob/bac4c7479648f7e127071a1fc8df3b2133f661dd/BREAKING.md#2-downstream-consumer-audit)
for repository-specific changes beyond the package migration guides.
Downstream staging, mixed-version upgrade and rollback, canaries, and broad
rollout follow publication and require their own operator authorization. Do
not mark production stability proven merely because upstream artifacts
published.
