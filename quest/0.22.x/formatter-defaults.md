# [L] Adopt formatter defaults after evaluating Bun

## Goal

Every language uses its formatter's default style instead of repository-specific
formatting overrides, and editors, `just check`, and `just fix` agree. YAML and
Markdown are formatted too. Evaluate whether `bun fmt`
and `bun lint` replace Biome before the coordinated reformat; adopt defaults
even if the evaluation keeps Biome.

## Plan

Remove style overrides, including indentation, line widths, and quoting, from
formatter configuration and command flags. Make EditorConfig mirror each
selected formatter's defaults, including spaces for YAML and Markdown
frontmatter, instead of imposing a custom global style. Keep lint rules,
parser capabilities, and exclusions that protect generated, vendored, or
byte-sensitive files. Use the selected formatter's defaults where a language
has no single standard style; do not invent a replacement repository style.
Empty the root `.rustfmt.toml` rather than deleting it: rustfmt otherwise
walks past the repository root and applies a parent checkout's config.

Coordinate the repository-wide reformat with the Bun decision so files do not
first change to Biome defaults and then to Bun's. Native languages join the
same migration even though Bun does not format them. Until then, keep the
current formatting configuration and checks.

The existing Bun evaluation requires Bun 1.5+ in nixpkgs (which shipped stable
`bun lint` with 1,048 rules including 62 type-aware rules and JS plugins, plus
Prettier-compatible `bun fmt`). Compare lint coverage, equivalents for every
custom ban (including the Grit plugins in `biome.jsonc`, `noImportCycles`,
`noRestrictedGlobals`/`noRestrictedImports`, Vue template checks, and CSS
formatting), and wall time of lint and format steps on this workspace. Switch
only if lint coverage improves; formatting speed alone does not justify
splitting the tools. If Biome wins, use its defaults and the existing native
formatters' defaults.

This absorbs the former YAML and Markdown formatting quests. The formatter
chosen by the evaluation formats both in `just check` and `just fix`. rumdl
(`.rumdl.toml`) already replaced remark as the Markdown linter; keep its lint
rules beside the chosen formatter, align its style rules with that formatter's
output, and carry its exclusions over. Preserve frontmatter support.
If Biome remains, use 2.6.4 or later for its Markdown list and table fixes.

Land the configuration, tool integration, and mechanical reformat together in
a quiet window. Verify that the formatters are idempotent and the diff changes
no program, fixture, or document meaning. Check the affected language gates,
YAML consumers (including workflows, Dart, and nfpm), `quest check`, and the
quest link-list merge driver. Agent instructions and skills change only in
format. Public API and wire formats do not change.

Decided with the maintainer on 2026-11-03:

- Style: indentation defaults only / ✅ full formatter defaults, removing
  custom style choices rather than continuing the tabs-versus-spaces dispute.
- Timing: reformat now / ✅ coordinate with the Bun decision, avoiding two
  formatting passes over the same files.
- If Bun loses: make cleanup conditional on switching / ✅ adopt the current
  formatters' defaults anyway; standard formatting is the goal.
- YAML and Markdown: keep their earlier separate schedule / ✅ fold both into
  this migration, avoiding repeated reformats. Their formatter choice is now
  part of the Bun evaluation; retiring remark remains settled.

Moved to `0.22.x` on 2026-12-18 (maintainer, `/quest-plan`): ✅ unparked out of
`parked/` once Bun 1.5.0 shipped stable `bun lint`, gated on
[Upgrade Bun to 1.5](/quest/0.22.0/bun-1-5.md) instead of the deleted
`bun-lint-release.md` (rejected: keeping parked behind `0.24`; skipping the Bun
evaluation and committing to Biome).

## Required

- [Upgrade Bun to 1.5 and enable incremental `bun check -i`](/quest/0.22.0/bun-1-5.md) -
  Bun 1.5 ships stable `bun lint` and `bun fmt` in the dev shell

## Related

- [Typecheck with bun check](/quest/0.24/bun-check.md) - the same Bun toolchain
