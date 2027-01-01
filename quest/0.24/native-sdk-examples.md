# [S] Add standalone runnable examples for C++ and C SDKs

## Goal

Provide minimal, standalone publish/subscribe examples for the active C++ and C bindings (`cpp/moq/`, `c/moq/`) so `doc/setup/examples.md` and each active SDK's README point new adopters at clean copy-pasteable starter programs instead of internal `test/interop/clients/` harness binaries.

Non-goals: adding new feature examples for frozen `swift/`, `kt/`, or `go/` bindings (`AGENTS.md` restricts them to bug fixes and compile compatibility), replacing the interop test clients in `test/interop/clients/`, or changing any binding public API.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` adoption audit): ✅ defer native SDK standalone examples to `0.24` (after `0.23` API cuts and alongside `sdk/` layout consolidation) (rejected: building all native SDK examples in `0.22.x`).

Updated 2027-01-01 (maintainer, `/quest-plan` vision backlog audit): ✅ narrow scope to active `cpp/` and `c/` bindings, dropping frozen `swift/` and `kt/` examples per `AGENTS.md`.

Steps:

1. Add one concise, standalone publish/subscribe example per active native binding (`cpp/moq/`, `c/moq/`, respecting the post-`sdk/` layout if [sdk-directory-and-manifest](/quest/0.24/repo-layout/sdk-directory-and-manifest.md) has landed), compiled by each language's existing check suite.
2. Update `doc/setup/examples.md` and each active binding's `README.md` and `doc/lib/<lang>/index.md` to link the standalone examples instead of `test/interop/clients/`.

Public API: none. Wire: none.

## Related

- [sdk-directory-and-manifest](/quest/0.24/repo-layout/sdk-directory-and-manifest.md) - may relocate native bindings under `sdk/`
