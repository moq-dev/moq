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
`net-wrap` generic-trait epic was deleted; how `moq_e2ee::broadcast::Producer`
connects to `moq-mux`, `moq-video`, and `moq-audio` (which currently take
concrete `moq_net::broadcast::Producer`) is gated on the integration design in
[e2ee README](/quest/m5/e2ee/README.md) (`## Waiting`). Every track these
publishers serve is declared in advance, so it never needed the undeclared-name
handler (maintainer, 2026-10-19), which `moq_e2ee::broadcast::Producer::requests`
now provides.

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

Public API: TBD in [e2ee README](/quest/m5/e2ee/README.md)'s integration design (narrow bridge vs targeted publisher entry points). Wire: none.

## Waiting

- Maintainer (action): run the dedicated `/quest-plan` session tracked on [e2ee README](/quest/m5/e2ee/README.md) to settle how `moq-e2ee` connects to `moq-mux`, `moq-video`, and `moq-audio` now that `net-wrap` was deleted (verify: integration shape and `Public API:` are recorded here and this wait is deleted).
