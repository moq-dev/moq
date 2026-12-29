//! Every integration test, linked into one binary.
//!
//! The macro tests share the proc-macro crate and its dependencies, while the UI
//! module still invokes trybuild against its independent compile-fail fixtures.

mod machine;
mod ui;
mod wrapper;
