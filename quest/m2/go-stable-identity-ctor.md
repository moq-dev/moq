# [XS] Go builds a stable identity only through a constructor

## Goal

Go callers cannot build a stable route identity with an epoch but no ID, matching the approved route-identity shape every other binding already follows.

## Plan

Decided 2026-12-03 (maintainer, 0.22 API review https://github.com/moq-dev/moq/pull/10380, decision 6): ✅ add `moq.NewStableIdentity(id *Identity, epoch uint64) StableIdentity` beside the alias in `go/wrapper/types.go` and point the alias doc and `go/wrapper/origin.go`'s route docs and examples at it (rejected: a Go-owned struct refusing nil at lowering, the runtime check the approval rejected; leaving it documented).

Keep the `StableIdentity = ffi.MoqStableIdentity` alias. Decide in the PR whether the constructor refuses a nil `id` (panic or error) or takes a non-pointer, whichever Go's generated types allow most simply.

Public API: additive for Go only. Sync: Go wrapper only; no `moq-ffi` or other binding change.
