//! Plugins for the plugin host's tests, built as one library that exports both
//! a CLAP entry and a VST3 factory.
//!
//! Each standard offers a plugin that halves its input, which a test can tell
//! apart from the dry signal, and CLAP also offers one that never returns from
//! processing and one that crashes the process, which a host must survive.

#![allow(missing_docs, reason = "test fixtures")]

mod clap;
mod vst3;
