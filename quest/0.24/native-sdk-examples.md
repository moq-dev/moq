# [S] Add standalone runnable examples for Swift, Kotlin, C++, and C SDKs

## Goal

Provide minimal, standalone publish/subscribe examples for the Swift, Kotlin, C++, and C bindings so `doc/setup/examples.md` and each SDK's README point new adopters at clean copy-pasteable starter programs instead of internal `test/interop/clients/` harness binaries.

Non-goals: replacing the interop test clients in `test/interop/clients/`, or changing any binding public API.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` adoption audit): ✅ defer Swift, Kotlin, C++, and C standalone examples to `0.24` (after `0.23` API cuts and alongside `sdk/` layout consolidation) while shipping Rust and JS flagship examples first in [flagship-examples](/quest/0.22.x/adoption/flagship-examples.md) (rejected: building all native SDK examples in `0.22.x`).

Steps:

1. Add one concise, standalone publish/subscribe example per native binding (`swift/`, `kt/`, `cpp/moq/`, `c/moq/`, respecting the post-`sdk/` layout if [sdk-directory-and-manifest](/quest/0.24/repo-layout/sdk-directory-and-manifest.md) has landed), compiled by each language's existing check suite.
2. Update `doc/setup/examples.md` and each binding's `README.md` and `doc/lib/<lang>/index.md` to link the standalone examples instead of `test/interop/clients/`.

Public API: none. Wire: none.

## Related

- [flagship-examples](/quest/0.22.x/adoption/flagship-examples.md) - Rust and TypeScript flagship examples
- [sdk-directory-and-manifest](/quest/0.24/repo-layout/sdk-directory-and-manifest.md) - may relocate native bindings under `sdk/`
