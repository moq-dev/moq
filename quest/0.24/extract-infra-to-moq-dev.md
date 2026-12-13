# [M] Move remaining infra/ workers and bucket configs to moq-dev/moq.dev

## Goal

Delete `infra/` (`apt`, `rpm`, `go`, `maven`, `moq-sh`, `corpus`, and `infra/README.md`) from `moq-dev/moq` once `retire-infra-nix` deletes `infra/nix` and `infra/mbx` and `moq-dev/moq.dev` adopts the remaining Workers and bucket configurations, leaving only thin publish/trigger calls in `moq`'s release workflows.

Non-goals: changing live public endpoints (`apt.moq.dev`, `rpm.moq.dev`, `go.moq.dev`, `maven.moq.dev`, `moq.sh`, `corpus.moq.dev`) or modifying the `nix.kixel.quest` / `mbx` handoff owned by `retire-infra-nix`.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan` repository organization): ✅ move all remaining `infra/{apt,rpm,go,maven,moq-sh,corpus}` directories to `moq-dev/moq.dev` (which already owns `moq.dev`'s Workers and infrastructure) once `retire-infra-nix` removes `infra/nix` and `infra/mbx` (rejected: creating a new `moq-dev/infra` repo; moving only Cloudflare Workers while leaving upload scripts; keeping `infra/` in `moq`).

Steps:

- Confirm `moq-dev/moq.dev` has adopted `apt`, `rpm`, `go`, `maven`, `moq-sh`, and `corpus` ([moq-dev/moq.dev#347](https://github.com/moq-dev/moq.dev/issues/347)) and live domains deploy cleanly from `moq-dev/moq.dev`.
- Update `moq`'s release workflows and publishers (`apt-repo.yml`, `rpm-repo.yml`, `release-kt-*.yml`, `moq-sh.yml`, `video.yml`, and `sh/go/publish-ffi.sh` / `just go publish-ffi`, including its `--dry-run` path which currently resolves `infra/go` before checking `--dry-run`) to use the minimal publish/dispatch interface provided by `moq-dev/moq.dev` (or inline thin upload calls without Worker code in `moq`). Verify both `publish-ffi --dry-run` and that a newly published Go FFI version resolves through `go.moq.dev` before deleting `infra/go/`.
- Delete `infra/`, `mod infra` in `justfile`, `sh/js/workers.sh` (keeping `demo/pub`'s Worker check covered), and the `workers` / `moq_sh` modules in `sh/dispatch.sh` / `quest.toml`.
- Update `doc/setup/repository.md`, `README.md`, and `.github/workflows/` references.
- Verify with `just ci`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [Hand off infra/nix and infra/mbx](/quest/0.22.0/ci/retire-infra-nix.md) deletes `infra/nix/` and `infra/mbx/`; check once neither directory exists on `main`.
- moq-dev/moq.dev: [moq-dev/moq.dev#347](https://github.com/moq-dev/moq.dev/issues/347) adopts `infra/{apt,rpm,go,maven,moq-sh,corpus}` and verifies live deploys from `moq-dev/moq.dev`; check once that issue is closed.

## Related

- [Hand off infra/nix and infra/mbx to shared nix.kixel.quest and public B2 mbx cache](/quest/0.22.0/ci/retire-infra-nix.md) - removes `infra/nix` and `infra/mbx` first
