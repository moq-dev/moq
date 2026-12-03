# [M] Pair a stable route identity with its epoch in every binding

## Goal

A publisher supplying a stable route identity passes the identity and epoch
together. The binding API can currently accept an epoch alone and silently
discard it, causing an ordinary route to mint a new identity.

## Plan

Group the ID and epoch in one optional record in UniFFI, libmoq, and every
wrapper that exposes route options. Match the Rust and JS route semantics.
In C, take a pointer to the record or NULL and preserve the zero-initialized
options default. Migrate callers of the flat fields, including convenience
methods that expand options into separate arguments. Exercise an ordinary
route with default options and a stable identity with a nonzero epoch across
the binding boundary. [Maintainer decision](https://github.com/moq-dev/moq/pull/10380#issuecomment-7362170249)
