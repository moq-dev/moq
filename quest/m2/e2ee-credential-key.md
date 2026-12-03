# [S] Group the Rust E2EE key ID and secret

## Goal

Callers supply the key ID and secret as a single rotation unit when creating
an experimental `moq-e2ee` credential.

## Plan

Give the key record named `kid` and `secret` fields. Accept it in
`Config::new(profile, context, key)`, keeping the config non-exhaustive and
all credential inputs mandatory. Migrate Rust callers, examples and the
crate's migration guide. The existing test vectors verify that the same
inputs still derive the same keys and protected bytes.
[Maintainer decision](https://github.com/moq-dev/moq/pull/10380#issuecomment-7362170249)
