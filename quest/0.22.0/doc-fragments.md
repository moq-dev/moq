# [S] Check links to headings in the rendered documentation

## Goal

Catch broken links to sections when the site builds. The [docs audit](https://github.com/moq-dev/moq/pull/11818) found links to renamed session sections and an audio heading whose apostrophe VitePress turns into a hyphen. Each destination page existed, so the current build passed.

## Plan

- Check local fragments against the IDs in the existing VitePress output, including generated references and explicit anchors. Resolve relative and root paths, directory indexes, same-page links and percent escapes. Report the referring page and broken URL together.
- Reuse the site build without network requests or a second render. Test a renamed heading, a heading with punctuation, and a retained anchor for an old link.
