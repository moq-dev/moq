use super::*;

/// Cache eviction order, per-track byte debt, departure markers, reader eviction inboxes,
/// evicted-group tracking, and unresolved cut spans.
#[derive(Default)]
pub(super) struct Eviction {
	/// Eviction order under memory pressure as (key, stamp): every cached
	/// group except the protected latest. `pay_debt` scans victims from the front;
	/// groups accessed more recently than the pool-wide average rotate to the back
	/// instead of dying, decoupling eviction order from arrival order. Entries are
	/// hints that only resolve while their stamp matches the slot's, so a re-served
	/// key can't accumulate duplicate hints that alias its replacement.
	/// Eviction is deliberately approximate: a bounded scan per write.
	pub(super) order: VecDeque<(u64, u32)>,
	/// Outstanding eviction debt in bytes, accrued by writes while the shared pool
	/// is over capacity (see `cache::Pool::accrue`) and paid by aborting this
	/// track's own oldest groups. Per track, so eviction lands proportionally to
	/// what each track writes and never touches another track's cache.
	pub(super) debt: u64,
	/// The key and start of the highest-key group that left the cache holding a
	/// checked start (see [`group::Origin::Bound`]). Eviction is not a key prefix, so a
	/// group above it is checked against it as well as its cached neighbors; one at or below
	/// it may have lost its lower bound. One entry, so nothing grows with the cache.
	pub(super) evicted: Option<(u64, Timestamp)>,
	/// The keys from the lowest through the highest whose live copy was given up unfinished
	/// for now and reclaimed: an end above an unresolved one never settles clean, leaving the
	/// outcome to the track's own abort or drop, as the slot would have had it stayed. A key
	/// resolves once a copy of it finishes whole or it is given up for good, which retires the
	/// low end past it while the record still shows it ([`TrackState::retire_cut`]). One span, so
	/// nothing grows with the groups given up. The cost: a key inside it that resolved and left
	/// the cache before the low end reached it, as when two cuts resolve out of key order, still
	/// holds the end, so a later track abort reports its error rather than a clean end.
	pub(super) cut: Option<ops::RangeInclusive<u64>>,
	/// The live groups the cache let go of, by key: only the lowest between two cached groups,
	/// so one at most per cached group and one below them all. It is still the immediate
	/// successor of the group below it, which a read judges by and a time start past it is
	/// not placed in (see [`TrackState::departed_above`]). It keeps the lowest stamped group
	/// gone up to the next cached one, so an empty departure cannot hide a stamped one above it.
	/// A group landing again at a record's key drops that stamp with the record, which only
	/// loosens media expiry below it until the wall clock catches up.
	///
	/// That bound is deliberate: keeping every departure a reader's disjoint ranges might
	/// judge by would grow with eviction history rather than with the cache. A reader whose
	/// ranges skip the lowest departure in a gap judges the group below that gap by the next
	/// cached group instead, and so may find it fresh where it was stale. That needs a reader
	/// with several ranges plus a group evicted, fetched back, and evicted again between them.
	pub(super) departed: BTreeMap<u64, Departed>,
	/// The newest live group the cache let go of, by key, and its newest frame: the live edge a
	/// join measures stays where its publisher reached once the cache lets the newest group go.
	pub(super) departed_edge: Option<(u64, Timestamp)>,
	/// Every reader's eviction inbox. Its own lock, so a reader registers through the read
	/// guard it judges under.
	pub(super) inboxes: Mutex<miss::Inboxes>,
	/// Bumped whenever an eviction lands in an inbox, so a reader with nothing new skips
	/// its own lock.
	pub(super) evictions: u64,
	/// The live groups the pool evicted after they arrived, which readers that had yet to take
	/// one ask for again. Kept a grace, and billed to the pool like the arrivals: paying
	/// eviction debt forgets the oldest first.
	pub(super) lost: miss::Lost,
	/// What `lost` bills to the pool, [`miss::LOST_OVERHEAD`] per eviction.
	pub(super) lost_bill: cache::Extra,
}
