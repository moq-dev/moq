//! Weak indexed identity; delivery records and streaming readers own the bytes.
use super::*;
use crate::util::InlineMutex as Mutex;
use std::collections::hash_map::RandomState;
use std::hash::Hash;
use std::sync::atomic::AtomicU64;

type Map<K, V> = hashbrown::HashMap<K, V, RandomState>;

fn insert<K: Eq + Hash, V>(map: &mut Map<K, V>, key: K, value: V, bill: &cache::Extra) {
	let before = map.allocation_size();
	map.insert(key, value);
	bill.add((map.allocation_size() - before) as u64);
}

fn remove<K: Eq + Hash, V>(map: &mut Map<K, V>, key: &K, bill: &cache::Extra) {
	map.remove(key);
	if map.is_empty() {
		let bytes = map.allocation_size();
		*map = Map::default();
		bill.sub(bytes as u64);
	}
}

/// Object IDs are not frame ordinals on a sparse IETF stream.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::model) enum Key {
	Frame(u64),
	Object(u64),
}

pub(super) enum Input {
	Whole(Payload),
	Stream(Option<FrameBuf>),
	Adopt(frame::Shared),
}

pub(super) struct Spec {
	pub key: Key,
	pub size: u64,
	pub inflated: Option<u64>,
}

struct Row {
	inflated: Option<u64>,
	content: frame::SharedWeak,
}

pub(in crate::model) struct Content {
	state: Mutex<Map<Key, Row>>,
	frame_charge: AtomicU64,
	bill: cache::Extra,
	plain: Mutex<Option<Arc<Plain>>>,
	views: AtomicUsize,
	index: Mutex<Option<(Arc<Index>, u64)>>,
	// Every copy attached, which bill one another's frames to the session together.
	pub(super) siblings: cache::Siblings,
}

impl Content {
	pub(super) fn new(charge: &cache::Charge, plain: Option<Arc<Plain>>) -> Arc<Self> {
		let bill = charge.extra();
		bill.add((2 * size_of::<usize>() + size_of::<Self>()) as u64);
		Arc::new(Self {
			state: Mutex::default(),
			frame_charge: AtomicU64::new(0),
			bill,
			plain: Mutex::new(plain),
			views: AtomicUsize::new(0),
			index: Mutex::default(),
			siblings: cache::Siblings::default(),
		})
	}

	pub(super) fn key(index: usize, fields: Option<&super::super::object::Fields>, wire: bool) -> Key {
		if wire || fields.is_some() {
			Key::Object(fields.map_or(index as u64, |fields| fields.id))
		} else {
			Key::Frame(index as u64)
		}
	}

	pub(super) fn row(
		self: &Arc<Self>,
		spec: Spec,
		input: Input,
		charge: &cache::Charge,
		transferred: Option<cache::Extra>,
	) -> Result<frame::Shared> {
		let Spec { key, size, inflated } = spec;
		let mut state = self.state.lock();
		if let Some(row) = state.get(&key) {
			if let Some(shared) = row.content.upgrade() {
				let matches = shared.size() as u64 == size && row.inflated == inflated;
				// A temporary strong owner must never drop under this mutex: its last
				// release removes its weak record through `forget_frame`.
				drop(state);
				if !matches {
					return Err(Error::ProtocolViolation);
				}
				let payload = match input {
					Input::Whole(payload) => Some(payload),
					Input::Adopt(shared) => Some(shared.freeze()),
					Input::Stream(_) => None,
				};
				if let Some(payload) = payload {
					let delivery = shared.fork();
					let mut at = 0;
					while at < payload.len() {
						let chunk = payload.chunk_at(at);
						delivery.append(&chunk)?;
						at += chunk.len();
					}
				}
				return Ok(shared);
			}
			state.remove(&key);
		}
		// Retained bytes/frame limits remain per delivery. Combining valid disjoint
		// ranges must not introduce a stricter aggregate admission policy.
		check_size(size, inflated)?;
		let shared = match input {
			Input::Whole(payload) => frame::Shared::from_payload(payload),
			Input::Stream(Some(buf)) => buf.shared(),
			Input::Stream(None) => FrameBuf::new(size as usize).shared(),
			Input::Adopt(shared) => frame::Shared::from_payload(shared.freeze()),
		};
		if !shared.identify(self.clone(), key) {
			drop(state);
			return Err(Error::ProtocolViolation);
		}
		shared.bill_content(transferred.unwrap_or_else(|| charge.extra()));
		insert(
			&mut state,
			key,
			Row {
				inflated,
				content: shared.downgrade(),
			},
			&self.bill,
		);
		drop(state);
		Ok(shared)
	}

	pub(in crate::model) fn charge_frame(&self, bytes: u64) {
		self.frame_charge.fetch_add(bytes, Ordering::Relaxed);
	}

	/// Release a dropped frame's `charge`, and the row at `key` if `owns` finds the row is
	/// that frame's rather than a successor's.
	pub(in crate::model) fn forget_frame(&self, key: Key, owns: impl FnOnce(&frame::SharedWeak) -> bool, charge: u64) {
		self.frame_charge
			.try_update(Ordering::Relaxed, Ordering::Relaxed, |total| total.checked_sub(charge))
			.expect("canonical frame charge underflow");
		let mut state = self.state.lock();
		if state.get(&key).is_some_and(|row| owns(&row.content)) {
			remove(&mut state, &key, &self.bill);
		}
	}

	pub(super) fn attach(&self, charge: &cache::Charge) -> Option<Arc<Plain>> {
		self.siblings.update(charge);
		let mut plain = self.plain.lock();
		self.views.fetch_add(1, Ordering::Relaxed);
		if plain.as_ref().is_some_and(|plain| plain.lock().released.is_some()) {
			*plain = Some(Arc::new(Plain::new(charge.extra())));
		}
		plain.clone()
	}

	pub(super) fn detach(&self, err: Error) {
		let plain = self.plain.lock();
		if self.views.fetch_sub(1, Ordering::AcqRel) == 1
			&& let Some(plain) = plain.as_ref()
		{
			plain.release(err);
		}
	}

	#[cfg(test)]
	fn frames(&self) -> Vec<frame::Shared> {
		self.state
			.lock()
			.values()
			.filter_map(|row| row.content.upgrade())
			.collect()
	}

	#[cfg(test)]
	pub(in crate::model) fn cost(&self) -> (usize, usize, u64) {
		let frames = self.frames();
		let bytes = frames.iter().map(frame::Shared::written).sum();
		assert_eq!(
			frames.iter().map(frame::Shared::content_size).sum::<u64>(),
			self.frame_charge.load(Ordering::Relaxed)
		);
		(frames.len(), bytes, self.size())
	}

	pub(super) fn size(&self) -> u64 {
		self.bill.size()
			+ self.plain.lock().as_ref().map_or(0, |plain| plain.bill.size())
			+ self.frame_charge.load(Ordering::Relaxed)
	}
}

impl Drop for Content {
	fn drop(&mut self) {
		if let Some(plain) = self.plain.get_mut()
			&& plain.lock().released.is_none()
		{
			plain.release(Error::Dropped);
		}
		if let Some((index, key)) = self.index.get_mut().take() {
			let mut state = index.state.lock();
			if state.get(&key).is_some_and(|owner| std::ptr::eq(owner.as_ptr(), self)) {
				remove(&mut state, &key, index.bill.get().expect("registered index is billed"));
			}
		}
	}
}

/// Only live content owners occupy the index; a dead owner removes its weak entry.
/// A new publisher incarnation replaces the entry instead of inheriting old bytes.
#[derive(Default)]
pub(in crate::model) struct Contents(Mutex<Weak<Index>>);

#[derive(Default)]
struct Index {
	state: Mutex<Map<u64, Weak<Content>>>,
	bill: OnceLock<cache::Extra>,
}

impl Contents {
	pub(in crate::model) fn get(&self, key: u64) -> Option<Arc<Content>> {
		let index = self.0.lock().upgrade()?;
		let state = index.state.lock();
		state.get(&key).and_then(Weak::upgrade)
	}

	pub(in crate::model) fn remove(&self, key: u64) {
		let Some(index) = self.0.lock().upgrade() else {
			return;
		};
		let mut state = index.state.lock();
		remove(&mut state, &key, index.bill.get().expect("registered index is billed"));
	}

	pub(in crate::model) fn insert(&self, key: u64, content: &Arc<Content>, charge: &cache::Charge) {
		let index = {
			let mut current = self.0.lock();
			match current.upgrade() {
				Some(index) => index,
				None => {
					let index = Arc::new(Index::default());
					*current = Arc::downgrade(&index);
					index
				}
			}
		};
		let mut state = index.state.lock();
		let bill = index.bill.get_or_init(|| {
			let bill = charge.extra();
			bill.add((2 * size_of::<usize>() + size_of::<Index>()) as u64);
			bill
		});
		insert(&mut state, key, Arc::downgrade(content), bill);
		drop(state);
		*content.index.lock() = Some((index, key));
	}
}

/// The actual weak-index/strong-frame ownership used by canonical cache accounting.
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) struct StorageBench {
	content: Arc<Content>,
	_owners: Vec<Vec<frame::Shared>>,
	_charge: cache::Charge,
}

#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
impl StorageBench {
	#[cfg(feature = "_fuzz")]
	pub(crate) fn group_heap(live: fn() -> usize) -> (usize, u64) {
		let pool = cache::Pool::unbounded();
		let account = cache::Track::new(pool.clone(), Default::default(), Default::default(), kio::Weak::new());
		let charge = account.charge();
		let baseline = pool.used();
		let before = live();
		let contents = Contents::default();
		let content = Content::new(&charge, None);
		content.attach(&charge);
		contents.insert(0, &content, &charge);
		assert!(Arc::ptr_eq(&contents.get(0).unwrap(), &content));

		let entry = Entry::plain(frame::Frame::new(Timestamp::ZERO, Bytes::new()).into(), 0);
		entry.release();
		let release = Release::new(charge.extra());
		assert!(release.error.lock().is_none());

		// Sibling vector capacity is separate from the content, index and release bills.
		let siblings = content.siblings.heap();
		assert!(siblings > 0);
		let heap = live() - before - siblings;
		let billed = pool.used() - baseline;
		content.detach(Error::Dropped);
		(heap, billed)
	}

	pub(crate) fn new(frames: usize, views: usize) -> Self {
		Self::build(frames, views, false)
	}

	/// [`Self::new`] with one view, each frame streamed in two chunks rather than handed over whole.
	pub(crate) fn chunked(frames: usize) -> Self {
		Self::build(frames, 1, true)
	}

	fn build(frames: usize, views: usize, chunked: bool) -> Self {
		let account = cache::Track::new(
			cache::Pool::unbounded(),
			Default::default(),
			Default::default(),
			kio::Weak::new(),
		);
		let charge = account.charge();
		let content = Content::new(&charge, None);
		let mut owners = Vec::with_capacity(frames);
		for index in 0..frames {
			let spec = Spec {
				key: Key::Frame(index as u64),
				size: 64,
				inflated: None,
			};
			let owner = match chunked {
				false => content.row(spec, Input::Whole(Bytes::from(vec![0; 64]).into()), &charge, None),
				true => {
					let buf = FrameBuf::new(64);
					let owner = content.row(spec, Input::Stream(Some(buf.clone())), &charge, None);
					buf.append(&[0; 32]).unwrap();
					buf.append(&[0; 32]).unwrap();
					// Committing a frame freezes it, as `Producer::finish` and canonicalizing do.
					if let Ok(owner) = &owner {
						owner.freeze();
					}
					owner
				}
			};
			owners.push(owner.unwrap());
		}
		let held = (0..views).map(|_| owners.clone()).collect();
		Self {
			content,
			_owners: held,
			_charge: charge,
		}
	}

	pub(crate) fn size(&self) -> u64 {
		self.content.size()
	}
}

#[cfg(test)]
mod tests;
