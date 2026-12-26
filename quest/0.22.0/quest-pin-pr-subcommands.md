# [S] Pin Quest PR subcommands and migrate repository call sites

## Goal

The repository pins a Quest revision that contains
[kixel-ai/quest#2627](https://github.com/kixel-ai/quest/pull/2627), and every
repository workflow, helper, test, and documentation example uses the
`quest pr` pull-request commands before the old command names disappear.

## Plan

Imported 2026-12-26 from [#14133](https://github.com/moq-dev/moq/issues/14133).
The current `flake.lock` pins Quest revision
`e23109528a6149c357fb540a6ae709befda4f883` (`v0.39.35`), which predates
#2627. Update the root `quest` input to revision
`36a8fafb5df1ce804fee304c16dad1803f0a3a89` and regenerate its lock metadata.

Migrate the exact old CLI call sites found on `main`:

- `.github/workflows/dependabot.yml:15,95` and
  `.github/workflows/release-remeasure.yml:88` use
  `quest pr land "$PR_URL" "$PR_HEAD"`.
- `sh/gh/dependabot.py:180` emits the same `quest pr land` command, and
  `sh/gh/dependabot.test.py:154` asserts the new output.
- `CONTRIBUTING.md:69,79` documents `quest pr land`, and `:87` documents
  `quest pr status`. Keep the nearby `quest land` wording at `:35` because it
  describes the queue lander's `[land.generated]` lockfile refresh, not a
  pull-request subcommand. Keep `/quest-iterate` and `/quest-merge` skill names
  because those are local skill entry points, not Quest CLI subcommands.

Search the complete tree for `quest merge`, `quest iterate`, `quest ready`,
`quest release`, `quest status`, `quest start --release`, and the old
top-level landing spelling after editing. Use `quest pr hold`, `quest pr
ready`, `quest pr release`, `quest pr status`, and `quest start --abort` where
the search finds an applicable command, preserving argument order from the
Quest 0.39.36 help. The `kixel.quest release` wording in the historical
release-check decision is a legacy check name rather than a repository CLI
call and stays unchanged.

Verify the checked-in pin with `nix run .#quest -- --version` and
`nix run .#quest -- pr --help`, run the affected Dependabot tooling tests, and
run the repository checks that cover workflow and documentation edits.

Public API: none. Wire: none.

## Closes

- [#14133](https://github.com/moq-dev/moq/issues/14133)
