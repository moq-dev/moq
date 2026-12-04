# [XS] moq-e2ee's finished format reaches the datatracker and crates.io

## Goal

The datatracker shows `draft-lcurley-moq-e2ee-01`, and `release-rs.yml`
publishes `moq-e2ee` through crates.io's trusted publisher (OIDC). The
format itself, profile `moq-e2ee-01`, landed in
[#10184](https://github.com/moq-dev/moq/pull/10184).

## Waiting

- Maintainer (action): submit `draft-lcurley-moq-e2ee-01` to the datatracker with `just drafts publish draft-lcurley-moq-e2ee 01 <email>`, which needs the maintainer's datatracker login. Done when the datatracker lists -01.
- Maintainer (action): add a crates.io trusted publisher for `moq-e2ee` (repository `moq-dev/moq`, workflow `release-rs.yml`, environment `publish`), which needs a crates.io login. Done when a `release-rs.yml` run publishes `moq-e2ee` through OIDC.

## Related

- [End-to-end encrypted MoQ](/quest/m5/e2ee/README.md) - the questline that builds publishers and players on this format
- [moq-e2ee implements the moq-net traits](/quest/m5/net-wrap/e2ee.md) - the later reshape onto moq-net's traits
- [crates.io trusts the Rust release workflow](/quest/m3/crates-trusted-publisher.md) - the other crates' trusted publishers
