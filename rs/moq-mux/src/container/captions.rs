//! Publish the CEA-608 captions a video track carries in its SEI as `cea608` text tracks.
//!
//! The SEI stays in the video. Each channel (`CC1` to `CC4`) gets its own track, opened when it
//! first carries caption data, whose frames hold that channel's raw byte pairs at the presentation
//! time of the access unit carrying them. Access units arrive in decode order, so each waits
//! until no later one can present before it: until its presentation time passes the latest decode
//! time, or, for a source that gives none, until as many access units have followed it as the
//! source has ever reordered across. Groups cut at the video's keyframes in presentation order.
//!
//! A broadcast carries one track per channel, whichever of its video renditions carry it: the
//! first to carry a channel publishes it, and when that rendition's captions end, are aborted, or
//! are dropped (an HLS variant evicted, say), the next rendition carrying the channel takes over
//! on the same track, so a player keeps the track it selected. The last rendition to end ends it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::catalog::hang::{CatalogExt, Wire};
use crate::codec::cea608::Codec;
use crate::codec::cea608::{Demux, Triple};

/// An SEI declares more `cc_data` than it holds.
#[derive(Debug, Clone, thiserror::Error)]
#[error("truncated CEA-608 cc_data")]
#[non_exhaustive]
pub struct InvalidCaptions;

/// The most access units held for reordering, whatever the decode times say, so a source whose
/// decode times never pass its presentation times can't grow the queue without bound. H.264 and
/// H.265 reorder at most 16 pictures.
const MAX_HELD: usize = 32;

/// How many access units a source without decode times is assumed to reorder across before it
/// shows more.
const REORDER: u64 = 2;

/// One access unit, waiting for its turn in presentation order.
struct Unit {
	pts: moq_net::Timestamp,
	/// Its place in decode order.
	index: u64,
	keyframe: bool,
	triples: Vec<Triple>,
}

type Track = crate::container::Producer<Wire, hang::catalog::TextConfig>;

/// Publishes the track for a channel.
type Open = Box<dyn Fn(usize) -> crate::Result<Track> + Send + Sync>;

/// Which caption source publishes each channel of one broadcast, and the channel's track, shared by
/// every clone of its catalog producer. A channel keeps its track when another source takes it
/// over, so a player reading it keeps reading the same track.
#[derive(Clone, Default)]
pub(crate) struct Owners(Arc<Mutex<Elected>>);

#[derive(Default)]
struct Elected {
	next: u64,
	/// Sources that have not ended, aborted, or been dropped.
	live: usize,
	/// Sources not yet dropped.
	handles: usize,
	channels: [Option<Channel>; 4],
}

/// One channel's track and who writes it.
struct Channel {
	state: Writer,
	track: Track,
	/// The latest presentation time written, which a straggler may not precede.
	written: Option<moq_net::Timestamp>,
}

/// Who writes a channel's track.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Writer {
	/// The source with this id.
	Source(u64),
	/// Nobody, until the next source carrying the channel takes it.
	Free,
	/// Nobody ever again: the last source ended the track.
	Ended,
}

impl Channel {
	fn written_by(&self, id: u64) -> bool {
		self.state == Writer::Source(id)
	}
}

impl Owners {
	fn lock(&self) -> std::sync::MutexGuard<'_, Elected> {
		self.0.lock().expect("caption owners poisoned")
	}

	/// A new source's id.
	fn join(&self) -> u64 {
		let mut elected = self.lock();
		elected.next += 1;
		elected.live += 1;
		elected.handles += 1;
		elected.next
	}
}

/// The caption tracks of one video track.
pub(crate) struct Captions {
	open: Open,
	owners: Owners,
	id: u64,
	codec: Codec,
	demux: Demux,
	/// Access units in presentation order.
	held: VecDeque<Unit>,
	/// The deepest reordering seen on a source without decode times: the most access units by
	/// which one decodes after another it presents before.
	reorder: u64,
	/// How many access units arrived.
	count: u64,
	/// The presentation time and place in decode order of the latest access unit released.
	released: Option<(moq_net::Timestamp, u64)>,
	/// Whether this source ended, aborted, or was dropped.
	left: bool,
}

impl Captions {
	/// The captions of a video track publishing under `catalog`, whose NAL units are `codec`'s.
	pub fn new<E: CatalogExt>(catalog: crate::catalog::Producer<E>, codec: Codec) -> Self {
		let broadcast = catalog.broadcast();
		let owners = catalog.caption_owners();
		let open = move |channel: usize| open(&broadcast, &catalog, channel);
		Self {
			open: Box::new(open),
			id: owners.join(),
			owners,
			codec,
			demux: Demux::default(),
			held: VecDeque::new(),
			reorder: REORDER,
			count: 0,
			released: None,
			left: false,
		}
	}

	/// Read an Annex-B access unit, or a length-prefixed one when `length_size` is set, and take
	/// its captions as [`push`](Self::push) does.
	pub fn access_unit(
		&mut self,
		payload: &bytes::Bytes,
		length_size: Option<usize>,
		pts: moq_net::Timestamp,
		decode: Option<moq_net::Timestamp>,
		keyframe: bool,
	) -> crate::Result<()> {
		let mut triples = Vec::new();
		crate::codec::cea608::access_unit(payload, length_size, self.codec, &mut triples)?;
		self.push(pts, decode, keyframe, triples)
	}

	/// Take an access unit's captions, at its presentation time on the catalog clock and its
	/// decode time, when that differs. A keyframe starts a group on every caption track.
	pub fn push(
		&mut self,
		pts: moq_net::Timestamp,
		decode: Option<moq_net::Timestamp>,
		keyframe: bool,
		triples: Vec<Triple>,
	) -> crate::Result<()> {
		let index = self.count;
		self.count += 1;
		let at = self.held.partition_point(|unit| unit.pts <= pts);
		// How far in decode order this access unit follows the earliest held one it presents before.
		let mut depth = self.held.range(at..).map(|unit| index - unit.index).max().unwrap_or(0);
		if let Some((released, released_index)) = self.released
			&& pts < released
		{
			depth = depth.max(index - released_index);
			if !triples.is_empty() {
				tracing::warn!(
					?pts,
					?released,
					reorder = self.reorder,
					"a caption access unit presents before one already written; dropping its captions"
				);
			}
		}
		self.held.insert(
			at,
			Unit {
				pts,
				index,
				keyframe,
				triples,
			},
		);
		match decode {
			// Every later access unit decodes at or after this one, so presents no earlier.
			Some(decode) => self.release(|unit| unit.pts <= decode),
			// No later access unit presents before one followed by as many as the deepest reordering.
			None => {
				self.reorder = self.reorder.max(depth).min(MAX_HELD as u64);
				let reorder = self.reorder;
				self.release(|unit| index - unit.index >= reorder)
			}
		}
	}

	/// Write the earliest held access units while `ready` says so, or while more than [`MAX_HELD`]
	/// are held.
	fn release(&mut self, ready: impl Fn(&Unit) -> bool) -> crate::Result<()> {
		while let Some(unit) = self.held.front() {
			if !ready(unit) && self.held.len() <= MAX_HELD {
				break;
			}
			let unit = self.held.pop_front().expect("a held unit");
			self.released = Some((unit.pts, unit.index));
			if unit.keyframe {
				self.cut(Some(unit.pts))?;
			}
			self.write(unit)?;
		}
		Ok(())
	}

	/// Write everything held.
	fn flush(&mut self) -> crate::Result<()> {
		self.release(|_| true)
	}

	/// Close every open group this source writes, so the next caption opens one: at `end`, the
	/// keyframe, or with no end after a loss.
	fn cut(&mut self, end: Option<moq_net::Timestamp>) -> crate::Result<()> {
		let mut elected = self.owners.lock();
		for channel in elected.channels.iter_mut().flatten() {
			if channel.written_by(self.id) && !channel.track.needs_keyframe() {
				channel.track.cut(end)?;
			}
		}
		Ok(())
	}

	fn write(&mut self, unit: Unit) -> crate::Result<()> {
		if unit.triples.is_empty() || self.left {
			return Ok(());
		}
		let mut payloads: [Vec<u8>; 4] = Default::default();
		for triple in unit.triples {
			if let Some(channel) = self.demux.route(triple) {
				payloads[channel as usize].extend_from_slice(&triple.pair);
			}
		}
		let mut elected = self.owners.lock();
		for (index, payload) in payloads.into_iter().enumerate() {
			if payload.is_empty() {
				continue;
			}
			let slot = &mut elected.channels[index];
			match slot.as_ref().map(|channel| channel.state) {
				Some(Writer::Source(id)) if id != self.id => continue,
				Some(Writer::Source(_) | Writer::Free) => {}
				Some(Writer::Ended) | None => {
					*slot = Some(Channel {
						state: Writer::Free,
						track: (self.open)(index)?,
						written: None,
					})
				}
			}
			let channel = slot.as_mut().expect("an open track");
			channel.state = Writer::Source(self.id);
			// A new group starts past every earlier one, which a source taking the channel over may
			// not have reached yet.
			let keyframe = channel.track.needs_keyframe();
			if channel
				.written
				.is_some_and(|written| unit.pts < written || (keyframe && unit.pts == written))
			{
				continue;
			}
			channel.track.write(crate::container::Frame {
				timestamp: unit.pts,
				decode: None,
				duration: None,
				keyframe,
				payload: payload.into(),
			})?;
			channel.written = Some(unit.pts);
		}
		Ok(())
	}

	/// Whether this source publishes `channel` (0 to 3) now.
	#[cfg(test)]
	fn owns(&self, channel: usize) -> bool {
		self.owners.lock().channels[channel]
			.as_ref()
			.is_some_and(|channel| channel.written_by(self.id))
	}

	/// Stop publishing: give up every channel, for the next source carrying it to take over on the
	/// same track. The last source to leave ends each track, or aborts it with `err`.
	fn leave(&mut self, err: Option<moq_net::Error>) -> crate::Result<()> {
		if self.left {
			return Ok(());
		}
		let mut elected = self.owners.lock();
		let last = elected.live == 1;
		let mut result = Ok(());
		for slot in elected.channels.iter_mut() {
			let Some(channel) = slot else { continue };
			let owned = channel.written_by(self.id);
			match (channel.state, last, &err) {
				(Writer::Ended, _, _) => {}
				// The next owner's pairs need not follow on from these, so the group ends at a loss.
				(_, false, _) => {
					if owned && !channel.track.needs_keyframe() {
						result = result.and(channel.track.cut(None));
					}
					if owned {
						channel.state = Writer::Free;
					}
				}
				(_, true, None) => {
					result = result.and(channel.track.end());
					channel.state = Writer::Ended;
				}
				(_, true, Some(err)) => slot.take().expect("a channel").track.abort(err.clone()),
			}
		}
		elected.live -= 1;
		self.left = true;
		result
	}

	/// Write everything held and close each open group, without an end, for a source that
	/// lost what came between.
	pub fn rejoin(&mut self) -> crate::Result<()> {
		self.flush()?;
		self.demux.reset();
		self.cut(None)
	}

	/// Write everything held and mark a new timeline on every caption track this source writes.
	/// The 608 state of the old timeline does not carry over.
	pub fn discontinuity(&mut self) -> crate::Result<()> {
		self.flush()?;
		self.released = None;
		self.demux.reset();
		let mut elected = self.owners.lock();
		for channel in elected.channels.iter_mut().flatten() {
			if channel.written_by(self.id) {
				channel.track.discontinuity()?;
				channel.written = None;
			}
		}
		Ok(())
	}

	/// Write everything held and stop publishing, keeping the first error. Another rendition
	/// carrying a channel takes it over; the last to end ends the tracks, which stay servable
	/// until every source is dropped.
	pub fn end(&mut self) -> crate::Result<()> {
		let result = self.flush();
		result.and(self.leave(None))
	}

	/// Stop publishing after `err`. Another rendition carrying a channel takes it over; the last to
	/// stop aborts the tracks with `err`.
	pub fn abort(&mut self, err: moq_net::Error) {
		let _ = self.leave(Some(err));
	}
}

impl Drop for Captions {
	fn drop(&mut self) {
		let _ = self.leave(Some(moq_net::Error::Dropped));
		let mut elected = self.owners.lock();
		elected.handles -= 1;
		// The tracks hold the catalog that holds these owners, so the last source lets them go.
		if elected.handles == 0 {
			elected.channels = Default::default();
		}
	}
}

/// Publish the track for `channel` (0 to 3 for `CC1` to `CC4`).
fn open<E: CatalogExt>(
	broadcast: &moq_net::broadcast::Producer,
	catalog: &crate::catalog::Producer<E>,
	channel: usize,
) -> crate::Result<Track> {
	let name = format!("CC{}", channel + 1);
	let mut config = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Cea608);
	config.role = hang::catalog::TextRole::Caption;
	config.label = Some(name.clone());
	config.channel = Some(name.clone());
	let wire = Wire::new(&config.container, crate::container::Kind::Data)?;
	let track = broadcast.unique_track(
		&format!(".{}", name.to_lowercase()),
		catalog.track_info(hang::catalog::PRIORITY.text),
	);
	catalog.text(track, wire, config)
}

/// Every `cea608` track in a catalog's `text` section, by channel: its frames as (microseconds, payload).
#[cfg(test)]
pub(crate) async fn read_cea608(
	consumer: &moq_net::broadcast::Consumer,
	text: &hang::catalog::Text,
) -> std::collections::BTreeMap<String, Vec<(u64, Vec<u8>)>> {
	let mut tracks = std::collections::BTreeMap::new();
	for (name, config) in &text.renditions {
		assert_eq!(config.format, hang::catalog::TextFormat::Cea608);
		assert_eq!(config.role, hang::catalog::TextRole::Caption);
		assert_eq!(config.label, config.channel, "the default label names the channel");
		let track = consumer
			.track(name)
			.unwrap()
			.subscribe(crate::container::test_util::within(std::time::Duration::from_secs(30)))
			.await
			.unwrap();
		let mut reader = crate::container::Consumer::new(track, Wire::legacy(crate::container::Kind::Data));
		let mut frames = Vec::new();
		while let Some(frame) = reader.read_frame().await.unwrap() {
			frames.push((frame.timestamp.as_micros().unwrap() as u64, frame.payload.to_vec()));
		}
		let channel = config.channel.clone().expect("a channel");
		assert!(tracks.insert(channel, frames).is_none(), "one track per channel");
	}
	tracks
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Shift every frame so the earliest of all sits at zero.
	fn relative(
		mut tracks: std::collections::BTreeMap<String, Vec<(u64, Vec<u8>)>>,
	) -> std::collections::BTreeMap<String, Vec<(u64, Vec<u8>)>> {
		let origin = tracks.values().flatten().map(|(at, _)| *at).min().unwrap_or_default();
		for frames in tracks.values_mut() {
			for (at, _) in frames.iter_mut() {
				*at -= origin;
			}
		}
		tracks
	}

	fn triple(pair: [u8; 2]) -> Triple {
		Triple { kind: 0, pair }
	}

	fn at(ms: u64) -> moq_net::Timestamp {
		moq_net::Timestamp::from_millis(ms).unwrap()
	}

	/// Two renditions of one broadcast carry CC1. The first to carry it publishes the one track;
	/// when that rendition is dropped, as an HLS variant is evicted, the other takes it over on the
	/// same track, so a player reading it keeps receiving captions.
	#[tokio::test(start_paused = true)]
	async fn one_publisher_per_channel_hands_off_on_eviction() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let _reserved = catalog.reserve();
		let mut high = Captions::new(catalog.clone(), Codec::H264);
		let mut low = Captions::new(catalog.clone(), Codec::H264);

		for (ms, keyframe, pair) in [(0, true, [0x94, 0x20]), (33, false, [0xc8, 0x49])] {
			high.push(at(ms), Some(at(ms)), keyframe, vec![triple(pair)]).unwrap();
			low.push(at(ms), Some(at(ms)), keyframe, vec![triple(pair)]).unwrap();
		}
		high.flush().unwrap();
		low.flush().unwrap();
		let snapshot = catalog.snapshot();
		assert_eq!(
			snapshot.text.renditions.len(),
			1,
			"one CC1 track, not one per rendition"
		);
		let first = snapshot.text.renditions.keys().next().unwrap().clone();

		// Evict the publishing rendition: the track stays in the catalog.
		drop(high);
		assert_eq!(catalog.snapshot().text.renditions.keys().collect::<Vec<_>>(), [&first]);

		// The other rendition carries the channel on, through the same track.
		low.push(at(66), Some(at(66)), true, vec![triple([0x94, 0x2f])])
			.unwrap();
		low.end().unwrap();
		let snapshot = catalog.snapshot();
		assert_eq!(snapshot.text.renditions.len(), 1);
		assert_eq!(snapshot.text.renditions.keys().next().unwrap(), &first);
		let tracks = relative(read_cea608(&consumer, &snapshot.text).await);
		assert_eq!(
			tracks["CC1"],
			[
				(0, vec![0x94, 0x20]),
				(33_000, vec![0xc8, 0x49]),
				(66_000, vec![0x94, 0x2f])
			]
		);
	}

	/// A pause in the captions longer than a group reads as no gap: each caption group opens at the
	/// first caption after a keyframe, and the starts between are declared skipped.
	#[tokio::test(start_paused = true)]
	async fn a_pause_longer_than_a_group_reads_as_no_gap() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let _reserved = catalog.reserve();
		let mut captions = Captions::new(catalog.clone(), Codec::H264);
		// A frame every 25 ms and a keyframe every 100 ms; captions at 0 and 25 ms, then none
		// through two keyframes until 300 ms.
		let pairs = [
			(0, [0x94, 0x20]),
			(25, [0xc8, 0x49]),
			(300, [0x94, 0x2f]),
			(325, [0x94, 0x2c]),
		];
		for ms in (0..400).step_by(25) {
			let triples = pairs
				.iter()
				.filter(|(at, _)| *at == ms)
				.map(|(_, pair)| triple(*pair))
				.collect();
			captions.push(at(ms), Some(at(ms)), ms % 100 == 0, triples).unwrap();
		}
		captions.end().unwrap();

		let snapshot = catalog.snapshot();
		let name = snapshot.text.renditions.keys().next().unwrap();
		let track = consumer
			.track(name)
			.unwrap()
			.subscribe(moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]))
			.await
			.unwrap();
		let mut reader = crate::container::Consumer::new(track, Wire::legacy(crate::container::Kind::Data));
		let mut reads = Vec::new();
		while let Some(read) = reader.read().await.unwrap() {
			reads.push(match read {
				crate::container::Read::Frame { frame, .. } => frame.payload.to_vec(),
				crate::container::Read::Gap { .. } => panic!("a gap after {reads:?}"),
				crate::container::Read::End { .. } => continue,
			});
		}
		assert_eq!(reads, pairs.map(|(_, pair)| pair.to_vec()));
	}

	/// A rendition that ends hands its channel to the next rendition carrying it, and one that is
	/// aborted does too.
	#[tokio::test(start_paused = true)]
	async fn ended_or_aborted_publisher_hands_off() {
		for abort in [false, true] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let _reserved = catalog.reserve();
			let mut first = Captions::new(catalog.clone(), Codec::H264);
			let mut second = Captions::new(catalog.clone(), Codec::H264);
			first
				.push(at(0), Some(at(0)), true, vec![triple([0x94, 0x20])])
				.unwrap();
			first.flush().unwrap();
			second
				.push(at(0), Some(at(0)), true, vec![triple([0x94, 0x20])])
				.unwrap();
			second.flush().unwrap();
			assert!(!second.owns(0), "abort {abort}");
			match abort {
				true => first.abort(moq_net::Error::Dropped),
				false => first.end().unwrap(),
			}
			second
				.push(at(33), Some(at(33)), false, vec![triple([0xc8, 0x49])])
				.unwrap();
			second.flush().unwrap();
			assert!(second.owns(0), "abort {abort}");
		}
	}
}
