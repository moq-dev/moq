# [S] Let C publishers correct a rejected catalog configuration

## Goal

A failed audio or video configuration must leave the previously published catalog and track identity intact. A caller can correct an invalid first configuration under the same name.

## Plan

Review of [the hang validation fix](https://github.com/moq-dev/moq/pull/11685) found that `rs/libmoq/src/publish.rs` stores caller-authored configs before the fallible catalog commit. A PCM description rejected at commit can make a corrected retry fail the identity check. The catalog guard also mutates its snapshot before emission.

Exercise the C API with a refused configuration, a corrected retry, and an unrelated edit. Keep rejected changes out of both the identity maps and the catalog snapshot while retaining identity checks for successful publications.
