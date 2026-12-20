//! The creator's exclusive borrow and the publication mutex each supply one
//! half of a ghost variable. The atomics bridge the two until attachment.
use super::written::Written;
#[cfg(verus_keep_ghost)]
use super::{
	publish::Pen,
	written::{Ledger, Writer},
};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(verus_keep_ghost)]
use vstd::{
	invariant::{AtomicInvariant, InvariantPredicate},
	open_atomic_invariant,
	prelude::*,
	resource::{
		Loc,
		ghost_var::{GhostVar, GhostVarAuth},
	},
};

// TRUSTED: the flag wraps one atomic with a stable identity.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
struct Flag(AtomicBool);

#[cfg_attr(verus_keep_ghost, verus_verify)]
pub(super) struct Handoff {
	writing: Flag,
	attached: Flag,
	admitted: Flag,
}

#[cfg(verus_keep_ghost)]
verus! {
	// TRUSTED: only flag creation supplies the unique permission for that atomic.
	#[verifier::external_body]
	tracked struct Perm { private: () }
	impl Perm {
		uninterp spec fn id(self) -> int;
		uninterp spec fn value(self) -> bool;
	}
	impl Flag { uninterp spec fn id(&self) -> int; }

	// Only a failed creator recheck proves that a first attacher owns or
	// has released the publication mutex.
	pub(super) tracked struct Attached(ghost Loc);
	impl Attached {
		pub(super) closed spec fn matches(&self, g: &Gate) -> bool { self.0 == g.constant().lock }
	}
	pub(super) enum Creator { Idle, Checking, Active }
	pub(super) enum Lock { Alone, Waiting, Shared(bool), Writing(bool) }
	pub(super) ghost struct Key { pub(super) ledger: Ledger, pub(super) writing: int, pub(super) attached: int, pub(super) admitted: int, pub(super) creator: Loc, pub(super) lock: Loc }
	pub(super) tracked struct State {
		pen: Option<Pen>, writing: Perm, attached: Perm, admitted: Perm,
		creator: GhostVar<Creator>, lock: GhostVar<Lock>,
	}
	pub(super) struct Pred;
	impl InvariantPredicate<Key, State> for Pred {
		closed spec fn inv(k: Key, s: State) -> bool {
			&&& s.writing.id() == k.writing
			&&& s.attached.id() == k.attached
			&&& s.admitted.id() == k.admitted
			&&& s.creator.id() == k.creator
			&&& s.lock.id() == k.lock
			&&& s.writing.value() == !(s.creator@ is Idle)
			&&& s.attached.value() == !(s.lock@ is Alone)
			&&& (s.pen is Some) == (!(s.creator@ is Active) && !(s.lock@ is Writing))
			&&& s.pen is Some ==> s.pen->Some_0.valid(&k.ledger)
			&&& s.lock@ is Writing ==> !(s.creator@ is Active) && s.lock@ == Lock::Writing(s.admitted.value())
			&&& s.lock@ is Shared ==> !(s.creator@ is Active) && s.lock@ == Lock::Shared(s.admitted.value())
		}
	}
	pub(super) type Gate = AtomicInvariant<Key, State, Pred>;
	impl Handoff {
		pub(super) closed spec fn valid(&self, g: &Gate) -> bool {
			&&& self.writing.id() == g.constant().writing
			&&& self.attached.id() == g.constant().attached
			&&& self.admitted.id() == g.constant().admitted
		}
	}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Flag {
	/// TRUSTED: a fresh atomic and its unique permission agree initially.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		with -> p: Tracked<Perm>
		ensures p@.value() == value, p@.id() == r.id(),
	))]
	fn new(value: bool) -> Self {
		proof_with!(|= Tracked::assume_new());
		Self(AtomicBool::new(value))
	}

	/// TRUSTED: the load observes the value of this flag at the atomic step.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verifier::atomic, verus_spec(r =>
		with Tracked(p): Tracked<&Perm>
		requires p.id() == self.id(), order == Ordering::SeqCst,
		ensures r == p.value(),
		opens_invariants none
		no_unwind
	))]
	fn load(&self, order: Ordering) -> bool {
		self.0.load(order)
	}

	/// TRUSTED: a store updates just this flag. Clearing publishes prior work.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verifier::atomic, verus_spec(
		with Tracked(p): Tracked<&mut Perm>
		requires old(p).id() == self.id(), if value { order == Ordering::SeqCst } else { order == Ordering::Release },
		ensures final(p).id() == self.id(), final(p).value() == value,
		opens_invariants none
		no_unwind
	))]
	fn store(&self, value: bool, order: Ordering) {
		self.0.store(value, order)
	}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Handoff {
	#[cfg_attr(verus_keep_ghost, verus_spec(r =>
		with -> tokens: Tracked<(Gate, GhostVarAuth<Creator>, GhostVarAuth<Lock>, Ledger, Writer)>
		requires n <= size,
		ensures r.0.valid(&tokens@.0), tokens@.0.constant().ledger == tokens@.3,
			tokens@.3.constant().id == r.1.id(), tokens@.3.constant().size == size,
			tokens@.4.id() == tokens@.3.constant().init, tokens@.4@ == n, tokens@.1.id() == tokens@.0.constant().creator,
			tokens@.2.id() == tokens@.0.constant().lock, tokens@.1@ is Idle, tokens@.2@ is Alone,
	))]
	pub(super) fn new(admitted: bool, n: usize, size: usize) -> (Self, Written) {
		proof_with!(=> Tracked(resources));
		let written = Written::new(n, size);
		proof_with!(=> Tracked(w));
		let writing = Flag::new(false);
		proof_with!(=> Tracked(a));
		let attached = Flag::new(false);
		proof_with!(=> Tracked(m));
		let admitted = Flag::new(admitted);
		proof_decl! {
			let tracked (c, creator) = GhostVarAuth::new(Creator::Idle);
			let tracked (l, lock) = GhostVarAuth::new(Lock::Alone);
			let tracked (ledger, writer, init, copy) = resources;
			let tracked pen = Pen { writer, copy, prefix: None };
			let ghost key = Key { ledger, writing: w.id(), attached: a.id(), admitted: m.id(), creator: c.id(), lock: l.id() };
			let tracked state = State { pen: Some(pen), writing: w, attached: a, admitted: m, creator, lock };
			let tracked gate = Gate::new(key, state, 0);
		}
		proof_with!(|= Tracked((gate, c, l, ledger, init)));
		(
			Self {
				writing,
				attached,
				admitted,
			},
			written,
		)
	}
}

impl Handoff {
	pub(super) fn attached(&self) -> bool {
		self.attached.0.load(Ordering::Acquire)
	}
}

/// TRUSTED: yielding changes no flag itself.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
fn wait() {
	std::thread::yield_now();
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Handoff {
	#[cfg_attr(verus_keep_ghost, verus_spec(alone =>
		with Tracked(g): Tracked<&Gate>, Tracked(c): Tracked<&mut GhostVarAuth<Creator>> -> out: Tracked<(Option<Pen>, Option<Attached>)>
		requires self.valid(g), old(c).id() == g.constant().creator, old(c)@ is Idle,
		ensures final(c).id() == g.constant().creator, if alone {
				final(c)@ is Active && out@.0 is Some && out@.0->Some_0.valid(&g.constant().ledger)
			} else { final(c)@ is Idle && out@.0 is None && out@.1 is Some && out@.1->Some_0.matches(g) },
	))]
	pub(super) fn enter(&self) -> bool {
		open_atomic_invariant!(g => s => {
			proof! { c.agree(&s.creator); }
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&mut s.writing)))]
			self.writing.store(true, Ordering::SeqCst);
			proof! { c.update(&mut s.creator, Creator::Checking); }
		});
		let attached;
		proof_decl! { let tracked mut out = None; }
		open_atomic_invariant!(g => s => {
			proof! { c.agree(&s.creator); }
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&s.attached)))]
			let seen = self.attached.load(Ordering::SeqCst);
			attached = seen;
			proof! {
				if !seen {
					out = Some(s.pen.tracked_take());
					c.update(&mut s.creator, Creator::Active);
				}
			}
		});
		if attached {
			proof_with!(Tracked(g), Tracked(&mut *c), Tracked(None));
			self.leave();
		}
		proof_decl! { let tracked ticket = if attached { Some(Attached(g.constant().lock)) } else { None }; }
		proof_with!(|= Tracked((out, ticket)));
		!attached
	}

	#[cfg_attr(verus_keep_ghost, verus_spec(
		with Tracked(g): Tracked<&Gate>, Tracked(c): Tracked<&mut GhostVarAuth<Creator>>, Tracked(pen): Tracked<Option<Pen>>
		requires self.valid(g), old(c).id() == g.constant().creator, !(old(c)@ is Idle),
			(pen is Some) == (old(c)@ is Active), pen is Some ==> pen->Some_0.valid(&g.constant().ledger),
		ensures final(c).id() == g.constant().creator, final(c)@ is Idle,
	))]
	pub(super) fn leave(&self) {
		open_atomic_invariant!(g => s => {
			proof! { c.agree(&s.creator); }
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&mut s.writing)))]
			self.writing.store(false, Ordering::Release);
			proof! { if pen is Some { s.pen = pen; } c.update(&mut s.creator, Creator::Idle); }
		});
	}

	#[cfg_attr(verus_keep_ghost, verus_spec(
		with Tracked(g): Tracked<&Gate>, Tracked(c): Tracked<&mut GhostVarAuth<Creator>>
		requires self.valid(g), old(c).id() == g.constant().creator, old(c)@ is Idle,
		ensures final(c).id() == g.constant().creator, final(c)@ is Idle,
	))]
	pub(super) fn release(&self) -> bool {
		proof_with!(Tracked(g), Tracked(&mut *c) => Tracked(pen));
		let alone = self.enter();
		if !alone {
			return false;
		}
		open_atomic_invariant!(g => s => {
			proof! { c.agree(&s.creator); }
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&mut s.admitted)))]
			self.admitted.store(false, Ordering::Release);
			proof! { assert(!s.admitted.value()); }
		});
		proof_with!(Tracked(g), Tracked(&mut *c), Tracked(pen.0));
		self.leave();
		true
	}

	/// The publication lock is held throughout. Only its first holder counts the creator.
	#[cfg_attr(verus_keep_ghost, verifier::exec_allows_no_decreases_clause)]
	#[cfg_attr(verus_keep_ghost, verus_spec(count =>
		with Tracked(g): Tracked<&Gate>, Tracked(l): Tracked<&mut GhostVarAuth<Lock>>
		requires self.valid(g), old(l).id() == g.constant().lock, !(old(l)@ is Waiting), !(old(l)@ is Writing),
		ensures final(l).id() == g.constant().lock, final(l)@ is Shared,
			count == (old(l)@ is Alone && final(l)@ == Lock::Shared(true)),
	))]
	pub(super) fn attach(&self) -> bool {
		let attached;
		open_atomic_invariant!(g => s => {
			proof! { l.agree(&s.lock); }
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&s.attached)))]
			let seen = self.attached.load(Ordering::SeqCst);
			attached = seen;
		});
		if attached {
			return false;
		}
		open_atomic_invariant!(g => s => {
			proof! { l.agree(&s.lock); }
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&mut s.attached)))]
			self.attached.store(true, Ordering::SeqCst);
			proof! { l.update(&mut s.lock, Lock::Waiting); }
		});
		#[cfg_attr(verus_keep_ghost, verus_spec(
			invariant self.valid(g), l.id() == g.constant().lock, old(l)@ is Alone,
			invariant_except_break l@ is Waiting,
			ensures l@ is Shared,
		))]
		loop {
			let writing;
			open_atomic_invariant!(g => s => {
				proof! { l.agree(&s.lock); }
				#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&s.writing)))]
				let seen = self.writing.load(Ordering::SeqCst);
				writing = seen;
				proof! { if !seen { l.update(&mut s.lock, Lock::Shared(s.admitted.value())); } }
			});
			if !writing {
				break;
			}
			wait();
		}
		let admitted;
		open_atomic_invariant!(g => s => {
			proof! { l.agree(&s.lock); }
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&s.admitted)))]
			let seen = self.admitted.load(Ordering::SeqCst);
			admitted = seen;
		});
		admitted
	}
}

#[cfg(verus_keep_ghost)]
verus! {
	impl Handoff {
		pub(super) proof fn take(tracked g: &Gate, tracked l: &mut GhostVarAuth<Lock>,
			tracked credit: vstd::invariant::OpenInvariantCredit) -> (tracked p: Pen)
			requires old(l).id() == g.constant().lock, old(l)@ is Shared,
			ensures final(l).id() == old(l).id(), final(l)@ is Writing, p.valid(&g.constant().ledger),
			opens_invariants any
		{
			let tracked pen;
			vstd::open_atomic_invariant_in_proof!(credit => g => s => {
				l.agree(&s.lock);
				l.update(&mut s.lock, Lock::Writing(s.admitted.value()));
				pen = s.pen.tracked_take();
			});
			pen
		}
		pub(super) proof fn put(tracked g: &Gate, tracked l: &mut GhostVarAuth<Lock>, tracked p: Pen,
			tracked credit: vstd::invariant::OpenInvariantCredit)
			requires old(l).id() == g.constant().lock, old(l)@ is Writing, p.valid(&g.constant().ledger),
			ensures final(l).id() == old(l).id(), final(l)@ is Shared,
			opens_invariants any
		{
			vstd::open_atomic_invariant_in_proof!(credit => g => s => {
				l.agree(&s.lock);
				l.update(&mut s.lock, Lock::Shared(s.admitted.value()));
				s.pen = Some(p);
			});
		}
	}
}
