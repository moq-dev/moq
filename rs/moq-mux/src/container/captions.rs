//! Publish the CEA-608 captions a video track carries in its SEI as `cea608` text tracks.
//!
//! The SEI stays in the video. Each channel (`CC1` to `CC4`) gets its own track, opened when it
//! first carries caption data, whose frames hold that channel's raw byte pairs at the presentation
//! time of the access unit carrying them. Access units arrive in decode order, so each waits
//! until no later one can present before it. When the SPS declares its reorder depth (H.264
//! `max_num_reorder_frames`, HEVC `sps_max_num_reorder_pics`), that is until more than that many
//! are held, as a decoder outputs pictures. Otherwise it is until as many access units have followed
//! it as the source has ever reordered across and, when the source gives decode times, until its
//! presentation time, plus the most any decode time has led its presentation time, passes the
//! latest decode time. Groups cut at the video's keyframes in presentation order, each starting at its first pair.
//!
//! A broadcast carries one track per channel, whichever of its video renditions carry it: the
//! first to carry a channel publishes it, and when that rendition's captions end or are dropped
//! (an HLS variant evicted, say), the next rendition carrying the channel takes over on the same
//! track, so a player keeps the track it selected. The last rendition to end ends it. A source taking a channel
//! over resumes from what it still holds, so pairs between the departed owner's last caption and
//! the newcomer's next one are lost; the hand-off marks a discontinuity, so a reader resets its
//! decoder there.
//!
//! Captions are optional to a broadcast, so nothing here fails the video: an access unit
//! presenting before captions already written is skipped, and a caption track that refuses a
//! write stops this source's captions and ends unfinished.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::catalog::hang::{CatalogExt, Wire};
use crate::codec::cea608::{Access, Bound, Codec, Demux, Triple};

/// The most access units held for reordering, whatever the decode times say, so a source whose
/// decode times never pass its presentation times can't grow the queue without bound. H.264 and
/// H.265 reorder at most 16 pictures.
const MAX_HELD: usize = 32;

/// How many access units a source declaring no depth is assumed to reorder across before it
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
type Open = Box<dyn Fn(usize, moq_net::Timestamp) -> crate::Result<Track> + Send + Sync>;

/// Which caption source publishes each channel of one broadcast, and the channel's track, shared by
/// every clone of its catalog producer. A channel keeps its track when another source takes it
/// over, so a player reading it keeps reading the same track.
#[derive(Clone, Default)]
pub(crate) struct Owners(Arc<Mutex<Elected>>);

#[derive(Default)]
struct Elected {
	next: u64,
	/// Sources that have not ended, failed, or been dropped.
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

/// How a source stops publishing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Leave {
	/// Its input ended, its video presenting until here when known: the last source to leave ends
	/// each track there, since a caption carries no duration.
	End(Option<moq_net::Timestamp>),
	/// It was dropped: the last source to leave drops each track unfinished, as an importer drops
	/// its other tracks.
	Drop,
	/// A caption track refused a write: every track it writes ends unfinished, since another source
	/// can't continue a track left mid-group.
	Fail,
}

/// The caption tracks of one video track.
pub(crate) struct Captions {
	open: Open,
	owners: Owners,
	id: u64,
	codec: Codec,
	state: State,
}

/// Whether a source still publishes.
enum State {
	Live(Live),
	/// It ended, failed, or was dropped, and gave up its channels.
	Left,
}

/// A publishing source's reorder and routing state.
#[derive(Default)]
struct Live {
	demux: Demux,
	/// Latest SPS or record, and the bound safe for the sequence still in flight.
	declared: Bound,
	active: Bound,
	/// Access units in presentation order.
	held: VecDeque<Unit>,
	/// The deepest reordering seen on a source declaring no depth: the most access units by
	/// which one decodes after another it presents before.
	reorder: u64,
	/// The most any decode time led its presentation time, in microseconds, as signed composition
	/// offsets give: a later access unit presents no earlier than the latest decode time less this.
	lag: u128,
	/// How many access units arrived.
	count: u64,
	/// The presentation time and place in decode order of the latest access unit released.
	released: Option<(moq_net::Timestamp, u64)>,
}

fn micros(timestamp: moq_net::Timestamp) -> Option<u128> {
	timestamp.as_micros().ok()
}

impl Captions {
	/// The captions of a video track publishing under `catalog`, whose NAL units are `codec`'s.
	pub fn new<E: CatalogExt>(catalog: crate::catalog::Producer<E>, codec: Codec) -> Self {
		let broadcast = catalog.broadcast();
		let owners = catalog.caption_owners();
		let open = move |channel: usize, start: moq_net::Timestamp| open(&broadcast, &catalog, channel, start);
		Self {
			open: Box::new(open),
			id: owners.join(),
			owners,
			codec,
			state: State::Live(Live {
				reorder: REORDER,
				..Default::default()
			}),
		}
	}

	/// Replace the declaration with the latest decoder configuration record.
	pub fn declare(&mut self, reorder: Option<u8>) {
		if let State::Live(live) = &mut self.state {
			live.declared = reorder.into();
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
	) {
		if matches!(self.state, State::Left) {
			return;
		}
		let mut access = Access::default();
		crate::codec::cea608::access_unit(payload, length_size, self.codec, &mut access);
		self.push(pts, decode, keyframe, access)
	}

	/// Take an access unit's captions, at its presentation time on the catalog clock and its
	/// decode time, when the source gives one. A keyframe starts a group on every caption track.
	/// One that presents before an access unit already written is dropped.
	pub fn push(
		&mut self,
		pts: moq_net::Timestamp,
		decode: Option<moq_net::Timestamp>,
		keyframe: bool,
		access: Access,
	) {
		let State::Live(live) = &mut self.state else { return };
		let Access { triples, reorder, idr } = access;
		if let Some(bound) = reorder {
			live.declared = bound;
		}
		// An SPS may precede the IDR. Relax immediately, but don't drain the previous
		// sequence early on a narrower declaration. An open-GOP keyframe isn't an IDR.
		live.active = if idr || live.count == 0 {
			live.declared
		} else {
			live.active.max(live.declared)
		};
		let index = live.count;
		live.count += 1;
		let at = live.held.partition_point(|unit| unit.pts <= pts);
		// How far in decode order this access unit follows the earliest held one it presents before.
		let mut depth = live.held.range(at..).map(|unit| index - unit.index).max().unwrap_or(0);
		let decode = decode.and_then(|decode| micros(decode).zip(micros(pts)));
		if let Some((decode, pts)) = decode {
			live.lag = live.lag.max(decode.saturating_sub(pts));
		}
		if let Some((released, released_index)) = live.released
			&& pts < released
		{
			depth = depth.max(index - released_index);
			live.reorder = live.reorder.max(depth).min(MAX_HELD as u64);
			if !triples.is_empty() {
				tracing::warn!(
					?pts,
					?released,
					reorder = live.reorder,
					lag_us = live.lag,
					"a caption access unit presents before one already written; dropping its captions"
				);
			}
			return;
		}
		live.held.insert(
			at,
			Unit {
				pts,
				index,
				keyframe,
				triples,
			},
		);
		let result = match (live.active, decode) {
			// A decoder outputs the earliest picture once more than the declared depth wait.
			(Bound::Frames(declared), _) => {
				let declared = usize::from(declared);
				let held = live.held.len();
				let mut ready = held.saturating_sub(declared);
				self.release(|_| {
					let go = ready > 0;
					ready = ready.saturating_sub(1);
					go
				})
			}
			// No later access unit presents before one followed by as many as the deepest reordering.
			// With decode times, it must also present no later than the latest decode time less the
			// lag, which every later access unit presents at or after. Each rule alone loses a caption:
			// the count before it has seen a stream's full reordering, the lag before it has seen a
			// signed composition offset (a zero-offset B-frame early in the first pyramid).
			(Bound::Unbounded, decode) => {
				live.reorder = live.reorder.max(depth).min(MAX_HELD as u64);
				let (reorder, lag) = (live.reorder, live.lag);
				let decode = decode.map(|(decode, _)| decode);
				self.release(|unit| {
					index - unit.index >= reorder
						&& decode.is_none_or(|decode| micros(unit.pts).is_none_or(|pts| pts + lag <= decode))
				})
			}
		};
		self.check(result);
	}

	/// Stop publishing after a caption track refused a write, leaving the video untouched.
	fn check(&mut self, result: crate::Result<()>) {
		if let Err(err) = result {
			tracing::warn!(%err, "a caption track failed; dropping this source's captions");
			self.leave(Leave::Fail);
		}
	}

	/// Write the earliest held access units while `ready` says so, or while more than [`MAX_HELD`]
	/// are held.
	fn release(&mut self, mut ready: impl FnMut(&Unit) -> bool) -> crate::Result<()> {
		loop {
			let State::Live(live) = &mut self.state else {
				return Ok(());
			};
			let Some(unit) = live.held.front() else { return Ok(()) };
			if !ready(unit) && live.held.len() <= MAX_HELD {
				return Ok(());
			}
			let unit = live.held.pop_front().expect("a held unit");
			live.released = Some((unit.pts, unit.index));
			if unit.keyframe {
				self.cut(Some(unit.pts))?;
			}
			self.write(unit)?;
		}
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
				// The caption outlasts its group, so the keyframe is no end of the track.
				channel.track.cut_group(end)?;
			}
		}
		Ok(())
	}

	fn write(&mut self, unit: Unit) -> crate::Result<()> {
		let State::Live(live) = &mut self.state else {
			return Ok(());
		};
		if unit.triples.is_empty() {
			return Ok(());
		}
		let mut payloads: [Vec<u8>; 4] = Default::default();
		for triple in unit.triples {
			if let Some(channel) = live.demux.route(triple) {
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
				None => {
					*slot = Some(Channel {
						state: Writer::Free,
						track: (self.open)(index, unit.pts)?,
						written: None,
					})
				}
			}
			let channel = slot.as_mut().expect("an open track");
			// A new group starts past every earlier one, which a source taking the channel over may
			// not have reached yet: it takes the channel only once it writes.
			let keyframe = channel.track.needs_keyframe();
			let behind = channel
				.written
				.is_some_and(|written| unit.pts < written || (keyframe && unit.pts == written));
			// Nor below where the departed owner's groups reached: its cut's end, or the start of the
			// newest group, such as a hand-off's marker.
			let taking = !channel.written_by(self.id);
			let below = |edge: Option<moq_net::Timestamp>| edge.is_some_and(|edge| unit.pts < edge);
			if behind || taking && (below(channel.track.live_edge()) || below(channel.track.newest_start())) {
				continue;
			}
			channel.track.write(crate::container::Frame {
				timestamp: unit.pts,
				decode: None,
				duration: None,
				keyframe,
				payload: payload.into(),
			})?;
			channel.state = Writer::Source(self.id);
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
	/// same track, unless this source failed. The last source to leave ends or drops each track.
	fn leave(&mut self, how: Leave) -> Vec<crate::catalog::Kept> {
		if matches!(self.state, State::Left) {
			return Vec::new();
		}
		let mut kept = Vec::new();
		let mut elected = self.owners.lock();
		let last = elected.live == 1;
		if last {
			// No source can take over after this one. Taking every channel out of the
			// shared election state lets each track release its catalog name before its
			// transport producer is dropped, even when this source never wrote it.
			let channels = std::mem::take(&mut elected.channels);
			for channel in channels.into_iter().flatten() {
				let mut track = channel.track;
				let result = match (channel.state, how) {
					(_, Leave::End(end)) => {
						if let Some(end) = end {
							track.ends(end);
						}
						track.end()
					}
					(_, Leave::Drop | Leave::Fail) => Ok(()),
				};
				if let Err(err) = result {
					tracing::warn!(%err, "a caption track failed to close; dropping it");
				}
				if let Some(hold) = track.take_hold() {
					kept.extend(hold.kept);
				}
			}
		} else {
			for slot in elected.channels.iter_mut() {
				let Some(channel) = slot else { continue };
				let owned = channel.written_by(self.id);
				let result = match (channel.state, how) {
					// Another source can't continue a track left mid-group, so it ends unfinished here.
					(_, Leave::Fail) if owned => {
						slot.take();
						Ok(())
					}
					// The next owner's pairs need not follow on from these, so a reader resets its decoder.
					(_, _) => {
						let result = match owned {
							true => channel.track.discontinuity(),
							false => Ok(()),
						};
						if owned {
							channel.state = Writer::Free;
						}
						result
					}
				};
				if let Err(err) = result {
					tracing::warn!(%err, "a caption track failed to close; dropping it");
					slot.take();
				}
			}
		}
		elected.live -= 1;
		drop(elected);
		self.state = State::Left;
		kept
	}

	/// Mark a discontinuity on every caption track this source writes, so a reader resets its
	/// decoder.
	fn mark(&mut self) -> crate::Result<()> {
		let mut elected = self.owners.lock();
		for channel in elected.channels.iter_mut().flatten() {
			if channel.written_by(self.id) {
				channel.track.discontinuity()?;
			}
		}
		Ok(())
	}

	/// Write everything held and mark a discontinuity on every caption track this source writes,
	/// for a source that lost what came between: the 608 state from before does not carry over.
	pub fn rejoin(&mut self) {
		let result = self.flush().and_then(|()| self.mark());
		if let State::Live(live) = &mut self.state {
			live.demux.reset();
		}
		self.check(result);
	}

	/// Write everything held and mark a new timeline on every caption track this source writes.
	/// The 608 state of the old timeline does not carry over.
	pub fn discontinuity(&mut self) {
		let result = self.flush().and_then(|()| self.mark());
		if let State::Live(live) = &mut self.state {
			live.released = None;
			live.demux.reset();
		}
		self.check(result);
	}

	/// Write everything held and stop publishing. Another rendition carrying a channel takes it
	/// over; the last to end ends the tracks at `end`, its video's when known, and they stay servable
	/// until every source is dropped.
	pub fn end(&mut self, end: Option<moq_net::Timestamp>) -> Vec<crate::catalog::Kept> {
		let result = self.flush();
		self.check(result);
		self.leave(Leave::End(end))
	}
}

impl Drop for Captions {
	/// Another rendition carrying a channel takes it over; the last to leave drops the tracks
	/// unfinished.
	fn drop(&mut self) {
		let _ = self.leave(Leave::Drop);
		let mut elected = self.owners.lock();
		elected.handles -= 1;
		// The tracks hold the catalog that holds these owners, so the last source lets them go.
		if elected.handles == 0 {
			elected.channels = Default::default();
		}
	}
}

/// Publish the track for `channel` (0 to 3 for `CC1` to `CC4`), starting at `start`.
fn open<E: CatalogExt>(
	broadcast: &moq_net::broadcast::Producer,
	catalog: &crate::catalog::Producer<E>,
	channel: usize,
	start: moq_net::Timestamp,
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
	let mut track = catalog.text(track, wire, None)?;
	track.starting(start);
	track.set(config)?;
	Ok(track)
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

/// How many frames the one video rendition in `snapshot` carries.
#[cfg(test)]
pub(crate) async fn count_video_frames<E: CatalogExt>(
	consumer: &moq_net::broadcast::Consumer,
	snapshot: &crate::catalog::hang::Catalog<E>,
) -> usize {
	let [(name, config)] = snapshot.video.renditions.iter().collect::<Vec<_>>()[..] else {
		panic!("one video rendition");
	};
	let track = consumer
		.track(name)
		.unwrap()
		.subscribe(crate::container::test_util::within(std::time::Duration::from_secs(30)))
		.await
		.unwrap();
	let wire = Wire::new(&config.container, crate::container::Kind::Video).unwrap();
	let mut reader = crate::container::Consumer::new(track, wire);
	let mut frames = 0;
	while reader.read_frame().await.unwrap().is_some() {
		frames += 1;
	}
	frames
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

	/// An access unit carrying `pairs` on field 1.
	fn au(pairs: &[[u8; 2]]) -> Access {
		Access {
			triples: pairs.iter().map(|&pair| triple(pair)).collect(),
			..Default::default()
		}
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
			high.push(at(ms), Some(at(ms)), keyframe, au(&[pair]));
			low.push(at(ms), Some(at(ms)), keyframe, au(&[pair]));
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
		low.push(at(66), Some(at(66)), true, au(&[[0x94, 0x2f]]));
		let _hold = low.end(None);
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

	/// A demuxer that never wrote a shared channel may still be the last one to finish. It must
	/// close every channel then, keeping an unknown-end caption only through the returned hold and
	/// releasing a caption whose source supplied an end without waiting for the other demuxer.
	#[tokio::test(start_paused = true)]
	async fn a_nonwriting_last_source_finishes_shared_captions() {
		for end in [None, Some(at(100))] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let _reserved = catalog.reserve();
			let mut writer = Captions::new(catalog.clone(), Codec::H264);
			let mut nonwriter = Captions::new(catalog.clone(), Codec::H264);
			writer.push(at(0), Some(at(0)), true, au(&[[0x94, 0x20]]));
			writer.flush().unwrap();
			let name = catalog.snapshot().text.renditions.keys().next().unwrap().clone();

			// The writer leaves first. The channel remains available to the non-writer, but no
			// extra source can pin it after the non-writer is the last live source.
			assert!(writer.end(None).is_empty());
			let kept = nonwriter.end(end);
			match end {
				None => {
					assert_eq!(kept.len(), 1);
					assert!(catalog.snapshot().text.renditions.contains_key(&name));
					assert!(
						broadcast
							.create_track(name.as_str(), moq_net::track::Info::default())
							.is_none()
					);
					drop(kept);
					assert!(catalog.snapshot().text.renditions.is_empty());
					assert!(
						broadcast
							.create_track(name.as_str(), moq_net::track::Info::default())
							.is_some()
					);
				}
				Some(_) => {
					assert!(kept.is_empty());
					assert!(catalog.snapshot().text.renditions.contains_key(&name));
				}
			}
		}
	}

	/// A keyframe after the last caption closes its group, but only the source knows how long the
	/// caption stays up.
	#[tokio::test(start_paused = true)]
	async fn a_keyframe_is_no_end_of_the_track() {
		for end in [None, Some(30_000)] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let _reserved = catalog.reserve();
			let mut captions = Captions::new(catalog.clone(), Codec::H264);
			captions.push(at(12_000), Some(at(12_000)), true, au(&[[0x94, 0x20]]));
			captions.push(at(13_000), Some(at(13_000)), true, Access::default());
			captions.end(end.map(at));
			// Its tracks leave with the source, unless the catalog kept them.
			drop(captions);
			let listed: Vec<_> = (catalog.snapshot().text.renditions.values())
				.map(|config| config.end)
				.collect();
			assert_eq!(listed, end.map(Some).into_iter().collect::<Vec<_>>());
		}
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
			captions.push(
				at(ms),
				Some(at(ms)),
				ms % 100 == 0,
				Access {
					triples,
					..Default::default()
				},
			);
		}
		let _hold = captions.end(None);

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
	/// dropped does too.
	#[tokio::test(start_paused = true)]
	async fn ended_or_dropped_publisher_hands_off() {
		for dropped in [false, true] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let _reserved = catalog.reserve();
			let mut first = Captions::new(catalog.clone(), Codec::H264);
			let mut second = Captions::new(catalog.clone(), Codec::H264);
			first.push(at(0), Some(at(0)), true, au(&[[0x94, 0x20]]));
			first.flush().unwrap();
			second.push(at(0), Some(at(0)), true, au(&[[0x94, 0x20]]));
			second.flush().unwrap();
			assert!(!second.owns(0), "dropped {dropped}");
			if dropped {
				drop(first);
			} else {
				let _ = first.end(None);
			}
			second.push(at(33), Some(at(33)), false, au(&[[0xc8, 0x49]]));
			second.flush().unwrap();
			assert!(second.owns(0), "dropped {dropped}");
		}
	}

	/// A source behind the channel's latest caption doesn't take it over, so it can't hold the
	/// channel from a source that is up to date.
	#[tokio::test(start_paused = true)]
	async fn a_lagging_source_takes_a_channel_only_once_it_writes() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let _reserved = catalog.reserve();
		let mut first = Captions::new(catalog.clone(), Codec::H264);
		let mut lagging = Captions::new(catalog.clone(), Codec::H264);
		let mut current = Captions::new(catalog.clone(), Codec::H264);
		first.push(at(100), Some(at(100)), true, au(&[[0x94, 0x20]]));
		first.flush().unwrap();
		drop(first);
		// Its caption at 50 ms is behind the 100 ms already written.
		lagging.push(at(50), Some(at(50)), true, au(&[[0x94, 0x20]]));
		lagging.flush().unwrap();
		assert!(!lagging.owns(0));
		current.push(at(133), Some(at(133)), true, au(&[[0x94, 0x20]]));
		current.flush().unwrap();
		assert!(current.owns(0));
	}

	/// With signed composition offsets a B-frame decodes after its presentation time (a B-pyramid
	/// I0 P8 B4 B2 B1 decoded at 0 to 4), so it waits on the lag as well as the decode time. In the
	/// first pyramid, B2 releases on its decode time before B1 shows the lag, so it also waits for
	/// as many access units as the stream has reordered across, and no caption is dropped.
	#[tokio::test(start_paused = true)]
	async fn negative_composition_offsets_keep_every_caption() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let _reserved = catalog.reserve();
		let mut captions = Captions::new(catalog.clone(), Codec::H264);
		// Each pyramid is 8 frames of 10 ms, its own presentation order 0, 8, 4, 2, 1, 3, 6, 5, 7.
		let order = [0, 8, 4, 2, 1, 3, 6, 5, 7];
		let mut written = Vec::new();
		for gop in 0..3u64 {
			for (step, frame) in order.iter().enumerate() {
				if gop > 0 && *frame == 0 {
					continue;
				}
				let pts = (gop * 8 + frame) * 10;
				let decode = (gop * 8 + step as u64) * 10;
				let keyframe = *frame == 0 || *frame == 8;
				let pair = match pts {
					0 => [0x94, 0x20],
					_ => [0xc1, (pts / 10) as u8 | 0x80],
				};
				captions.push(at(pts), Some(at(decode)), keyframe, au(&[pair]));
				written.push(pts);
			}
		}
		let _hold = captions.end(None);
		let snapshot = catalog.snapshot();
		let tracks = read_cea608(&consumer, &snapshot.text).await;
		let got: Vec<u64> = tracks["CC1"].iter().map(|(at, _)| *at / 1000).collect();
		let mut want = written;
		want.sort();
		let origin = got[0];
		assert_eq!(got.iter().map(|at| at - origin).collect::<Vec<_>>(), want);
	}

	/// A loss and a hand-off each read as a declared end, so a reader resets its 608 decoder
	/// rather than carry state the lost or departed source's pairs built.
	#[tokio::test(start_paused = true)]
	async fn a_loss_and_a_hand_off_reset_the_reader() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let _reserved = catalog.reserve();
		let mut first = Captions::new(catalog.clone(), Codec::H264);
		first.declare(Some(0));
		let mut second = Captions::new(catalog.clone(), Codec::H264);
		second.declare(Some(0));
		first.push(at(0), None, true, au(&[[0x94, 0x20]]));
		first.rejoin();
		first.push(at(100), None, true, au(&[[0x94, 0x20]]));
		second.push(at(100), None, true, au(&[[0x94, 0x20]]));
		drop(first);
		second.push(at(200), None, true, au(&[[0x94, 0x2f]]));
		let _hold = second.end(None);

		let name = catalog.snapshot().text.renditions.keys().next().unwrap().clone();
		let track = consumer
			.track(&name)
			.unwrap()
			.subscribe(moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]))
			.await
			.unwrap();
		let mut reader = crate::container::Consumer::new(track, Wire::legacy(crate::container::Kind::Data));
		let mut reads = Vec::new();
		while let Some(read) = reader.read().await.unwrap() {
			reads.push(match read {
				crate::container::Read::Frame { frame, .. } => format!("{:?}", frame.timestamp.as_millis().unwrap()),
				crate::container::Read::Gap { .. } => "gap".to_string(),
				crate::container::Read::End { .. } => "end".to_string(),
			});
		}
		assert_eq!(reads, ["0", "end", "100", "end", "200"]);
	}

	/// A source taking a channel over waits until it passes where the departed owner's groups
	/// reached (a silent keyframe's cut, then the hand-off's marker) rather than write below them.
	#[tokio::test(start_paused = true)]
	async fn a_takeover_waits_past_the_departed_owners_reach() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let _reserved = catalog.reserve();
		let mut first = Captions::new(catalog.clone(), Codec::H264);
		first.declare(Some(0));
		let mut second = Captions::new(catalog.clone(), Codec::H264);
		second.declare(Some(0));
		first.push(at(1800), None, true, au(&[[0x94, 0x20]]));
		first.push(at(2000), None, true, au(&[]));
		drop(first);
		second.push(at(1900), None, true, au(&[[0x94, 0x20]]));
		assert!(!second.owns(0), "below the reach");
		second.push(at(2100), None, true, au(&[[0x94, 0x2f]]));
		assert!(second.owns(0));
		assert!(matches!(second.state, State::Live(_)), "the source kept publishing");
	}

	/// A lost segment's marker and then a hand-off's marker sit past the live edge, so a source
	/// taking the channel over with a caption exactly on that edge skips it rather than write a
	/// rewind and stop.
	#[tokio::test(start_paused = true)]
	async fn a_takeover_on_the_edge_after_a_loss_waits_past_both_markers() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let _reserved = catalog.reserve();
		let mut first = Captions::new(catalog.clone(), Codec::H264);
		first.declare(Some(0));
		let mut second = Captions::new(catalog.clone(), Codec::H264);
		second.declare(Some(0));
		first.push(at(1800), None, true, au(&[[0x94, 0x20]]));
		// A silent keyframe closes the group at 2.0 s, then a lost segment marks a discontinuity there.
		first.push(at(2000), None, true, au(&[]));
		first.rejoin();
		drop(first);
		let edge = {
			let elected = second.owners.lock();
			let track = &elected.channels[0].as_ref().unwrap().track;
			assert!(
				track.newest_start() > track.live_edge(),
				"the hand-off's marker passed the edge"
			);
			track.live_edge().unwrap()
		};
		assert_eq!(edge, at(2000));
		second.push(edge, None, true, au(&[[0x94, 0x20]]));
		assert!(!second.owns(0), "on the edge, below the markers");
		assert!(matches!(second.state, State::Live(_)), "the source kept publishing");
		second.push(at(2100), None, true, au(&[[0x94, 0x2f]]));
		assert!(second.owns(0));
	}

	#[tokio::test(start_paused = true)]
	async fn field_switch_keeps_late_captions() {
		for inline in [false, true] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let _reserved = catalog.reserve();
			let mut captions = Captions::new(catalog.clone(), Codec::H264);
			captions.declare(Some(0));
			captions.push(at(0), None, true, au(&[[0x94, 0x20]]));
			let mut next = au(&[[0xc1, 0xc2]]);
			if inline {
				crate::codec::cea608::nal(crate::codec::h264::fixtures::SPS_FIELD, Codec::H264, &mut next);
			} else {
				captions.declare(None);
			}
			captions.push(at(80), None, false, next);
			captions.push(at(40), None, false, au(&[[0xc3, 0xc4]]));
			let _hold = captions.end(None);
			let tracks = relative(read_cea608(&consumer, &catalog.snapshot().text).await);
			assert_eq!(
				tracks["CC1"].iter().map(|(at, _)| *at).collect::<Vec<_>>(),
				[0, 40000, 80000]
			);
		}
	}

	#[tokio::test(start_paused = true)]
	async fn narrower_bound_waits_for_idr() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let _reserved = catalog.reserve();
		let mut captions = Captions::new(catalog, Codec::H264);
		captions.declare(Some(2));
		captions.push(at(80), None, false, au(&[]));
		captions.declare(Some(0));
		captions.push(at(120), None, true, au(&[[0x94, 0x20]]));
		assert!(!captions.owns(0));
		captions.push(at(40), None, false, au(&[]));
		assert!(!captions.owns(0));
		let mut scanner = crate::codec::cea608::Scanner::new(1, Codec::H264);
		scanner.push(&[2, 0x65, 0x88]);
		captions.push(at(160), None, true, scanner.finish());
		assert!(captions.owns(0));
	}

	/// A declared reorder depth (3 for an 8-frame B-pyramid) releases each access unit as a decoder
	/// outputs it, so not even the first pyramid loses a caption, whatever the decode times say.
	#[tokio::test(start_paused = true)]
	async fn a_declared_reorder_depth_keeps_every_caption() {
		for decoded in [false, true] {
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let _reserved = catalog.reserve();
			let mut captions = Captions::new(catalog.clone(), Codec::H264);
			captions.declare(Some(3));
			let order = [0, 8, 4, 2, 1, 3, 6, 5, 7];
			let mut want = Vec::new();
			for gop in 0..2u64 {
				for (step, frame) in order.iter().enumerate() {
					if gop > 0 && *frame == 0 {
						continue;
					}
					let pts = (gop * 8 + frame) * 10;
					let decode = decoded.then(|| at((gop * 8 + step as u64) * 10));
					let pair = match pts {
						0 => [0x94, 0x20],
						_ => [0xc1, (pts / 10) as u8 | 0x80],
					};
					captions.push(at(pts), decode, *frame % 8 == 0, au(&[pair]));
					want.push(pts);
				}
			}
			let _hold = captions.end(None);
			want.sort();
			let tracks = relative(read_cea608(&consumer, &catalog.snapshot().text).await);
			let got: Vec<u64> = tracks["CC1"].iter().map(|(at, _)| *at / 1000).collect();
			assert_eq!(got, want, "decoded {decoded}");
		}
	}

	/// A keyframe that presents before an access unit already written can't cut a group below its
	/// own frames: it is dropped, and the captions keep flowing.
	#[tokio::test(start_paused = true)]
	async fn a_straggling_keyframe_is_dropped() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let _reserved = catalog.reserve();
		let mut captions = Captions::new(catalog.clone(), Codec::H264);
		captions.push(at(0), None, true, au(&[[0x94, 0x20]]));
		captions.push(at(40), None, false, au(&[[0xc1, 0xc2]]));
		captions.push(at(80), None, false, au(&[[0xc3, 0xc4]]));
		captions.push(at(120), None, false, au(&[[0xc5, 0xc6]]));
		// Reordered past the starting depth of 2: 0 and 40 ms are written by now.
		captions.push(at(20), None, true, au(&[[0xc7, 0xc8]]));
		captions.push(at(160), None, true, au(&[[0xc9, 0xca]]));
		let _hold = captions.end(None);
		let snapshot = catalog.snapshot();
		let tracks = relative(read_cea608(&consumer, &snapshot.text).await);
		let got: Vec<u64> = tracks["CC1"].iter().map(|(at, _)| *at / 1000).collect();
		assert_eq!(got, [0, 40, 80, 120, 160]);
	}

	/// A caption track that refuses a write stops only this source's captions: the track ends
	/// unfinished, and another source carrying the channel publishes it on a new track.
	#[tokio::test(start_paused = true)]
	async fn a_failed_track_ends_with_an_error() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let _reserved = catalog.reserve();
		let mut broken = Captions::new(catalog.clone(), Codec::H264);
		let mut other = Captions::new(catalog.clone(), Codec::H264);
		broken.push(at(0), Some(at(0)), true, au(&[[0x94, 0x20]]));
		broken.flush().unwrap();
		let name = catalog.snapshot().text.renditions.keys().next().unwrap().clone();
		let track = consumer
			.track(&name)
			.unwrap()
			.subscribe(crate::container::test_util::within(std::time::Duration::from_secs(30)))
			.await
			.unwrap();
		broken.owners.lock().channels[0].as_mut().unwrap().track.fail();

		// The first write after the failure comes once the starting reorder depth has followed it.
		for ms in [33, 66, 99] {
			broken.push(at(ms), Some(at(ms)), false, au(&[[0xc8, 0x49]]));
		}
		assert!(matches!(broken.state, State::Left));
		assert!(broken.owners.lock().channels[0].is_none());
		let mut reader = crate::container::Consumer::new(track, Wire::legacy(crate::container::Kind::Data));
		let ended = loop {
			match reader.read_frame().await {
				Ok(Some(_)) => continue,
				ended => break ended,
			}
		};
		assert!(ended.is_err(), "the failed track ends unfinished: {ended:?}");

		other.push(at(132), Some(at(132)), true, au(&[[0x94, 0x20]]));
		other.flush().unwrap();
		assert!(other.owns(0));
		let renditions = catalog.snapshot().text.renditions;
		assert_eq!(renditions.len(), 1);
		assert_ne!(renditions.keys().next().unwrap(), &name);
	}
}
