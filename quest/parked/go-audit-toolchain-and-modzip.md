# [XS] Bump Go toolchain past GO-2026-7038 and audit sh/go/modzip

## Goal

Bump the `quest` flake input once Go 1.27.5 or newer is available and extend `sh/go/audit.sh` to run `go mod verify` and `govulncheck ./...` on `sh/go/modzip` alongside `govulncheck ./...` on both staged Go SDK modules so `just sdk go-audit` passes across all three.

## Plan

Follow-up from [moq-dev/moq#11817](https://github.com/moq-dev/moq/pull/11817), where the dev shell's Go 1.27.3 reproduced [GO-2026-7038](https://pkg.go.dev/vuln/GO-2026-7038) in both `just sdk go-audit` and a separate scan of `sh/go/modzip` (reaching `json.Marshal` in `WindowProducer.Push` and `modzip`'s version metadata writer).

Steps:
- Bump the `quest` flake input (`flake.lock`) once `quest/nixpkgs` provides Go 1.27.5 or newer (keeping `nixpkgs.follows = "quest/nixpkgs"` shared; never override `nixpkgs` locally) and confirm `go version` selects a patched release.
- Extend `sh/go/audit.sh` to also audit `sh/go/modzip` directly using its checked-in `go.mod`/`go.sum` (running `go mod verify` and `govulncheck ./...` without `GOFLAGS=-mod=mod`, alongside `govulncheck ./...` on the two staged SDK modules `go/ffi` and `go/wrapper`) and propagate failures from any of the three modules.
- Verify `just sdk go-audit` passes cleanly across all three modules and run `just ci`.

Public API: none. Wire: none.

## Waiting

- kixel-ai/quest: shared `nixpkgs` input provides Go 1.27.5 or newer (check `flake.nix`'s `quest/nixpkgs` pin; never override `nixpkgs` locally)

## Closes

- [#12063](https://github.com/moq-dev/moq/issues/12063)
