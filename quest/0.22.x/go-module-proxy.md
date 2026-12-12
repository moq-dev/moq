# [S] Go module proxy

## Goal

`moq.dev/moq-ffi` is served from a static GOPROXY that we host, so its
staticlibs never enter git. `go get moq.dev/moq-ffi` keeps working with no
extra step, through proxy.golang.org and with `GOPROXY=direct`. Every
published version, old and new, verifies against sum.golang.org. The
`moq-dev/moq-go-ffi` mirror stops receiving releases and is archived.

Each release used to add about 61 MiB of compressed static libraries to git.

## Plan

The `infra/go` Worker serves `go.moq.dev` from the `go-moq-dev` bucket.
`sh/go/publish-ffi.sh` publishes each release there. The release job still
checks the vanity tag to choose between the proxy and the archived mirror.

Remove the remaining mirror support from the release tooling:

- `sh/go/publish-ffi-mirror.sh`, `sh/go/ffi-origin.sh`, and their
  `publish-ffi-mirror` and `ffi-origin` recipes in `go/justfile`.
- The `git` steps of the `publish` job in `release-go-ffi.yml`, which then
  needs no moq-bot token, and the `git` case of the wrapper gate in
  `release-go.yml`, which then queries `go.moq.dev` alone.
- `sh/go/package-ffi.sh`'s GitHub 100 MiB size check and its
  `--skip-size-check` flag, which `sh/go/stage.sh` passes. `sh/go/modzip`
  enforces the module zip's own limits.
- The cutover text in `go/ffi/README.md` and the `just go ffi-origin` check in `infra/README.md`.

On 2026-11-21, `just infra go backfill` and `just infra go verify` covered
all 46 versions through both the direct and public proxies. After
[the release branch switched publishers](https://github.com/moq-dev/moq/pull/9844),
the proxy also listed v0.4.28, the mirror's last tag. Keep the backfill path
for mirror-only versions. Its `sh/go/modzip` reproduces the hash sum.golang.org
pinned for v0.4.27.

Decided 2026-12-11 (maintainer, /quest-run): archive the
[Go FFI mirror](https://github.com/moq-dev/moq-go-ffi) after
[v0.22.3 published to go.moq.dev](https://github.com/moq-dev/moq/actions/runs/48706713441/job/149760862970).
The proxy lists v0.22.3 and `gh api repos/moq-dev/moq-go-ffi --jq .archived`
returned `true`.

## Related

- [Go per-platform lib modules](/quest/0.22.x/go-ffi-platform-modules.md) - splits the staticlibs per platform, out of this quest
