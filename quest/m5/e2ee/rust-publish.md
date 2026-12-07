# [M] Rust protected publisher seams

## Goal

Rust media and catalog publishers emit no plaintext semantic catalog in E2EE
mode.

The reusable crypto crate remains independent of Hang and codec-specific
publisher policy.

## Plan

Publishers use `Credential::produce()` and its `generation::Producer`; the
producing/consuming split landed separately in #5313.

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit): the speculative
`net-wrap` generic-trait epic was deleted; wire `moq_e2ee::broadcast::Producer`
directly into the publisher seams here instead of genericizing every `moq-net`
crate. Every track these publishers serve is declared in advance, so it never
needed the undeclared-name handler (maintainer, 2026-10-19), which
`moq_e2ee::broadcast::Producer::requests` now provides.

- Catalog naming: derive the protected catalog name from its well-known
  logical role, then put media roles, codecs, quality, timelines, and
  custom-track mappings only inside the encrypted catalog.
- Encrypt the single Hang `catalog.json` left by the
  [m1 compression migration](https://github.com/moq-dev/moq/pull/7046), and encrypt or
  suppress the MSF catalog. The profile carries no compression (decided
  2026-11-16, maintainer, replacing "the wrapper compresses before
  encryption"), so a protected catalog ships uncompressed unless the
  publisher compresses its own plaintext. Retain ordinary plaintext publication
  unchanged outside E2EE mode.
- Cover every current Rust importer and capture path so a convenience API
  cannot emit a plaintext semantic catalog.
- A re-created track resumes (decided 2026-10-25, maintainer, replacing the
  2026-10-17 refusal): moq-e2ee never releases a name's claim, and a track
  created again under a claimed name continues above its high-water marks,
  so nonces never repeat. moq-e2ee's `create_track` already does this.

Public API: none. Wire: none.
