//! The small integration suites share one target. The large media harnesses
//! stay separate so Cargo can compile and run them in parallel.
mod legacy_audio;
mod reconfigure;
