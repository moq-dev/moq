//! What one eviction would leave, shared by both storage backends.

/// What [`Writer::evict`](super::Writer::evict) to `index` would leave, from [`Writer::evictions`](super::Writer::evictions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Eviction {
	/// The exclusive boundary: every entry below it is evicted.
	pub index: u64,
	/// [`Writer::heap`](super::Writer::heap) after one `evict(index)` from the writer's state
	/// now. Not after evicting to each earlier step first: the safe log shrinks its deques
	/// by where one eviction leaves them.
	pub heap_after: usize,
}
