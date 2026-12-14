# [XS] Provision sealed test archive and read-only credential for invariants audit

## Goal

Provision one sealed test archive recording per deployed storage backend and a verifiable LIST/GET-only credential in `bws`, and record their bucket, prefix, region, and secret name in [audit invariants](/quest/0.24/audit-invariants.md) so the next invariants audit samples real deployed archives instead of synthetic stores alone. Non-goals: modifying production relay configs or granting write access.

## Plan

Follow-up from the 2026-12-06 invariants audit ([moq-dev/moq#10857](https://github.com/moq-dev/moq/pull/10857)).

- Prefer one sealed test recording per deployed storage backend in one region that includes a recorder restart or track re-add.
- Store a verifiable LIST/GET-only read credential for those prefixes in Bitwarden Secrets Manager (`bws`) under a documented name, verifying its read-only grant without writing.
- Once provisioned, record the bucket, prefix, region, and `bws` secret name in the [audit plan](/quest/0.24/audit-invariants.md) (never printing secret values).

Public API: none. Wire: none.

## Waiting

- Maintainer (action): provision a sealed test archive recording per deployed storage backend (one region, ideally with a recorder restart or track re-add) and a verifiable LIST/GET-only credential in `bws`, then record or supply the bucket, prefix, region, and `bws` secret name (verify by listing and reading the recording without write permissions)

## Closes

- [#10912](https://github.com/moq-dev/moq/issues/10912)

## Related

- [Audit invariants](/quest/0.24/audit-invariants.md) - samples the provisioned archive on its next scheduled run
