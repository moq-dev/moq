# [M] Document the public TypeScript members missing from the API reference

## Goal

Readers can tell what public options, record fields and methods mean directly from the generated JS reference. The [docs audit](https://github.com/moq-dev/moq/pull/11818) counted 605 properties and seven methods without comments, including catalog fields, auth claims and player controls.

## Plan

- Use the TypeDoc packages and options in `doc/.vitepress/api/index.ts`, including `excludeInternal`. Count source declarations under `js/*/src/` once per file, line, character and name. Exclude references, inherited and private declarations, modules, constructors and anonymous type literals. Count a comment on a call signature as documenting its declaration.
- Work from the source types and schemas. Reuse existing field documentation through shared declarations where possible. Explain units, defaults, optional values and ownership where relevant. Check rendered output for generated and overloaded members before adding duplicate prose.
- Check coverage on the same public surface in the reference tests, so removing documentation from a public member fails with its source location. Verify declaration emit and the site build.
