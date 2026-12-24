use super::*;

/// Out-of-cache group copies tracked alongside the main slot map: detached writers kept alive
/// until teardown, shed-frame flights, re-offer holds, and lent resume heads.
#[derive(Default)]
pub(super) struct Copies {
	/// Copies that left `lookup`, or never entered it, while a fetch or reader may still
	/// hold them, so a teardown ends those still being written. Pruned once it doubles
	/// past `detached_kept`, the count its last prune left.
	pub(super) detached: Vec<group::Detached>,
	pub(super) detached_kept: usize,
	/// The flights of each group: copies of their own, from a frame a cached copy shed, for
	/// the readers riding them; see [`board`]. Held weakly, so the last rider
	/// leaving frees one, and pruned as they are looked up.
	pub(super) flights: BTreeMap<u64, Vec<group::Detached>>,
	/// The copies of each key still arriving that another received copy waits on, with how many
	/// [`Hold`]s wait on each, which a reader of that copy waits out when it fails; see
	/// [`successor`].
	pub(super) holds: BTreeMap<u64, Vec<(group::Handle, usize)>>,
	/// The frames of each group a reader already held when it asked this copy to resume that
	/// group past them, by key, which the group adopts as it arrives (see
	/// [`Consumer::lend_head`]). Filled through a read guard, so it needs its own lock. One
	/// per group, taken as that group arrives or dropped as it is given up or the track tears
	/// down, so it holds only the groups readers resumed this copy at that are still to come,
	/// each billed to the pool, which reclaims it as it would a failed copy's head.
	pub(super) lent: Mutex<Lent>,
}
