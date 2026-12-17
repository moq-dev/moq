# [M] Serve git.moq.dev straight from the Pages bucket

## Goal

`git.moq.dev` serves each nightly report straight from the public `pages-moq-dev` Cloudflare R2 bucket (moved off Backblaze B2 in [retire-infra-nix](/quest/0.22.0/ci/retire-infra-nix.md)), so a writer publishes by syncing only its own `site/<directory>/` and nothing reassembles or redeploys GitHub Pages. Every report URL stays the same.

## Plan

Raised by the review of [moq-dev/moq#11479](https://github.com/moq-dev/moq/pull/11479). That PR keeps GitHub Pages as the serving layer: each of the 4 writers downloads every other writer's directory, regenerates the landing page, and deploys the whole tree under the shared `benchmark-pages` lock. The bucket already holds every rendered directory publicly.

Updated 2026-12-15 (maintainer policy from [moq-dev/moq#12085](https://github.com/moq-dev/moq/issues/12085)): Backblaze B2 stays strictly for `moq.pro` storage; `pages-moq-dev` moves to Cloudflare R2 in [retire-infra-nix](/quest/0.22.0/ci/retire-infra-nix.md), so serving `git.moq.dev` straight from the bucket targets R2 rather than B2.

If chosen:

- Serve `git.moq.dev` from the `pages-moq-dev` R2 bucket's `site/<path>` prefix. A directory URL (`/`, `/<dir>/`) needs `index.html`, so serve it through a small Cloudflare Worker with a native R2 binding (or a Transform Rule if R2 custom domains handle the prefix/index rewrite).
- Store the landing page in the bucket as `site/index.html`, so each writer rewrites it after its sync.
- Delete `sh/gh/pages-deploy.sh`, the cross-writer download in `sh/gh/pages-publish.sh`, `actions/upload-pages-artifact`, the writers' `pages: write`/`id-token: write`, and the GitHub Pages site. Keep a lock only around `bench/history.json`'s read-append-write in `nightly.yml`.
- `moq-dev.github.io/moq/*` stops resolving. Repoint `smoke.yml`'s default relay history URL, and every doc link, at `git.moq.dev` or the bucket.

## Waiting

- Maintainer: Should `git.moq.dev` move off GitHub Pages and be served straight from the `pages-moq-dev` R2 bucket through Cloudflare?
  - Serve from R2 (Recommended) - each writer syncs only its own directory, and the Pages deploy, the site reassembly, and the cross-workflow lock all go away
  - Keep GitHub Pages - no Cloudflare Worker to own, and `moq-dev.github.io/moq/*` keeps working, at the cost of every writer reassembling and redeploying the whole site

## Required

- [gh-pages deletion](/quest/0.22.0/ci-report-history-storage.md) - the bucket must be the only source of the site first
- [Hand off infra/nix and infra/mbx to shared R2 caches and move Maven to R2](/quest/0.22.0/ci/retire-infra-nix.md) - moves `pages-moq-dev` from B2 to R2 first
