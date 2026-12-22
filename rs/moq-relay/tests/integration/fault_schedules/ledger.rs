//! What was published and what each reader got of it, and the rules between the two.

use std::{
	cell::RefCell,
	collections::{BTreeMap, BTreeSet},
	time::Duration,
};

use moq_net::Identity;

use super::{
	EVENTS, FRAME, FRAMES, IDLE, LATE,
	schedule::{Case, Client, ROLES, Role, overlaps},
	world::now,
};

/// A publisher's broadcast, by the order they were announced in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Publication(usize);

#[derive(Default)]
pub struct Ledger {
	published: RefCell<Vec<Published>>,
	/// When each reader first read a group whole.
	read: RefCell<BTreeMap<(Client, Publication, u64), Duration>>,
}

struct Published {
	broadcast: usize,
	identity: Identity,
	/// Each group by its key, and when its last frame was written.
	groups: BTreeMap<u64, Option<Duration>>,
	/// When its publisher ended it.
	finished: Option<Duration>,
}

impl Ledger {
	pub fn publish(&self, broadcast: usize, identity: Identity) -> Publication {
		let mut published = self.published.borrow_mut();
		published.push(Published {
			broadcast,
			identity,
			groups: BTreeMap::new(),
			finished: None,
		});
		Publication(published.len() - 1)
	}

	/// `publication` started a group at `key`, or wrote the last of it.
	pub fn wrote(&self, publication: Publication, key: u64, whole: bool) {
		self.published.borrow_mut()[publication.0]
			.groups
			.insert(key, whole.then(now));
	}

	pub fn finish(&self, publication: Publication) {
		self.published.borrow_mut()[publication.0].finished = Some(now());
	}

	pub fn finished(&self, publication: Publication) -> bool {
		self.published.borrow()[publication.0].finished.is_some()
	}

	/// The publication of `broadcast` with `identity`, which someone must have announced.
	pub fn find(&self, broadcast: usize, identity: Option<&Identity>) -> Publication {
		let published = self.published.borrow();
		let found = published
			.iter()
			.position(|published| published.broadcast == broadcast && Some(&published.identity) == identity);
		kio::sim_always!(found.is_some(), "a broadcast's identity was announced", "{identity:?}");
		Publication(found.unwrap())
	}

	/// Every group `publication` started so far in `keys`.
	pub fn keys(&self, publication: Publication, keys: std::ops::Range<u64>) -> Vec<u64> {
		let published = self.published.borrow();
		published[publication.0]
			.groups
			.range(keys)
			.map(|(&key, _)| key)
			.collect()
	}

	/// `reader` read the whole group `key`.
	pub fn read(&self, reader: Client, publication: Publication, key: u64) {
		tracing::info!(target: EVENTS, ?reader, ?publication, key, "read");
		self.read
			.borrow_mut()
			.entry((reader, publication, key))
			.or_insert_with(now);
	}

	/// The whole groups of the publication of `broadcast` still served that `got` lacks.
	pub fn missing(&self, broadcast: usize, got: &BTreeSet<(Publication, u64)>) -> Vec<u64> {
		let published = self.published.borrow();
		let (index, last) = (published.iter().enumerate())
			.rfind(|(_, published)| published.broadcast == broadcast)
			.expect("a publication");
		last.groups
			.iter()
			.filter(|(key, whole)| whole.is_some() && !got.contains(&(Publication(index), **key)))
			.map(|(&key, _)| key)
			.collect()
	}

	/// Require each reader whose direct peer link was cut to be fed again through the third relay
	/// before the idle timeout ends the cut session, where nothing else delayed the detour.
	fn check_reroutes(&self, case: &Case) {
		let read = self.read.borrow();
		for (index, fault) in case.faults.iter().enumerate() {
			if fault.end() < fault.start() + IDLE || case.masked(index) {
				continue;
			}
			for reader in case.clients().filter(|&client| case.detours(client, fault.kind)) {
				let cut = fault.start()..fault.start() + IDLE;
				let fed = read.iter().any(|(&(by, _, key), at)| {
					by == reader && Duration::from_millis(key) >= cut.start && *at < cut.end
				});
				kio::sim_sometimes!("a cut peer link had a detour");
				kio::sim_always!(
					reader.role != Role::Live || fed,
					"a stale peer link is routed around",
					"{reader:?} got no group written during {fault:?}"
				);
			}
		}
	}

	/// Require every reader to have read each group whole within [`LATE`] of its last frame,
	/// wherever no fault on its flow excuses it. Returns how many groups that held for.
	pub fn check(&self, case: &Case) -> u64 {
		self.check_reroutes(case);
		let (published, read) = (self.published.borrow(), self.read.borrow());
		let mut graded = 0;
		for reader in case.clients().filter(|client| client.role != Role::Publisher) {
			let disturbed = case.disturbed(reader);
			let written = published
				.iter()
				.enumerate()
				.filter(|(_, published)| published.broadcast == reader.broadcast)
				.flat_map(|(index, published)| published.groups.iter().map(move |group| (Publication(index), group)));
			for (publication, (&key, &whole)) in written {
				let Some(whole) = whole else { continue };
				let span = Duration::from_millis(key)..whole + LATE;
				if disturbed.iter().any(|disturbed| overlaps(disturbed, &span)) {
					continue;
				}
				graded += 1;
				let got = read.get(&(reader, publication, key));
				let ended = published[publication.0].finished;
				let waited = got.is_some_and(|&at| at > span.end && ended.is_some_and(|ended| at >= ended));
				kio::sim_always!(
					reader.role != Role::Ordered || !waited,
					"an ordered reader never waits for the track's end",
					"{reader:?}: {publication:?} group {key}, whole at {whole:?}, was read at {got:?}"
				);
				// Nothing past it was read either: one that failed and was passed over is no stall.
				let last = (reader, publication, u64::MAX);
				let stuck = got.is_none() && read.range((reader, publication, key)..=last).next().is_none();
				kio::sim_always!(
					reader.role != Role::Ordered || !stuck,
					"an ordered reader never stops for good",
					"{reader:?}: {publication:?} has nothing from group {key} on, whole at {whole:?}"
				);
				let timely = got.is_some_and(|&at| at <= span.end);
				kio::sim_always!(
					timely || !case.collapsed(reader, span.start),
					"a healed link carries the media again",
					"{reader:?}: {publication:?} group {key}, whole at {whole:?}, was read at {got:?}"
				);
				kio::sim_always!(
					timely,
					"an undisturbed reader gets every group in time",
					"{reader:?}: {publication:?} group {key}, whole at {whole:?}, was read at {got:?}"
				);
			}
		}
		graded
	}
}

/// The bytes of a frame, which name everything they belong to and differ from any other's.
pub fn payload(publication: Publication, key: u64, frame: usize) -> Vec<u8> {
	let mut state = (publication.0 as u64) << 48 ^ (frame as u64) << 40 ^ key;
	let mut bytes = Vec::with_capacity(FRAME);
	while bytes.len() < FRAME {
		// SplitMix64's step, so a byte out of place never matches.
		state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
		let mixed = (state ^ (state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
		bytes.extend_from_slice(&(mixed ^ (mixed >> 27)).to_le_bytes());
	}
	bytes.truncate(FRAME);
	bytes
}

/// Read `group` to its end, requiring exactly what `publication` wrote at its key: whole, or
/// an error, never short or altered.
pub async fn read_whole(
	mut group: moq_net::group::Consumer,
	publication: Publication,
) -> Result<u64, (u64, moq_net::Error)> {
	let key = group.start;
	let mut frames = 0;
	loop {
		let frame = match group.read_frame().await {
			Ok(Some(frame)) => frame,
			Ok(None) => break,
			Err(err) => {
				kio::sim_sometimes!(frames > 0, "a group was reset partway");
				return Err((key, err));
			}
		};
		kio::sim_always!(
			frames < FRAMES && frame.payload == payload(publication, key, frames),
			"a frame carries what was written under its identity",
			"{publication:?} group {key} frame {frames}: {} bytes",
			frame.payload.len()
		);
		frames += 1;
	}
	kio::sim_always!(
		frames == FRAMES,
		"a group ends cleanly only once whole",
		"{publication:?} group {key} ended after {frames} frames"
	);
	Ok(key)
}

const _: () = assert!(
	matches!(ROLES[0], Role::Publisher),
	"`Broadcast::relays` starts with the publisher's"
);
