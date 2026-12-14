# [M] Compile Rust and TypeScript examples in guides and READMEs

## Goal

Catch examples that stop compiling against the workspace API. The [docs audit](https://github.com/moq-dev/moq/pull/11818) found stale examples for Rust gateway requests and transcoding, JS frame timestamps, the player and QMux. The binding checks already compile their examples through `doc/lib/samples.sh`.

## Plan

- Extract Rust and TypeScript fences, including indented ones, from `doc/` and package READMEs. Check each with its package's features or entrypoint and a typed prelude for inputs the surrounding text supplies. Prefer including a checked example verbatim over maintaining a duplicate. Report failures at the Markdown file and line.
- Reuse the existing per-package checks and cached dependencies. Select on edits to a sample or the API it uses. Type-check only, without opening cameras or contacting services. Test detection by removing a required argument and using a removed option.
