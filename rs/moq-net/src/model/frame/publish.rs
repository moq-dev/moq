//! A writer holds either the creator section or the publication lock. The
//! guard keeps a movable allocation stable until its last copy finishes.
#[cfg(verus_keep_ghost)]
use super::written::{Ledger, Obs, Writer, fixed, is_fixed};
use super::*;
#[cfg(verus_keep_ghost)]
use vstd::open_atomic_invariant;

// TRUSTED: the guard pins the same mutex contents until drop.
#[cfg_attr(verus_keep_ghost, verus_verify(external_body, reject_recursive_types(T)))]
struct Guard<'a, T>(kio::MutexGuard<'a, T>);

#[cfg_attr(verus_keep_ghost, verus_verify)]
enum Target<'a> {
	#[cfg(feature = "unsafe")]
	Fixed(&'a Segment),
	#[cfg(feature = "unsafe")]
	Growing(Guard<'a, Open>),
	Chain(Guard<'a, Segments>),
}

#[cfg(verus_keep_ghost)]
verus! {
	impl<T> Guard<'_, T> {
		uninterp spec fn belongs(&self, id: int) -> bool;
	}
	impl FrameContent {
		pub(super) uninterp spec fn limit(&self) -> usize;
		pub(super) uninterp spec fn id(&self) -> int;
		pub(super) open spec fn valid(&self, inv: &Ledger) -> bool {
			inv.constant().id == self.id() && inv.constant().size == self.limit()
		}
	}

	pub(super) tracked struct Pen {
		pub(super) writer: Writer,
		pub(super) copy: Writer,
		pub(super) prefix: Option<segment::Prefix>,
	}

	impl Pen {
		pub(super) open spec fn valid(&self, inv: &Ledger) -> bool {
			&&& self.writer.id() == inv.constant().writer
			&&& self.copy.id() == inv.constant().copy
			&&& self.copy@ == if is_fixed(inv.constant().id) { 0usize } else { self.writer@ }
			&&& self.writer@ <= inv.constant().size
			&&& match self.prefix {
				Some(p) => p.data() == fixed(inv.constant().id) && p.end() == self.writer@
					&& is_fixed(inv.constant().id),
				None => self.writer@ == 0 || !is_fixed(inv.constant().id),
			}
		}
	}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl FrameContent {
	/// TRUSTED: field projection preserves the identity and size of this frame.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		ensures r.0.id() == self.id(), r.1 == self.limit(),
	))]
	pub(super) fn fields(&self) -> (&written::Written, usize) {
		(&self.written, self.size)
	}

	/// TRUSTED: accounting does not modify the payload or either prefix.
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	fn charge(&self, before: usize, end: usize, allocated: usize, growth: usize) {
		let grown = allocated + growth;
		if grown > 0 {
			self.add_charge(grown as u64);
		}
		self.add_charge((end - before) as u64);
	}

	#[cfg_attr(verus_keep_ghost, verus_spec(
		with Tracked(inv): Tracked<&Ledger>, Tracked(pen): Tracked<&mut Pen>, Tracked(init): Tracked<&mut Writer>
		requires self.valid(inv), old(pen).valid(inv), old(pen).writer@ == 0, self.limit() > 0,
			!is_fixed(self.id()), old(init).id() == inv.constant().init, old(init)@ == 0,
		ensures final(pen).valid(inv), final(pen).writer@ == self.limit(),
	))]
	pub(super) fn publish_whole(&self) {
		let (written, size) = self.fields();
		self.charge(0, size, 0, 0);
		open_atomic_invariant!(inv => s => {
			proof! {
				pen.writer.agree(&s.writer);
				init.update(&mut s.init, size);
				pen.copy.update(&mut s.copy, size);
				s.advance(&mut pen.writer, size);
			}
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&mut s.perm)))]
			written.store(size, Ordering::Release);
		});
	}

	/// TRUSTED: OnceLock selects one backing store for this frame. Fixed
	/// storage is allocated at size. The mutexes lend exclusive access to
	/// the corresponding open segment or chain until the guard drops.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		with Tracked(inv): Tracked<&Ledger>, Tracked(pen): Tracked<&mut Pen>
		requires self.valid(inv), old(pen).valid(inv), old(pen).writer@ < self.limit(),
		ensures final(pen).writer == old(pen).writer, final(pen).valid(inv),
			old(pen).prefix is Some ==> final(pen).prefix == old(pen).prefix,
			match r.0 {
				Some(Target::Fixed(seg)) => final(pen).prefix is Some && seg.data == fixed(self.id())
					&& seg.capacity == self.limit() <= SEGMENT,
				Some(Target::Growing(g)) => !is_fixed(self.id()) && self.limit() <= SEGMENT && g.belongs(self.id()),
				Some(Target::Chain(g)) => !is_fixed(self.id()) && g.belongs(self.id()),
				None => false,
			},
	))]
	fn target(&self) -> (Option<Target<'_>>, bool, usize) {
		let content = self;
		let grow = content.grow.load(Ordering::Relaxed);
		let mut created = false;
		let storage = content.storage.get_or_init(|| {
			#[cfg(feature = "unsafe")]
			let size = content.size;
			created = true;
			match grow {
				#[cfg(feature = "unsafe")]
				true if size <= SEGMENT => FrameStorage::Growing(Mutex::new(Open::new(0))),
				#[cfg(feature = "unsafe")]
				false if size <= SEGMENT => FrameStorage::Fixed {
					segment: Arc::new(Segment::new(size)),
					shared: Mutex::default(),
				},
				_ => FrameStorage::Chain(Box::default()),
			}
		});
		let grown = if created { content.storage_heap() } else { 0 };
		let target = match storage {
			FrameStorage::Shared(_) => None,
			#[cfg(feature = "unsafe")]
			FrameStorage::Fixed { segment, .. } => Some(Target::Fixed(segment)),
			#[cfg(feature = "unsafe")]
			FrameStorage::Growing(open) => Some(Target::Growing(Guard(open.lock()))),
			FrameStorage::Chain(segments) => Some(Target::Chain(Guard(segments.lock()))),
		};
		(target, grow, grown)
	}

	#[cfg_attr(verus_keep_ghost, verus_spec(
		with Tracked(inv): Tracked<&Ledger>, Tracked(pen): Tracked<&mut Pen>
		requires self.valid(inv), old(pen).valid(inv), old(pen).writer@ + src.len() <= self.limit(),
		ensures final(pen).valid(inv), final(pen).writer@ == old(pen).writer@ + src.len(),
	))]
	pub(super) fn append_suffix(&self, src: &[u8]) {
		if src.is_empty() {
			return;
		}
		let (written, size) = self.fields();
		let prev;
		open_atomic_invariant!(inv => s => {
			proof! { pen.writer.agree(&s.writer); }
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&s.perm)))]
			let n = written.acquire(Ordering::Acquire);
			prev = n;
		});
		let end = prev + src.len();
		proof_with!(Tracked(inv), Tracked(&mut *pen));
		let (target, grow, grown) = self.target();
		let growth = match target {
			None => return,
			#[cfg(feature = "unsafe")]
			Some(Target::Fixed(segment)) => {
				proof_decl! { let tracked mut prefix = pen.prefix.tracked_take(); }
				// SAFETY: append at the exclusive prefix, within the allocation.
				unsafe {
					proof_with!(Tracked(&mut prefix));
					segment.write(prev, src)
				};
				proof! { pen.prefix = Some(prefix); }
				0
			}
			#[cfg(feature = "unsafe")]
			Some(Target::Growing(mut guard)) => {
				proof_with!(Tracked(inv) => Tracked(mut lock));
				let open = guard.open();
				open_atomic_invariant!(inv => s => {
					proof! { pen.writer.agree(&s.writer); pen.copy.agree(&s.copy); lock.agree(&s.init); }
				});
				proof_decl! { let tracked mut prefix = lock.tail.open.tracked_take(); }
				proof_with!(Tracked(&mut prefix));
				open.append(prev, src, size);
				proof! { lock.tail.open = Some(prefix); }
				open_atomic_invariant!(inv => s => {
					proof! {
						pen.writer.agree(&s.writer);
						lock.finish(Storage::Growing(*open), end, size, &mut s.init, &mut s.copy, &mut pen.copy);
					}
				});
				0
			}
			Some(Target::Chain(mut guard)) => {
				let before = guard.heap();
				proof_with!(Tracked(inv) => Tracked(mut lock));
				let segments = guard.segments();
				open_atomic_invariant!(inv => s => {
					proof! { pen.writer.agree(&s.writer); pen.copy.agree(&s.copy); lock.agree(&s.init); }
				});
				proof_with!(Tracked(&mut lock.tail));
				segments.append(prev, src, size, grow);
				open_atomic_invariant!(inv => s => {
					proof! {
						pen.writer.agree(&s.writer);
						lock.finish(Storage::Chain(*segments), end, size, &mut s.init, &mut s.copy, &mut pen.copy);
					}
				});
				guard.growth(before)
			}
		};
		self.charge(prev, end, grown, growth);
		open_atomic_invariant!(inv => s => {
			proof! {
				pen.writer.agree(&s.writer); pen.copy.agree(&s.copy);
				if is_fixed(self.id()) {
					let tracked prefix = pen.prefix.tracked_borrow();
					s.fixed = Some(prefix.snapshot());
				}
				s.advance(&mut pen.writer, end);
			}
			#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&mut s.perm)))]
			written.store(end, Ordering::Release);
		});
	}
}

// Only a checked return of the lock's prefix can advance initialized length.
// The writer retains a second receipt across unlock, accounting and Release.
#[cfg(verus_keep_ghost)]
mod locked {
	use super::*;
	use vstd::resource::ghost_var::GhostVar;

	verus! {
		pub(super) tracked struct Authority(Writer);
		impl Authority { pub(super) closed spec fn auth(&self) -> Writer { self.0 } }

		pub(super) tracked struct Locked {
			pub(super) init: Authority,
			pub(super) tail: Tail,
		}

		pub(super) enum Storage {
			Growing(Open),
			Chain(Segments),
		}

		impl Locked {
			pub(super) open spec fn auth(&self) -> Writer { self.init.auth() }

			pub(super) proof fn agree(tracked &self, tracked init: &GhostVar<usize>)
				requires self.auth().id() == init.id(),
				ensures self.auth()@ == init@,
			{
				self.init.0.agree(init);
			}

			pub(super) proof fn finish(tracked mut self, storage: Storage, end: usize, size: usize,
				tracked init: &mut GhostVar<usize>, tracked copy: &mut GhostVar<usize>, tracked receipt: &mut Writer)
				requires
					self.auth().id() == old(init).id(), old(receipt).id() == old(copy).id(),
					match storage {
						Storage::Growing(open) => self.tail.open is Some
							&& self.tail.open->Some_0.data() == open.segment.data
							&& self.tail.open->Some_0.end() == end <= open.segment.capacity <= size,
						Storage::Chain(chain) => chain.valid(self.tail.open, end, size),
					},
				ensures
					final(init).id() == old(init).id(), final(init)@ == end,
					final(copy).id() == old(copy).id(), final(copy)@ == end,
					final(receipt).id() == old(receipt).id(), final(receipt)@ == end,
			{
				self.init.0.update(init, end);
				receipt.update(copy, end);
			}
		}
	}
}

#[cfg(verus_keep_ghost)]
use locked::{Locked, Storage};

#[cfg(feature = "unsafe")]
#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Guard<'_, Open> {
	/// TRUSTED: the mutex lends its resources once, until the guard drops.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		with Tracked(inv): Tracked<&Ledger> -> t: Tracked<Locked>
		requires old(self).belongs(inv.constant().id),
		ensures !final(self).belongs(inv.constant().id), t@.auth().id() == inv.constant().init,
			t@.tail.open is Some, t@.tail.open->Some_0.data() == r.segment.data,
			t@.tail.open->Some_0.end() == t@.auth()@ <= r.segment.capacity <= inv.constant().size,
	))]
	fn open(&mut self) -> &mut Open {
		proof_with!(|= Tracked::assume_new());
		&mut self.0
	}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Guard<'_, Segments> {
	/// TRUSTED: the mutex lends its resources once, until the guard drops.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		with Tracked(inv): Tracked<&Ledger> -> t: Tracked<Locked>
		requires old(self).belongs(inv.constant().id),
		ensures !final(self).belongs(inv.constant().id), t@.auth().id() == inv.constant().init,
			r.valid(t@.tail.open, t@.auth()@, inv.constant().size),
	))]
	fn segments(&mut self) -> &mut Segments {
		proof_with!(|= Tracked::assume_new());
		&mut self.0
	}

	// TRUSTED: measuring allocated storage leaves its contents unchanged.
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	fn heap(&self) -> usize {
		self.0.heap()
	}
	// TRUSTED: the heap delta is accounting only and leaves the chain unchanged.
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	fn growth(&self, before: usize) -> usize {
		self.0.heap() - before
	}
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
enum Read<'a> {
	Whole(Bytes),
	#[cfg(feature = "unsafe")]
	Fixed(&'a Arc<Segment>, Guard<'a, Option<Bytes>>),
	#[cfg(feature = "unsafe")]
	Growing(Guard<'a, Open>),
	Chain(Guard<'a, Segments>),
}

#[cfg_attr(verus_keep_ghost, verus_verify)]
impl FrameContent {
	/// TRUSTED: OnceLock keeps the same backing and locks for the frame's lifetime.
	/// Whole payloads already own their initialized bytes.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(r =>
		requires start < end <= self.limit(),
		ensures match r {
			Read::Whole(_) => true,
			Read::Fixed(seg,_) => is_fixed(self.id()) && seg.data == fixed(self.id()) && seg.capacity == self.limit(),
			Read::Growing(g) => !is_fixed(self.id()) && g.belongs(self.id()),
			Read::Chain(g) => !is_fixed(self.id()) && g.belongs(self.id()),
		},
	))]
	fn read(&self, start: usize, end: usize) -> Read<'_> {
		match self.storage.get().expect("published bytes have storage") {
			FrameStorage::Shared(payload) => {
				let chunk = payload.chunk_at(start);
				Read::Whole(chunk.slice(..chunk.len().min(end - start)))
			}
			#[cfg(feature = "unsafe")]
			FrameStorage::Fixed { segment, shared } => Read::Fixed(segment, Guard(shared.lock())),
			#[cfg(feature = "unsafe")]
			FrameStorage::Growing(open) => Read::Growing(Guard(open.lock())),
			FrameStorage::Chain(segments) => Read::Chain(Guard(segments.lock())),
		}
	}

	// TRUSTED: an empty Bytes exposes no allocation contents.
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	fn empty() -> Bytes {
		Bytes::new()
	}

	/// TRUSTED: Bytes retains the sealed allocation.
	#[cfg_attr(verus_keep_ghost, verifier::external_body, verus_spec(
		requires range.start <= range.end <= segment::bytes_len(*sealed),
	))]
	fn sealed(sealed: &Bytes, range: Range<usize>) -> Bytes {
		sealed.slice(range)
	}

	#[cfg_attr(verus_keep_ghost, verus_spec(
		with Tracked(inv): Tracked<&Ledger>, Tracked(obs): Tracked<&Obs>
		requires self.valid(inv), obs.id() == inv.constant().history, end <= obs@.0, end <= self.limit(),
	))]
	pub(super) fn slice(&self, start: usize, end: usize) -> Bytes {
		if start >= end {
			return Self::empty();
		}
		let (written, _) = self.fields();
		match self.read(start, end) {
			Read::Whole(bytes) => bytes,
			#[cfg(feature = "unsafe")]
			Read::Fixed(segment, mut shared) => {
				let n;
				proof_decl! { let tracked init; }
				open_atomic_invariant!(inv => s => {
					#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&s.perm)))]
					let seen = written.acquire(Ordering::Acquire);
					n = seen;
					proof! { obs.agree(&s.history); init = s.fixed.tracked_borrow().duplicate(); }
				});
				let cache = shared.cache();
				proof_with!(Tracked(&init));
				segment::share(cache, segment, start..end, 0, n)
			}
			#[cfg(feature = "unsafe")]
			Read::Growing(mut guard) => {
				proof_with!(Tracked(inv) => Tracked(lock));
				let open = guard.open();
				let n;
				open_atomic_invariant!(inv => s => {
					#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&s.perm)))]
					let seen = written.acquire(Ordering::Acquire);
					n = seen;
					proof! { obs.agree(&s.history); lock.agree(&s.init); }
				});
				proof_with!(Tracked(&lock.tail.open.tracked_borrow().snapshot()));
				segment::share(&mut open.shared, &open.segment, start..end, 0, n)
			}
			Read::Chain(mut guard) => {
				proof_with!(Tracked(inv) => Tracked(lock));
				let segments = guard.segments();
				let index = start / SEGMENT;
				let base = index * SEGMENT;
				let range = start - base..(end - base).min(SEGMENT);
				if let Some(sealed) = segments.sealed.get(index) {
					return Self::sealed(sealed, range);
				}
				let n;
				open_atomic_invariant!(inv => s => {
					#[cfg_attr(verus_keep_ghost, verus_spec(with Tracked(&s.perm)))]
					let seen = written.acquire(Ordering::Acquire);
					n = seen;
					proof! { obs.agree(&s.history); lock.agree(&s.init); }
				});
				let open = segments.open.as_mut().expect("written bytes are sealed or open");
				#[cfg(feature = "unsafe")]
				{
					proof_with!(Tracked(&lock.tail.open.tracked_borrow().snapshot()));
					segment::share(&mut open.shared, &open.segment, range, base, n)
				}
				#[cfg(not(feature = "unsafe"))]
				open.slice(range, n, base)
			}
		}
	}
}

#[cfg(feature = "unsafe")]
#[cfg_attr(verus_keep_ghost, verus_verify)]
impl Guard<'_, Option<Bytes>> {
	/// TRUSTED: mutex dereference.
	#[cfg_attr(verus_keep_ghost, verifier::external_body)]
	fn cache(&mut self) -> &mut Option<Bytes> {
		&mut self.0
	}
}
