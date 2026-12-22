//! Route each write through the creator section or the publication mutex.
use super::*;
#[cfg(verus_keep_ghost)]
use super::{
	handoff::{Attached, Creator, Gate, Lock},
	publish::Pen,
	written::{Ledger, Writer},
};
#[cfg(verus_keep_ghost)]
use vstd::{invariant::create_open_invariant_credit, resource::ghost_var::GhostVarAuth};

// TRUSTED: the publication mutex stays locked for the lifetime of this guard.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body))]
struct PublicationGuard<'a>(kio::MutexGuard<'a, Publication>);

#[cfg(verus_keep_ghost)]
verus! {
	#[verifier::external_trait_specification]
	pub trait ExInput { type ExternalTraitSpecificationFor: Input; }
	#[verifier::external_type_specification]
	// TRUSTED: delivery errors are opaque and carry no storage permissions.
	#[verifier::external_body]
	pub struct ExError(Error);
	#[verifier::external_type_specification]
	// TRUSTED: a delivery retains its frame identity and creator or fork role.
	#[verifier::external_body]
	pub struct ExBuf(FrameBuf);

	pub(super) tracked struct Delivery { pub(super) auth: Option<GhostVarAuth<Creator>> }
	impl FrameBuf {
		pub(super) uninterp spec fn frame(&self) -> FrameContent;
		pub(super) uninterp spec fn creator(&self) -> bool;
	}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl FrameBuf {
	/// TRUSTED: project the content and creator identity retained by this delivery.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		with Tracked(g): Tracked<&Gate>
		requires self.frame().valid(&g.constant().ledger),
		ensures *r.0 == self.frame(), r.1.valid(g), r.2 == self.creator(),
	))]
	fn route(&self) -> (&FrameContent, &Handoff, bool) {
		(&self.content, &self.content.handoff, self.fork.is_none())
	}

	/// TRUSTED: a fork has already attached. A creator reaches this lock only
	/// after observing attachment, so the first attacher has released it.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(
		with Tracked(g): Tracked<&Gate>, Tracked(ticket): Tracked<Option<Attached>> -> l: Tracked<GhostVarAuth<Lock>>
		requires self.frame().valid(&g.constant().ledger),
			self.creator() ==> ticket is Some && ticket->Some_0.matches(g),
		ensures l@.id() == g.constant().lock, l@@ is Shared,
	))]
	fn lock(&self) -> PublicationGuard<'_> {
		proof_with!(|= Tracked::assume_new());
		PublicationGuard(self.content.publication.lock())
	}

	#[cfg_attr(verus_keep_ghost, verus_spec(
		with Tracked(g): Tracked<&Gate>, Tracked(inv): Tracked<&Ledger>, Tracked(c): Tracked<&mut Delivery>
		requires self.frame().valid(inv), g.constant().ledger == *inv,
			self.creator() ==> old(c).auth is Some && old(c).auth->Some_0.id() == g.constant().creator && old(c).auth->Some_0@ is Idle,
		ensures self.creator() ==> final(c).auth is Some && final(c).auth->Some_0.id() == g.constant().creator && final(c).auth->Some_0@ is Idle,
	))]
	pub(super) fn write_chunk<B: Input>(&self, chunk: B) -> Result<()> {
		proof_with!(Tracked(g));
		let (content, handoff, creator) = self.route();
		proof_decl! { let tracked mut ticket = None; }
		if creator {
			proof_decl! { let tracked mut auth = c.auth.tracked_take(); }
			proof_with!(Tracked(g), Tracked(&mut auth) => Tracked(mut active));
			let alone = handoff.enter();
			if alone {
				proof_decl! { let tracked mut pen = active.0.tracked_take(); }
				proof_with!(Tracked(inv), Tracked(&mut pen));
				let result = self.write_authorized(content, chunk, true);
				proof_with!(Tracked(g), Tracked(&mut auth), Tracked(Some(pen)));
				handoff.leave();
				proof! { c.auth = Some(auth); }
				return result;
			}
			proof! { c.auth = Some(auth); ticket = active.1; }
		}
		proof_with!(Tracked(g), Tracked(ticket) => Tracked(mut lock));
		let publication = self.lock();
		proof_decl! {
			let tracked credit = create_open_invariant_credit();
			let tracked mut pen = Handoff::take(g, &mut lock, credit);
		}
		proof_with!(Tracked(inv), Tracked(&mut pen));
		let result = self.write_authorized(content, chunk, false);
		proof_decl! { let tracked credit = create_open_invariant_credit(); }
		proof! { Handoff::put(g, &mut lock, pen, credit); }
		proof_with!(Tracked(g), Tracked(lock));
		publication.unlock();
		result
	}

	/// TRUSTED: overlap validation only reads the payload and delivery counters.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		with Tracked(inv): Tracked<&Ledger>, Tracked(pen): Tracked<&Pen>
		requires self.frame().valid(inv), pen.valid(inv),
		ensures r is Ok ==> r->Ok_0.0 >= src.len() && r->Ok_0.0 <= self.frame().limit() && r->Ok_0.1 == pen.writer@
			&& r->Ok_0.2 <= src.len() && pen.writer@ + (src.len() - r->Ok_0.2) <= self.frame().limit(),
	))]
	fn validate(&self, src: &[u8], alone: bool) -> Result<(usize, usize, usize)> {
		let start = if alone {
			self.content.written.load(Ordering::Relaxed)
		} else {
			self.written(Ordering::Relaxed)
		};
		if !within_frame(start, src.len(), self.size()) {
			return Err(Error::WrongSize);
		}
		let end = start + src.len();
		if alone {
			return Ok((end, start, 0));
		}
		let published = self.shared_written(Ordering::Acquire);
		if start > published {
			return Err(Error::ProtocolViolation);
		}
		let overlap = end.min(published);
		let mut at = start;
		while at < overlap {
			let prior = self.slice(at, overlap);
			if prior.as_ref() != &src[at - start..at - start + prior.len()] {
				return Err(Error::ProtocolViolation);
			}
			at += prior.len();
		}
		Ok((end, published, overlap - start))
	}

	// TRUSTED: the borrowed slice lives through validation and copying.
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	fn borrow<B: Input>(chunk: &B) -> &[u8] {
		chunk.slice()
	}

	/// TRUSTED: a successful OnceLock installation transfers the initial
	/// storage permission. A losing installation returns the same whole bytes.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		with Tracked(inv): Tracked<&Ledger>, Tracked(pen): Tracked<&Pen> -> init: Tracked<Option<Writer>>
		requires self.frame().valid(inv), pen.valid(inv), pen.writer@ == 0,
		ensures r is Ok ==> match r->Ok_0 {
			None => !written::is_fixed(self.frame().id()) && init@ is Some && init@->Some_0.id() == inv.constant().init && init@->Some_0@ == 0,
			Some(bytes) => segment::bytes_len(bytes) == self.frame().limit(),
		},
	))]
	fn install<B: Input>(&self, chunk: B) -> Result<Option<Bytes>> {
		let bytes = chunk.whole();
		proof_with!(|= Tracked::assume_new());
		if bytes.len() != self.size() {
			Err(Error::WrongSize)
		} else {
			match self.content.storage.set(FrameStorage::Shared(Payload::Whole(bytes))) {
				Ok(()) => Ok(None),
				Err(FrameStorage::Shared(Payload::Whole(bytes))) => Ok(Some(bytes)),
				_ => unreachable!("only installs shared storage"),
			}
		}
	}

	// TRUSTED: the slice spans exactly the length reported by Bytes.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		ensures r.len() == segment::bytes_len(*bytes),
	))]
	fn bytes(bytes: &Bytes) -> &[u8] {
		bytes
	}

	// TRUSTED: updating delivery progress leaves canonical publication unchanged.
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	fn advance(&self, end: usize) {
		self.received().store(end, Ordering::Release);
	}

	#[cfg_attr(verus_keep_ghost, verus_spec(
		with Tracked(inv): Tracked<&Ledger>, Tracked(pen): Tracked<&mut Pen>
		requires *content == self.frame(), content.valid(inv), old(pen).valid(inv),
		ensures final(pen).valid(inv),
	))]
	fn write_authorized<B: Input>(&self, content: &FrameContent, chunk: B, alone: bool) -> Result<()> {
		let src = Self::borrow(&chunk);
		proof_with!(Tracked(inv), Tracked(&*pen));
		let (end, published, skip) = self.validate(src, alone)?;
		if skip < src.len() {
			let (_, size) = content.fields();
			if published == 0 && end == size {
				proof_with!(Tracked(inv), Tracked(&*pen) => Tracked(mut init));
				let installed = self.install(chunk);
				match installed? {
					None => {
						proof_decl! { let tracked mut auth = init.tracked_take(); }
						proof_with!(Tracked(inv), Tracked(&mut *pen), Tracked(&mut auth));
						content.publish_whole();
					}
					Some(bytes) => {
						let src = Self::bytes(&bytes);
						proof_with!(Tracked(inv), Tracked(&mut *pen));
						content.append_suffix(src);
					}
				}
			} else {
				let suffix = &src[skip..];
				proof_with!(Tracked(inv), Tracked(&mut *pen));
				content.append_suffix(suffix);
			}
		}
		self.advance(end);
		Ok(())
	}
}

// Keep the verifier independent of AsRef's compiler-internal supertraits.
pub(super) trait Input {
	fn slice(&self) -> &[u8];
	fn whole(self) -> Bytes;
}
impl<B: IntoBytes> Input for B {
	fn slice(&self) -> &[u8] {
		self.as_ref()
	}
	fn whole(self) -> Bytes {
		self.into_bytes()
	}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl PublicationGuard<'_> {
	/// TRUSTED: drop the mutex guard only after returning the writer to the gate.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(
			with Tracked(g): Tracked<&Gate>, Tracked(lock): Tracked<GhostVarAuth<Lock>>
			requires lock.id() == g.constant().lock, lock@ is Shared,
	))]
	fn unlock(self) {
		drop(self.0);
	}
}
