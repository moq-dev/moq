---
title: kio
description: Runtime-agnostic clock and deterministic simulator used by MoQ Rust crates
---

# kio

[![crates.io](https://img.shields.io/crates/v/kio)](https://crates.io/crates/kio)
[![docs.rs](https://docs.rs/kio/badge.svg)](https://docs.rs/kio)

Shared async primitives and clock (`kio::clock`) used across the MoQ Rust crates so the same code runs on Tokio in production and on a deterministic virtual clock in tests.

```toml
[dependencies]
kio = { version = "0.8", features = ["runtime"] }

[dev-dependencies]
kio = { version = "0.8", features = ["sim"] }
```

- **Clock types**: `kio::clock::Instant` (monotonic, saturating/checked arithmetic) and `Wall` (UTC wall time), plus ambient `now()`, `wall()`, `sleep()`, `timeout()`, and `interval()`.
- **Deterministic tests**: enable the `sim` feature and annotate tests with `#[kio::test]` so timeouts and retries jump forward instantaneously without real sleeps:

```rust
use std::time::Duration;

#[kio::test]
async fn gives_up_after_five_seconds() {
    let task = kio::clock::sim::spawn(async {
        kio::clock::timeout(Duration::from_secs(5), std::future::pending::<()>()).await
    });
    assert!(task.await.unwrap().is_err());
    assert_eq!(kio::clock::now(), kio::clock::Instant::ZERO.saturating_add(Duration::from_secs(5)));
}
```

Use `kio::clock::rng()` (seeded via `KIO_SIM_SEED`) for deterministic jitter in simulated tests, `Manual::install(&handle)` (`manual` feature) to step time manually on a Tokio runtime, `#[kio::machine]`/`#[kio::wrapper]` for poll state machines, `serde` for `UnixSeconds`, and the `model` feature for exhaustive state-machine checks. API: [docs.rs/kio](https://docs.rs/kio).
