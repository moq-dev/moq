# [M] doc.moq.dev advertises its agent resources and publishes the MoQ skill

## Goal

doc.moq.dev closes the two docs-site gaps isitagentready.com found that the
0.22 cut does not: pages carry `Link` headers pointing agents at the site's
agent resources, and `/.well-known/agent-skills/index.json` publishes
`skills/moq/SKILL.md`, so `npx skills add https://doc.moq.dev` installs the
skill deployed with the docs. The fixes land on `main` and ship with the next
release.

## Plan

- Baseline: the maintainer's 2026-11-29 scan of the live site ("Content
  Site" profile). robots.txt, sitemap, Markdown negotiation, AI bot rules, and
  Content Signals failed only because `release` lacks the doc worker;
  [doc-markdown.md](/quest/0.22.0/release/doc-markdown.md) checks them after the
  cut. Fix nothing for them here.
- Link headers: `doc/worker.ts` already fronts every page; add a `Link`
  header with each page's Markdown copy (`rel="alternate"; type="text/markdown"`)
  and `/llms.txt`, using registered relations where one fits.
- Agent skills: generate `index.json` at doc build per the
  [Agent Skills Discovery v0.2.0 draft](https://github.com/cloudflare/agent-skills-discovery-rfc)
  (`$schema`, and per skill `name`, `type: "skill-md"`, `description` from the
  SKILL.md frontmatter, `url`, `digest: "sha256:<hex>"` over the served
  bytes), and serve the SKILL.md beside it at
  `/.well-known/agent-skills/moq/SKILL.md`. Derive both from
  `skills/moq/SKILL.md` so the digest cannot drift.
- Install command: switch `doc/setup/agent.md` and
  `doc/public/setup/agent/prompt.md` to `npx skills add https://doc.moq.dev`,
  and replace the copy in `skills/README.md` with a link to `doc/setup/agent.md`,
  after confirming `npx skills add http://localhost:<port>` installs the skill
  from `wrangler dev`. If the CLI cannot
  ([vercel-labs/skills#985](https://github.com/vercel-labs/skills/issues/985)
  reported a miss), keep `npx skills add moq-dev/moq` and say why in the PR.
- Verify against the PR's own build (`wrangler dev` with `curl`), not a
  rescan, since fixes reach doc.moq.dev only at the next release.
- Skip, and name in the PR with this reason: Search for Agents (dropped
  2026-11-28: the zone toggle indexes `https://moq.dev`, not the docs, and
  no major agent reads `/.well-known/search`), and DNS-AID, API catalog, MCP
  server card, WebMCP, and ARD (the docs run no API or agent service).
- Decided 2026-11-29 (maintainer, /quest-plan):
  - ✅ rewrite this quest and start now with the scan as baseline (rejected:
    a separate skill quest, dropping the skill index). It sits in m3 because
    m4 waits on the cut.
  - ✅ switch the install command once verified locally (rejected: keep the
    GitHub command).

## Related

- [doc.moq.dev's robots.txt](/quest/0.22.0/release/doc-markdown.md) - the cut fixes the rest of the scan
