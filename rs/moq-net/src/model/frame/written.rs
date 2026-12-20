//! The writer owns one half of the published length. The movable storage
//! mutex owns one half of the initialized length. A fixed allocation never
//! moves, so the atomic itself retains the snapshot readers need.
use super::*;
#[cfg(verus_keep_ghost)]
use vstd::{
	invariant::{AtomicInvariant, InvariantPredicate},
	open_atomic_invariant,
	resource::{
		Loc,
		ghost_var::{GhostVar, GhostVarAuth},
		map::{GhostMapAuth, GhostPersistentPointsTo},
	},
};

// TRUSTED: the length and its permission refer to one stable atomic.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
pub struct Written(AtomicUsize);

#[cfg(verus_keep_ghost)]
verus! {
	// TRUSTED: only atomic creation supplies its unique length permission.
	#[verifier::external_body]
	pub tracked struct Perm { private: () }
	impl Perm {
		pub uninterp spec fn id(self) -> int;
		pub uninterp spec fn value(self) -> usize;
	}
	impl Written {
		pub uninterp spec fn id(&self) -> int;
	}

	pub type Obs = GhostPersistentPointsTo<usize, ()>;
	pub type Ledger = AtomicInvariant<Key, State, Pred>;
	pub type Writer = GhostVarAuth<usize>;
	pub ghost struct Key {
		pub id: int,
		pub size: usize,
		pub writer: Loc,
		pub init: Loc,
		pub copy: Loc,
		pub history: Loc,
	}
	pub uninterp spec fn is_fixed(id: int) -> bool;
	pub uninterp spec fn fixed(id: int) -> *mut u8;

	pub tracked struct State {
		pub perm: Perm,
		pub writer: GhostVar<usize>,
		pub init: GhostVar<usize>,
		pub copy: GhostVar<usize>,
		pub fixed: Option<segment::Init>,
		pub history: GhostMapAuth<usize, ()>,
		pub now: Obs,
	}
	pub struct Pred;
	impl InvariantPredicate<Key, State> for Pred {
		open spec fn inv(k: Key, s: State) -> bool {
			&&& s.perm.id() == k.id
			&&& s.writer.id() == k.writer
			&&& s.init.id() == k.init
			&&& s.perm.value() == s.writer@ <= k.size
			&&& s.copy.id() == k.copy && s.copy@ == s.init@
			&&& s.init@ <= k.size
			&&& s.history.id() == k.history
			&&& s.now.id() == k.history
			&&& s.now@.0 == s.writer@
			&&& forall|n: usize| #[trigger] s.history@.contains_key(n) ==> n <= s.writer@
			&&& (s.fixed is Some) == (s.writer@ > 0 && is_fixed(k.id))
			&&& match s.fixed {
				None => s.writer@ <= s.init@,
				Some(i) => i.data() == fixed(k.id) && i.end() == s.writer@,
			}
		}
	}
	impl State {
		pub proof fn advance(tracked &mut self, tracked w: &mut Writer, n: usize)
			requires old(w).id() == old(self).writer.id(), old(w)@ < n,
				forall|i: usize| #[trigger] old(self).history@.contains_key(i) ==> i <= old(w)@,
			ensures final(w).id() == old(w).id(), final(w)@ == n,
				final(self).writer.id() == old(self).writer.id(), final(self).writer@ == n,
				final(self).perm == old(self).perm, final(self).fixed == old(self).fixed,
				final(self).init == old(self).init, final(self).copy == old(self).copy,
				final(self).history.id() == old(self).history.id(),
				final(self).now.id() == old(self).history.id(), final(self).now@.0 == n,
				forall|i: usize| #[trigger] final(self).history@.contains_key(i) ==> i <= n,
		{
			w.update(&mut self.writer, n);
			assert(!self.history@.contains_key(n));
			self.now = self.history.insert(n, ()).persist();
		}
	}
}
#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Written {
	/// TRUSTED: new atomic and its unique matching permission.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		with -> p: Tracked<Perm>
		ensures n > 0 ==> !is_fixed(r.id()), p@.id() == r.id(), p@.value() == n,
	))]
	fn atomic(n: usize) -> Self {
		proof_with!(|= Tracked::assume_new());
		Self(AtomicUsize::new(n))
	}

	#[cfg_attr(verus_keep_ghost, verus_spec(r =>
		with -> t: Tracked<(Ledger, Writer, Writer, Writer)>
		requires n <= size,
		ensures n > 0 ==> !is_fixed(r.id()), t@.0.constant().id == r.id(), t@.0.constant().size == size,
			t@.1.id() == t@.0.constant().writer, t@.1@ == n,
			t@.2.id() == t@.0.constant().init, t@.2@ == n, t@.3.id() == t@.0.constant().copy, t@.3@ == n,
	))]
	pub(super) fn new(n: usize, size: usize) -> Self {
		debug_assert!(n <= size);
		proof_with!(=> Tracked(perm));
		let written = Self::atomic(n);
		proof_decl! {
			let tracked (w, writer) = GhostVarAuth::new(n);
			let tracked (c, copy) = GhostVarAuth::new(n);
			let tracked (a, init) = GhostVarAuth::new(n);
			let tracked (mut history, _) = GhostMapAuth::new(Map::empty());
			let tracked now = history.insert(n, ()).persist();
			let ghost k = Key { id: written.id(), size, writer: w.id(), init: a.id(), copy: c.id(), history: history.id() };
			let tracked state = State { perm, writer, init, copy, fixed: None, history, now };
			let tracked inv = Ledger::new(k, state, 1);
		}
		proof_with!(|= Tracked((inv, w, a, c)));
		written
	}

	/// TRUSTED: an acquiring reader observes the corresponding publication.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verifier::atomic, verus_spec(n =>
		with Tracked(p): Tracked<&Perm>
		requires p.id() == self.id(), order == Ordering::Acquire,
		ensures n == p.value(),
		opens_invariants none
		no_unwind
	))]
	pub(super) fn acquire(&self, order: Ordering) -> usize {
		self.0.load(order)
	}

	/// TRUSTED: Release publishes preceding copies to an acquiring reader.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verifier::atomic, verus_spec(
		with Tracked(p): Tracked<&mut Perm>
		requires old(p).id() == self.id(), order == Ordering::Release,
		ensures final(p).id() == self.id(), final(p).value() == n,
		opens_invariants none
		no_unwind
	))]
	pub(super) fn store(&self, n: usize, order: Ordering) {
		self.0.store(n, order)
	}

	#[cfg_attr(verus_keep_ghost, verus_spec(n =>
		with Tracked(inv): Tracked<&Ledger> -> obs: Tracked<Obs>
		requires inv.constant().id == self.id(),
		ensures obs@.id() == inv.constant().history, obs@@.0 == n, n <= inv.constant().size,
	))]
	pub(super) fn observe(&self) -> usize {
		let n;
		proof_decl! { let tracked obs; }
		open_atomic_invariant!(inv => s => {
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&s.perm)))]
			let seen = self.acquire(Ordering::Acquire);
			n = seen;
			proof! { obs = s.now.duplicate(); }
		});
		proof_with!(|= Tracked(obs));
		n
	}
}

impl Written {
	pub(super) fn load(&self, order: Ordering) -> usize {
		self.0.load(order)
	}
}
