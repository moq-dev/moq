# Migrating kuic-sock

How to update your code for each breaking change, newest first.

## Unreleased

### moq-sock is now kuic-sock

The crate publishes as `kuic-sock` from `0.1.0`, on its own version line; `moq-sock` stops at `0.2.x`.
Replace the dependency and the `moq_sock` paths; the API is unchanged by the rename.

```toml
kuic-sock = "0.1"
```

```rust
use kuic_sock::shard;
```

### A shard group binds in one call (#5688)

`shard::Group`, `Member`, `Claim`, `cid`, and `CID_LEN` are gone.
`shard::bind(addr, count)` returns the complete `Bound` group; take sockets from it with `member()`.
Connection IDs are steered by `kuic::RandomConnectionIdGenerator::set_shard` instead of `shard::cid`.

```rust
let mut bound = shard::bind(addr, count)?;
while let Some(socket) = bound.member()? {
	// serve socket
}
```
