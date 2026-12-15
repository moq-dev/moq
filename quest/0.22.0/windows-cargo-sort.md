# [XS] Pass clean workspace directories to cargo sort on Windows

## Goal

Local Windows Rust lint and fix runs pass each workspace crate directory to cargo sort as one argument without relying on the CI jq shim.

## Plan

[PR 11700](https://github.com/moq-dev/moq/pull/11700) fixed the platform selector. The separate cargo sort calls in `rs/xtask/src/jobs.rs` and `rs/justfile` still read multiline native jq output with CRLF and trim only a forward-slash `/Cargo.toml` suffix from Windows paths. Handle both separators and preserve paths with spaces in both commands. Test the arguments with Windows metadata and native-style jq output. Recheck remaining callers before removing the CI shim.
