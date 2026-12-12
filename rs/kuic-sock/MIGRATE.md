# Migrating kuic-sock

How to update your code for each breaking change, newest first.

## moq-sock 0.2 -> kuic-sock 0.1

### `moq-sock` is now `kuic-sock` ([#10066](https://github.com/moq-dev/moq/pull/10066))

`moq-sock` is now `kuic-sock`, on its own version line from `0.1.0`; `moq-sock` stops at
`0.2.x`. Depend on `kuic-sock = "0.1"` and replace `moq_sock::` paths with `kuic_sock::`.
`moq_tokio::bind` re-exports `kuic_sock::bind`, and moq-uring's `udp::Bound::Member` holds a
`kuic_sock::shard::Socket`.

### A shard group binds in one call ([#5688](https://github.com/moq-dev/moq/pull/5688), [#10684](https://github.com/moq-dev/moq/pull/10684))

`shard::Group`, `Member`, `Claim`, and `cid_prefix` are gone. `shard::bind(addr, count)`, or
`shard::Config::new(addr, count).bind()`, binds every member and returns the complete
`Bound` group in place of `Group::acquire`, `Member::bind`, and `Group::complete`; take
sockets from it with `member()` as before. `count` is a `NonZeroU16`, so zero no longer
means one.

The steering filter reads 8-byte connection IDs whose first byte is congruent to the
member's `Shard::index` modulo `Shard::count` and whose fourth byte has both bits of `0x18`
set; other short-header packets are balanced by source address. Issue IDs with
`kuic::RandomConnectionIdGenerator::set_shard(index, count)` instead of a first byte from
`cid_prefix`.

```rust
let mut bound = kuic_sock::shard::bind(addr, count)?;
while let Some(socket) = bound.member()? {
	// serve socket
}
```
