# [XS] Go builds a stable identity only through a constructor

## Goal

Go callers build a stable route identity through a constructor that takes the ID and epoch together, so the documented way never yields an epoch without an ID. The `StableIdentity` alias stays, so a struct literal (`&moq.StableIdentity{Epoch: 1}`) still compiles; the docs steer callers away from it.

## Plan

Decided 2026-12-03 (maintainer, 0.22 API review https://github.com/moq-dev/moq/pull/10380, decision 6): ✅ add `moq.NewStableIdentity(id *Identity, epoch uint64) StableIdentity` beside the alias in `go/wrapper/types.go` and point the alias doc and `go/wrapper/origin.go`'s route docs and examples at it (rejected: a Go-owned struct refusing nil at lowering, the runtime check the approval rejected; leaving it documented).

Keep the `StableIdentity = ffi.MoqStableIdentity` alias. Take the identity by non-nil value or pointer as Go's generated types allow most simply, without adding a runtime check at lowering. Switch the wrapper's own examples and tests (`go/wrapper/moq_test.go`) to the constructor.

Public API: additive for Go only. Sync: Go wrapper only; no `moq-ffi` or other binding change.
