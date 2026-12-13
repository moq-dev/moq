# [M] Serve git.moq.dev straight from the Pages bucket

## Goal

`git.moq.dev` serves each nightly report straight from the public `pages-moq-dev` Backblaze B2 bucket through Cloudflare, so a writer publishes by syncing only its own `site/<directory>/` and nothing reassembles or redeploys GitHub Pages. Every report URL stays the same.

## Plan

Raised by the review of [moq-dev/moq#11479](https://github.com/moq-dev/moq/pull/11479). That PR keeps GitHub Pages as the serving layer: each of the 4 writers downloads every other writer's directory, regenerates the landing page, and deploys the whole tree under the shared `benchmark-pages` lock. The bucket already holds every rendered directory publicly. `maven.moq.dev` already serves a public B2 bucket from the same account through a Cloudflare CNAME plus a path-rewrite Transform Rule (`infra/README.md`, Bootstrapping the Maven repository, `infra/maven/cloudflare.sh`).

If chosen:

- Point `git.moq.dev` at `f005.backblazeb2.com`, rewriting `/<path>` onto `/file/pages-moq-dev/site/<path>`. A directory URL (`/`, `/<dir>/`) needs `index.html`, which a Transform Rule can't add conditionally, so this probably needs a small Worker in `infra/`.
- Store the landing page in the bucket as `site/index.html`, so each writer rewrites it after its sync.
- Delete `sh/gh/pages-deploy.sh`, the cross-writer download in `sh/gh/pages-publish.sh`, `actions/upload-pages-artifact`, the writers' `pages: write`/`id-token: write`, and the GitHub Pages site. Keep a lock only around `bench/history.json`'s read-append-write in `nightly.yml`.
- `moq-dev.github.io/moq/*` stops resolving. Repoint `smoke.yml`'s default relay history URL, and every doc link, at `git.moq.dev` or the bucket.

## Waiting

- Maintainer: Should `git.moq.dev` move off GitHub Pages and be served straight from the `pages-moq-dev` B2 bucket through Cloudflare?
  - Serve from B2 (Recommended) - each writer syncs only its own directory, and the Pages deploy, the site reassembly, and the cross-workflow lock all go away
  - Keep GitHub Pages - no Cloudflare Worker to own, and `moq-dev.github.io/moq/*` keeps working, at the cost of every writer reassembling and redeploying the whole site

## Required

- [gh-pages deletion](/quest/0.22.0/ci-report-history-storage.md) - the bucket must be the only source of the site first
