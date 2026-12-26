//! Shared by the gateway crates' benchmark targets via `#[path]`, so they read and check a
//! broadcast alike: every media track its catalog lists, each group whole, each frame's media
//! payload digested apart from the timestamp a hop restamps.

use std::collections::BTreeMap;

use futures_util::future::join_all;
use kio::clock::Instant;
use moq_mux::catalog::Stream as _;

/// One group as read: how many frames it held, and the digest of their media payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
	pub frames: usize,
	pub digest: u64,
}

/// Every media track of a broadcast, keyed by kind and codec, each with its groups and when each
/// arrived whole.
pub type Read = BTreeMap<String, Vec<(Group, Instant)>>;

impl Group {
	/// A group with no frames yet.
	pub fn new() -> Self {
		Self {
			frames: 0,
			digest: 0xcbf2_9ce4_8422_2325,
		}
	}

	/// Add a frame with this media payload, folding it into the FNV-1a digest.
	pub fn push(&mut self, payload: &[u8]) {
		self.frames += 1;
		for &byte in payload {
			self.digest = (self.digest ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
		}
	}
}

/// Read every group of every media track the first catalog listing any of the broadcast at `path`
/// lists, once announced, from the oldest the publisher holds until each track ends, in track
/// order. Frames use the Legacy container.
pub async fn read<E: moq_mux::catalog::hang::CatalogExt>(
	origin: moq_net::origin::Consumer,
	path: moq_net::Path,
) -> Read {
	let broadcast = origin
		.follow(path.as_str(), None)
		.expect("follow")
		.available()
		.await
		.expect("announce")
		.expect("a broadcast");
	let mut catalog = moq_mux::catalog::Consumer::<E>::new(&broadcast, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.expect("catalog");
	// A publisher may list its renditions after an empty first catalog.
	let catalog = loop {
		let catalog = catalog.next().await.expect("catalog").expect("a catalog").value;
		if !catalog.video.renditions.is_empty() || !catalog.audio.renditions.is_empty() {
			break catalog;
		}
	};
	let video = catalog
		.video
		.renditions
		.iter()
		.map(|(name, config)| (name.clone(), format!("video-{}", config.codec)));
	let audio = catalog
		.audio
		.renditions
		.iter()
		.map(|(name, config)| (name.clone(), format!("audio-{}", config.codec)));
	let reads = video.chain(audio).map(|(name, key)| {
		let broadcast = broadcast.clone();
		async move {
			let subscription = moq_net::track::Subscription::default()
				.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Oldest)]);
			let mut track = broadcast
				.track(&name)
				.expect("track")
				.subscribe(subscription)
				.await
				.expect("subscribe");
			let mut groups = Vec::new();
			while let Some(mut group) = track.recv_group().await.expect("track") {
				let start = group.start;
				let mut read = Group::new();
				while let Some(frame) = group.read_frame().await.expect("group") {
					let frame = hang::container::Frame::decode(frame.payload).expect("frame");
					read.push(&frame.payload);
				}
				groups.push((start, read, Instant::now()));
			}
			// The cache offers the groups it holds newest first, so put them in track order.
			groups.sort_by_key(|(start, ..)| *start);
			(key, groups.into_iter().map(|(_, read, at)| (read, at)).collect())
		}
	});
	join_all(reads).await.into_iter().collect()
}

/// What [`verify`] found across the streams it checked.
#[derive(Default)]
pub struct Verified {
	/// From each source group's arrival to its copy's, one sample per delivered group.
	pub delivery: Vec<std::time::Duration>,
	/// Source groups before the one each copy joined at.
	pub joined_late: u64,
}

/// Check `received` carries every track of `sent`, each one every group whole from the group its
/// copy joined at to the end, adding each group's delivery to `verified`.
///
/// A live export joins at the latest group, so a copy may start past the source's first; every
/// group after that must arrive. `stream` names the pair in a failure.
pub fn verify(stream: &str, sent: &Read, received: &Read, verified: &mut Verified) {
	assert_eq!(
		sent.keys().collect::<Vec<_>>(),
		received.keys().collect::<Vec<_>>(),
		"{stream} tracks"
	);
	for (key, groups) in sent {
		let copies = &received[key];
		assert!(!copies.is_empty(), "{stream} {key} delivered nothing");
		let joined = groups
			.len()
			.checked_sub(copies.len())
			.unwrap_or_else(|| panic!("{stream} {key} delivered more groups than were sent"));
		assert_eq!(
			groups[joined..].iter().map(|(group, _)| group).collect::<Vec<_>>(),
			copies.iter().map(|(group, _)| group).collect::<Vec<_>>(),
			"{stream} {key} groups from the join"
		);
		verified.joined_late += joined as u64;
		for ((_, sent), (_, received)) in groups[joined..].iter().zip(copies) {
			verified.delivery.push(received.saturating_duration_since(*sent));
		}
	}
}
