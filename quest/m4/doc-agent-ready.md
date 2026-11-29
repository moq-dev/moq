# [S] doc.moq.dev passes isitagentready.com's docs-site checks

## Goal

Once the deployed doc worker serves the Markdown copies, sitemap, and
robots.txt, a scan of `https://doc.moq.dev` on
[isitagentready.com](https://isitagentready.com) with the "Content Site" profile
passes every check that fits a documentation site, and this quest's PR fixes the
ones that fail. The scan runs once; nothing re-runs it.

## Plan

- The scanner is a web form with no API, so drive it in a browser and record
  the result, check by check, in the PR's `## Validation`. The scan is the
  baseline: a fix reaches doc.moq.dev only at the next release, so verify each
  fix against the PR's own build (`wrangler dev` with `curl`), not a rescan.
- Fix each failing check that fits a docs site in this PR. Likely the only gap:
  no `Link` response header points agents at `/llms.txt` or a page's `.md` copy
  (`doc/worker.ts` already fronts every page and could add it).
- Skip Search for Agents: the maintainer dropped it on 2026-11-28 because the
  zone toggle indexes `https://moq.dev` rather than the docs subdomain, and
  `/.well-known/search` is a Cloudflare convention no major agent reads yet.
  Skip the commerce, OAuth, MCP, and A2A checks, since the docs have no API.
  Name each skipped check and its reason in the PR.
- Decided 2026-11-28 (maintainer, /quest-plan): ✅ scan once and fix gaps
  (rejected: scan once and report only, drop).

## Required

- [doc.moq.dev's robots.txt](/quest/m3/release/doc-markdown.md) - the deployed worker serves robots.txt, the sitemap, and Markdown negotiation
