//! One rendition's segments, as a `Producer`/[`Consumer`] pair.
//!
//! Each rendition numbers its media groups into segments on the broadcast's grid (see the `grid`
//! module): segment `n` holds the groups placed in slot `n`. The rendition's media watcher appends
//! a row once a later segment starts. Two things read the window:
//!
//! * the HTTP serve path, synchronously, to render a media playlist and resolve a segment's
//!   groups (nothing here touches media bytes on that path); and
//! * a [`Consumer`] cursor, for a recorder that wants every segment *with its media*, in
//!   order, exactly once. `next()` waits for the next row, fetches and transmuxes its groups
//!   (via [`Rendition`]), and yields the CMAF bytes.
//!
//! A segment is addressed by its track's tag and its number (the `seg/{tag}.{segment}.m4s`
//! URI); the number alone is its `EXT-X-MEDIA-SEQUENCE` on the playlist. Each
//! rendition numbers its own segments, so a number means the same on every edge and reload of
//! that rendition, but nothing across renditions: players match renditions by timestamp.

use kio::clock::{Instant, Wall};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Poll, ready};
use std::time::Duration;

use bytes::Bytes;

use super::Rendition;
use super::rendition::{Cutting, Fetch, LoadInit};
use crate::Result;

/// A segment as its URL names it: `seg/[{generation}.]{tag}.{sequence}.m4s`.
/// Parsed by [`Route::parse`](super::Route::parse) and answered by [`Rendition::segment`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Id {
	/// The publisher run the URL names, if the broadcaster carries one.
	pub generation: Option<String>,
	/// A short hash of the track numbering the segment, its interval, and its config.
	pub tag: String,
	/// Where the segment sits in that numbering.
	pub at: At,
}

/// Where a segment sits in its track's numbering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
	/// The segment's number, as HLS playlists address it.
	Sequence(u64),
}

impl Id {
	/// Parse a segment file name without its `.m4s` extension.
	pub(crate) fn parse(stem: &str) -> Option<Self> {
		let (generation, tag, at) = match stem.split('.').collect::<Vec<_>>().as_slice() {
			[tag, at] => (None, tag.to_string(), *at),
			[generation, tag, at] => (Some(generation.to_string()), tag.to_string(), *at),
			_ => return None,
		};
		let at = At::Sequence(at.parse().ok()?);
		Some(Self { generation, tag, at })
	}
}

/// Parse a part file name without its `.m4s` extension.
pub(crate) fn parse_part(stem: &str) -> Option<(Id, usize)> {
	let mut fields = stem.split('.').collect::<Vec<_>>();
	let part = fields.pop()?.parse().ok()?;
	let id = Id::parse(&fields.join("."))?;
	Some((id, part))
}

/// The producing side of a rendition's segment window.
///
/// The media watcher appends bursts of rows via [`push_all`](Self::push_all) and marks the stream
/// [`end`](Self::end)ed. Cheap to share behind an `Arc`; the window state lives in a
/// [`kio::Producer`] so a [`Consumer`] can await changes without a separate signal.
pub(crate) struct Producer {
	state: kio::Producer<State>,
}

#[cfg_attr(test, derive(Clone))]
struct State {
	/// Rows within the window, oldest first. Every row is a complete segment.
	rows: VecDeque<Row>,
	/// The longest playlist that listed each of `rows`, in step with it.
	listed: VecDeque<Duration>,
	/// Media that left the playlist, still served until players holding an older one are done with
	/// it (RFC 8216 6.2.2). At most [`MAX_SEGMENTS`], oldest first.
	grace: VecDeque<Grace>,
	/// When the replacement's playlist, which went on listing `rows`, dropped the last of them.
	removed: Option<Instant>,
	/// Media that left the playlist but still fits the recording window, by append position.
	retained: VecDeque<(u64, Row)>,
	/// Media count and duration across both queues. Gaps spend neither budget.
	media_count: usize,
	media_duration: Duration,
	/// A cursor before this position missed media, even if only gaps remain in the playlist.
	lost_before: u64,
	/// The first listed segment, or the segment that would follow an empty trimmed window.
	sequence: u64,
	/// The newest discontinuity seen, retained when the playlist window becomes empty.
	discontinuity: u64,
	/// Whether rows still arrive, and if not, why.
	phase: Phase,
	/// Bumped whenever the window is cleared, so a cursor can tell its position is stale.
	resets: u64,
	/// The `resets` for which the media watcher last read up to the live edge, `None` until it
	/// first does: its rows are only the backlog's oldest until then.
	caught_up: Option<u64>,
	/// Total rows appended, so a cursor can detect eviction even before its first read.
	produced: u64,
	/// The segment still collecting groups, when its parts may be served before it is listed.
	open: Option<Open>,
	/// A row was dropped only because its media would [expire](Expiry), so the playlist lists less
	/// than its window.
	shortened: bool,
	/// The segment the last playlist served opened at, which no later one opens before.
	front: Option<u64>,
	/// A row left the playlist since the window was last cleared.
	slid: bool,
}

/// A row that left the playlist, served through `until`.
#[cfg_attr(test, derive(Clone))]
struct Grace {
	row: Row,
	until: Instant,
}

/// How long a segment removed at `now` stays served: its duration and that of the longest playlist
/// that `listed` it (RFC 8216 6.2.2).
fn grace(now: Instant, row: &Row, listed: Duration) -> Instant {
	now.saturating_add(row.duration.saturating_add(listed))
}

/// A segment still collecting groups, whose parts may be served before the window lists it: the
/// grid placed its first group at or before its line, so every group it will hold is known, and
/// this identity will list it unless it is cut short or its media goes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Open {
	/// The [tag](tag) it is open under.
	pub tag: Arc<str>,
	/// Its number on the grid.
	pub segment: u64,
	/// Where the segment starts, which its parts' windows are counted from.
	pub pts: moq_net::Timestamp,
	/// Its groups so far, by start.
	pub groups: super::grid::Groups,
	/// Its parts so far, each closed for good.
	pub parts: Vec<super::playlist::Part>,
	/// It will be listed starting a new discontinuity.
	pub broken: bool,
}

/// What became of an [`Open`] segment, as [`Producer::poll_open`] finds it.
pub(crate) enum Opened {
	/// Still open, holding more groups than asked about.
	Groups(super::grid::Groups),
	/// Listed under the tag it was open under.
	Listed(Row),
	/// Listed only cut short, under another tag (see [`cut`]).
	Cut(Row),
	/// Never listed: the window reset, ended, or moved past it.
	Gone,
}

/// Whether a window still lists new rows, and if not, why. Each later phase is final.
#[cfg_attr(test, derive(Clone))]
enum Phase {
	/// Rows arrive as the media watcher reads them.
	Live,
	/// The media track ended, or the bound sibling did: the rendition is over (`EXT-X-ENDLIST`).
	Ended,
	/// The broadcast ended with nothing ever announcing the one it references: cursors end, but
	/// there is no media to list.
	Unserved,
	/// The run was replaced: the listed rows are final, so nothing appends, trims, or fails them.
	Cut,
	/// The media track or the catalog failed, so every listing refuses with this error.
	Failed(crate::Error),
}

/// The most segments a playlist window lists, however short they are.
///
/// Bounds the window however short its segments are, so an edge that joined long ago lists no
/// more than one joining now, and so a long pause lists at most this many gaps.
pub(crate) const MAX_SEGMENTS: usize = 256;

/// Whether a window of `len` rows, whose rows after the oldest span `rest`, should drop its
/// oldest: it lists more than [`MAX_SEGMENTS`], or the rest still covers `window`.
pub(crate) fn evicts(window: Duration, len: usize, rest: Duration) -> bool {
	len > MAX_SEGMENTS || (len >= 2 && rest >= window)
}

/// When a track stops serving the media its rows list: a group expires a full max age after its
/// successor started, or after its own GROUP_END if that is earlier.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Expiry {
	/// The track's max age.
	pub max_age: Duration,
	/// The grid's segment length.
	pub segment: Duration,
}

impl Expiry {
	/// Whether `row` may expire before the segment after `newest`, the last one listed, is listed
	/// in turn. Rows expire oldest first.
	///
	/// That segment is still open. It is listed once the one after it starts, which is no later
	/// than the grid's slack past its line, however early or late their groups start. A part more
	/// covers the frame that proves a group off the grid contains its line, and a request in flight.
	pub fn passes(&self, row: &Row, newest: &Row) -> bool {
		let line = self.segment.as_nanos().saturating_mul(u128::from(newest.segment) + 2);
		let listing = Duration::from_nanos(u64::try_from(line).unwrap_or(u64::MAX))
			.max(newest.end)
			.saturating_add(self.segment / super::grid::SLACK)
			.saturating_add(super::grid::MAX_PART);
		// The first group's successor starts within the row, or ends it. A lone group's content may
		// end before the row does, as ahead of a pause.
		let superseded = match row.groups.len() > 1 {
			true => super::span(row.media),
			false => row.content.map_or(row.end, |end| end.min(row.end)),
		};
		listing.saturating_sub(superseded) > self.max_age
	}
}

/// The URI tag naming the segments one config muxes from a track: the grid's
/// [rules](super::grid::RULES), then a hash of the track name and the normalized `config`, so
/// every edge derives the same one and it never contains a URI separator. A reconfigured rendition
/// keeps its record track but muxes it differently, so its segments get new URLs rather than new
/// bytes under the old ones.
pub(crate) fn tag(track: &str, config: &[u8]) -> String {
	let mut hash = rind::digest::Context::new(&rind::digest::SHA256);
	hash.update(track.as_bytes());
	hash.update(&[0]);
	hash.update(config);
	let hash = hash.finish();
	// 32 bits: the tag only has to tell apart the configs one rendition name ever carries.
	let hash: String = hash.as_ref()[..4].iter().map(|b| format!("{b:02x}")).collect();
	format!("r{}-{hash}", super::grid::RULES)
}

/// Whether `tag` names segments cut by this build's [rules](super::grid::RULES). Another rules'
/// tag, an older one without the prefix included, never names a segment here.
#[cfg(feature = "server")]
pub(crate) fn current(tag: &str) -> bool {
	let rules = tag
		.strip_prefix('r')
		.and_then(|rest| rest.split_once('-'))
		.map(|(rules, _)| rules);
	rules.and_then(|rules| rules.parse::<u32>().ok()) == Some(super::grid::RULES)
}

/// The tag of a segment under `tag` cut short after its group starting at `last`, ending at
/// `end`; `None` for a cut that holds no group.
///
/// A retired rendition cuts its last segment where its edge stopped reading, which another edge
/// may place elsewhere, so a cut is named by where it ends rather than by its number alone.
pub(crate) fn cut(tag: &str, last: Option<u64>, end: Duration) -> String {
	let last = last.map(|last| last.to_string()).unwrap_or_default();
	self::tag(&format!("{tag}/{last}/{}", end.as_nanos()), b"")
}

/// One playlist segment: its number, timing, and the groups it holds.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Row {
	/// The row's index, its segment number.
	pub index: u64,
	/// The segment's number on the grid: its `EXT-X-MEDIA-SEQUENCE` and, with the tag, its URI
	/// (`seg/{tag}.{segment}.m4s`).
	pub segment: u64,
	/// The [tag](tag) of the track numbering the segment.
	pub tag: Arc<str>,
	/// The groups the segment holds, by start.
	pub groups: super::grid::Groups,
	/// The parts it lists, each a fixed window of its groups' timing.
	pub parts: Vec<super::playlist::Part>,
	/// Presentation duration.
	pub duration: Duration,
	/// Where its `EXTINF` starts, after any time covered by the preceding segment.
	pub pts: moq_net::Timestamp,
	/// Where its media starts, as given by its first sample's CMAF `tfdt` and wall-clock time.
	/// For a gap this is its adjusted start.
	pub media: moq_net::Timestamp,
	/// The segment's ending presentation timestamp (`pts + duration`), for window eviction.
	pub end: Duration,
	/// The rendition's discontinuity sequence for this segment.
	pub discontinuity: u64,
	/// Whether this segment starts that discontinuity.
	pub broken: bool,
	/// Nothing to fetch: no group starts a segment in this grid slot, as after an overrun or
	/// across a pause. Listed as a gap so the numbering stays consecutive.
	pub stop: bool,
	/// Whether a later segment started after this one, so its groups are all complete. A gap has
	/// no groups.
	pub complete: bool,
	/// Where its last group's content ends, when known: its GROUP_END, else the next group's or a
	/// marker's pts. It times its last sample when neither its codec nor a duration marker does.
	pub content: Option<Duration>,
	/// The tag a [cut](cut) row was open under before it was cut short, whose parts cut before
	/// the cut stay servable under it.
	pub original: Option<Arc<str>>,
}

/// A consistent read of the window, for rendering one playlist (the serve path only).
pub(crate) struct Window {
	/// A backwards jump may reuse both a segment number and its first group.
	pub open: Option<Open>,
	/// The `EXT-X-MEDIA-SEQUENCE` of the first listed segment.
	pub sequence: u64,
	/// The first listed discontinuity, or the newest seen when the window is empty.
	pub discontinuity: u64,
	/// Listed segments, oldest first.
	pub segments: Vec<Row>,
	/// The segment the last playlist served opened at (see [`Producer::opened_at`]).
	pub front: Option<u64>,
	/// Whether a row left it since it was last cleared, so it opens wherever it slid to.
	pub slid: bool,
	/// Whether the media track (and so the playlist) has ended.
	pub ended: bool,
	/// Why the window failed, if it did.
	pub failed: Option<crate::Error>,
	/// Whether the window is closed, so these are all the rows it will ever list (see
	/// [`Producer::closed`]).
	pub closed: bool,
}

/// Where a [`Consumer`] reads the window: its pure position, apart from fetching media.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Cursor {
	/// The reset epoch it reads.
	resets: u64,
	/// The next append position; errors leave it unchanged.
	next: u64,
	/// The append position the window had reached when the cursor opened, until it first peeks or
	/// yields any row. A row listed before it whose media the source no longer serves is skipped
	/// rather than refused: a cursor opened mid-broadcast lists rows older than the source keeps,
	/// and has omitted nothing by starting after them. Rows listed later are never skipped.
	listed: Option<u64>,
}

impl Cursor {
	/// A cursor at the oldest row `state` holds, one that left the playlist included.
	fn open(state: &State) -> Self {
		let first = state.produced - state.rows.len() as u64;
		Self {
			resets: state.resets,
			next: state.retained.front().map_or(first, |(at, _)| *at),
			listed: Some(state.produced),
		}
	}

	/// The next row to emit, moving past expired gaps, but refusing a reset or any lost media.
	fn row(&mut self, state: &State) -> Result<Next> {
		let first = state.produced - state.rows.len() as u64;
		if self.resets != state.resets || self.next < state.lost_before {
			return Err(crate::Error::RecordingLagged);
		}
		if self.next < first {
			let index = state.retained.partition_point(|(at, _)| *at < self.next);
			if let Some((at, row)) = state.retained.get(index) {
				self.next = *at;
				return Ok(Next::Ready(row.clone()));
			}
		}
		let at = self.next.max(first);
		Ok(match state.rows.get((at - first) as usize) {
			Some(row) => {
				self.next = at;
				Next::Ready(row.clone())
			}
			None if state.live() => Next::Pending,
			None => Next::Done,
		})
	}

	/// The row found was peeked or emitted, a gap included: no earlier listed row may be skipped
	/// anymore, since skipping a later one would omit it.
	fn read(&mut self) {
		self.listed = None;
	}

	/// The row found was emitted, a gap or with its media, committing the cursor.
	fn emit(&mut self) {
		self.read();
		self.next += 1;
	}

	/// The row found, segment `segment`, has no media the source still serves: move past it only
	/// if it was already listed when the cursor opened and no row was peeked or emitted since.
	fn skip(&mut self, segment: u64) -> Result<()> {
		if self.listed.is_none_or(|listed| self.next >= listed) {
			return Err(crate::Error::SegmentUnavailable { segment });
		}
		self.next += 1;
		Ok(())
	}
}

/// The next segment a [`Consumer`] should emit, resolved from the window.
#[expect(
	clippy::large_enum_variant,
	reason = "a ready row avoids an allocation on the recording path"
)]
enum Next {
	/// A segment is ready to fetch, at the cursor's position.
	Ready(Row),
	/// No further segment will ever appear (the media track ended or failed).
	Done,
	/// Nothing new yet; wait for the next window change.
	Pending,
}

impl State {
	/// Snapshot the current window. Every row is a complete segment, so all are listed.
	fn window(&self) -> Window {
		Window {
			open: self.open.clone(),
			sequence: self.sequence,
			discontinuity: self.rows.front().map_or(self.discontinuity, |row| row.discontinuity),
			segments: self.rows.iter().cloned().collect(),
			front: self.front,
			slid: self.slid,
			ended: matches!(self.phase, Phase::Ended | Phase::Unserved | Phase::Cut),
			failed: self.failure(),
			closed: false,
		}
	}

	fn reset(&mut self) {
		self.rows.clear();
		self.listed.clear();
		self.grace.clear();
		self.retained.clear();
		self.media_count = 0;
		self.media_duration = Duration::ZERO;
		self.resets += 1;
		self.open = None;
		self.front = None;
		self.slid = false;
	}

	/// Clear a window after an index jumps forward, without making the watch resubscribe. Existing
	/// cursors are told they lost their rows, while the watcher keeps its decoded index and marks the
	/// next row as a discontinuity.
	fn reset_window(&mut self) {
		self.rows.clear();
		self.listed.clear();
		self.grace.clear();
		self.retained.clear();
		self.media_count = 0;
		self.media_duration = Duration::ZERO;
		self.lost_before = self.produced;
		self.open = None;
	}

	/// The rows served at `now`: those listed, then the media that left the playlist too recently
	/// for its players to be done with it.
	fn served(&self, now: Instant) -> impl Iterator<Item = &Row> {
		let listed = self.rows.iter().zip(&self.listed).filter(move |(row, listed)| {
			self.removed
				.is_none_or(|removed| !row.stop && now <= grace(removed, row, **listed))
		});
		let unlisted = self.grace.iter().filter(move |entry| now <= entry.until);
		listed.map(|(row, _)| row).chain(unlisted.map(|entry| &entry.row))
	}

	/// The served row numbered `segment` by the track tagged `tag`.
	fn row(&self, tag: &str, segment: u64, now: Instant) -> Option<&Row> {
		self.served(now).find(|row| row.segment == segment && &*row.tag == tag)
	}

	/// A playlist lasting `span` lists every row.
	fn list(&mut self, span: Duration) {
		for listed in &mut self.listed {
			*listed = span.max(*listed);
		}
	}

	/// The row serving segment `segment`, opened under `tag`, if one does.
	fn opened(&self, tag: &str, segment: u64, now: Instant) -> Option<Opened> {
		self.served(now).find_map(|row| {
			if row.segment != segment {
				return None;
			}
			if &*row.tag == tag {
				return Some(Opened::Listed(row.clone()));
			}
			(row.original.as_deref() == Some(tag)).then(|| Opened::Cut(row.clone()))
		})
	}

	/// Whether segment `at` of `tag` is open, or listed cut short after opening under it.
	fn serves_open(&self, tag: &str, at: At, now: Instant) -> bool {
		let At::Sequence(segment) = at;
		let open = self
			.open
			.as_ref()
			.is_some_and(|open| &*open.tag == tag && open.segment == segment);
		open || matches!(self.opened(tag, segment, now), Some(Opened::Cut(_)))
	}

	fn live(&self) -> bool {
		matches!(self.phase, Phase::Live)
	}

	/// Whether a row serves segment `at` of the track tagged `tag`.
	fn holds(&self, tag: &str, At::Sequence(segment): At, now: Instant) -> bool {
		self.row(tag, segment, now).is_some()
	}

	/// Append a burst of rows, which readers see only whole.
	fn push_all(
		&mut self,
		rows: impl IntoIterator<Item = Row>,
		window: Duration,
		expiry: Option<Expiry>,
		now: Instant,
	) {
		self.grace.retain(|entry| now <= entry.until);
		for row in rows {
			self.push(row, window, expiry, now);
		}
		if let (Some(first), Some(last)) = (self.rows.front(), self.rows.back()) {
			self.list(last.end.saturating_sub(super::span(first.pts)));
		}
	}

	fn push(&mut self, row: Row, window: Duration, expiry: Option<Expiry>, now: Instant) {
		if let Some(back) = self.rows.back() {
			// A backward jump in pts or segment number means the publisher restarted its timeline;
			// the old window can't be stitched onto the new one, so start over.
			if super::span(row.pts) < super::span(back.pts) || row.segment <= back.segment {
				tracing::warn!("HLS segments jumped backwards; resetting the playlist window");
				self.reset();
			}
		}

		if !row.stop {
			self.media_count += 1;
			self.media_duration += row.duration;
		}
		self.discontinuity = row.discontinuity;
		self.rows.push_back(row);
		self.listed.push_back(Duration::ZERO);
		self.produced += 1;

		loop {
			let rest = match self.rows.get(1) {
				Some(second) => self.rows.back().unwrap().end.saturating_sub(super::span(second.pts)),
				None => Duration::ZERO,
			};
			if !evicts(window, self.rows.len(), rest) {
				let expires = self.rows.len() >= 2
					&& expiry.is_some_and(|expiry| expiry.passes(&self.rows[0], self.rows.back().unwrap()));
				if !expires {
					break;
				}
				self.shortened = true;
			}
			let at = self.produced - self.rows.len() as u64;
			let expired = self.rows.pop_front().unwrap();
			self.slid = true;
			let listed = self.listed.pop_front().unwrap();
			if !expired.stop {
				let until = grace(now, &expired, listed);
				self.grace.push_back(Grace {
					row: expired.clone(),
					until,
				});
				if self.grace.len() > MAX_SEGMENTS {
					self.grace.pop_front();
				}
				self.retained.push_back((at, expired));
			}
		}

		// A whole playlist of gaps can arrive in the same burst as the preceding media.
		// Only newer media can evict that segment from a recording.
		while let Some((at, oldest)) = self.retained.front() {
			let rest = self.media_duration - oldest.duration;
			if !evicts(window, self.media_count, rest) {
				break;
			}
			self.lost_before = at + 1;
			self.media_count -= 1;
			self.media_duration = rest;
			self.retained.pop_front();
		}
		self.sequence = self.rows.front().unwrap().segment;
	}

	fn failure(&self) -> Option<crate::Error> {
		match &self.phase {
			Phase::Failed(err) => Some(err.clone()),
			_ => None,
		}
	}
}

impl Producer {
	/// An empty window whose first segment is numbered `start` or later: those before it belong
	/// to another window.
	pub fn new(start: u64) -> Self {
		Self {
			state: kio::Producer::new(State {
				rows: VecDeque::new(),
				listed: VecDeque::new(),
				grace: VecDeque::new(),
				removed: None,
				retained: VecDeque::new(),
				media_count: 0,
				media_duration: Duration::ZERO,
				lost_before: 0,
				sequence: start,
				discontinuity: 0,
				phase: Phase::Live,
				resets: 0,
				caught_up: None,
				produced: 0,
				open: None,
				shortened: false,
				front: None,
				slid: false,
			}),
		}
	}

	/// Append a single row, evicting the playlist and recordings past `window` (see [`evicts`]).
	#[cfg(test)]
	pub fn push(&self, row: Row, window: Duration) {
		self.push_all(std::iter::once(row), window, None);
	}

	/// Append every row in `rows` under one write lock, evicting the front of the window past
	/// `window` (see [`evicts`]). Rows that may pass `expiry` before the next is listed leave the
	/// playlist sooner, but stay for a [`Consumer`]. Media that leaves it stays served for a grace
	/// period (see [`row`](Self::row)). A reader snapshots either before or after the
	/// whole burst, never mid-burst across a post-pause gap jump. A window that ended, failed, or
	/// was cut lists nothing more.
	pub fn push_all(&self, rows: impl IntoIterator<Item = Row>, window: Duration, expiry: Option<Expiry>) {
		let mut rows = rows.into_iter().peekable();
		if rows.peek().is_none() {
			return;
		}
		let Ok(mut state) = self.state.write() else {
			return;
		};
		if !state.live() {
			return;
		}
		state.push_all(rows, window, expiry, kio::clock::now());
	}

	/// Whether the playlist ever listed less than its window, since its media would expire.
	pub fn shortened(&self) -> bool {
		self.state.read().shortened
	}

	/// Clear every retained row, after the media timestamps went back or a new publisher run
	/// replaced them. An ended or failed window stays so; a cut window keeps what it listed.
	pub fn clear(&self) {
		if let Ok(mut state) = self.state.write()
			&& !matches!(state.phase, Phase::Cut)
		{
			state.reset();
		}
	}

	/// Clear rows after a forward text-index jump while preserving the watch's subscription.
	pub(crate) fn clear_window(&self) {
		if let Ok(mut state) = self.state.write()
			&& state.live()
		{
			state.reset_window();
		}
	}

	/// Mark the media finished: the playlist gets `EXT-X-ENDLIST` and cursors end once drained.
	pub fn end(&self) {
		if let Ok(mut state) = self.state.write()
			&& state.live()
		{
			state.phase = Phase::Ended;
			state.open = None;
		}
	}

	/// Mark the media never served: cursors end, and nothing lists the rendition.
	pub fn unserve(&self) {
		if let Ok(mut state) = self.state.write()
			&& state.live()
		{
			state.phase = Phase::Unserved;
			state.open = None;
		}
	}

	/// Whether the broadcast ended without this media ever being served.
	pub fn unserved(&self) -> bool {
		matches!(self.state.read().phase, Phase::Unserved)
	}

	/// Mark the window failed with `err`: every listing refuses with it instead of ending, and
	/// cursors return it once drained. No row is pushed after. The first failure stays, and a cut
	/// window keeps the rows it listed.
	pub fn fail(&self, err: crate::Error) {
		if let Ok(mut state) = self.state.write()
			&& matches!(state.phase, Phase::Live | Phase::Ended)
		{
			state.phase = Phase::Failed(err);
			state.open = None;
		}
	}

	/// End the window at the rows listed now, because another run replaced this one: the
	/// playlist gets `EXT-X-ENDLIST`, cursors drain those rows and then end, and whatever the
	/// replaced run sends later is refused. A window that already failed keeps its failure.
	pub fn cut(&self) {
		if let Ok(mut state) = self.state.write()
			&& matches!(state.phase, Phase::Live | Phase::Ended)
		{
			state.phase = Phase::Cut;
			state.open = None;
		}
		self.close();
	}

	/// Whether no further segment will ever be listed: the media ended, the window failed,
	/// or it was closed.
	#[cfg(feature = "server")]
	pub fn finished(&self) -> bool {
		let state = self.state.read();
		!state.live() || state.is_closed()
	}

	/// Whether the window still lists new rows: it has not ended, failed, or been cut.
	pub(crate) fn lists(&self) -> bool {
		self.state.read().live()
	}

	/// Why the window failed, if it did.
	pub fn failure(&self) -> Option<crate::Error> {
		self.state.read().failure()
	}

	/// Close the channel: no more rows will arrive. A [`Consumer`] drains the segments it
	/// can still see and then errors unless [`end`](Self::end) or [`fail`](Self::fail) confirmed
	/// how it ended. The serve path keeps reading the frozen window.
	pub fn close(&self) {
		let _ = self.state.close();
	}

	/// Snapshot the current window (serve path).
	pub fn window(&self) -> Window {
		let state = self.state.read();
		Window {
			closed: state.is_closed(),
			..state.window()
		}
	}

	/// The row of segment `segment` numbered by the track tagged `tag`, or `None` if it is neither
	/// in the window nor left it within its duration plus that of the longest playlist listing it.
	pub fn row(&self, tag: &str, segment: u64) -> Option<Row> {
		self.state.read().row(tag, segment, kio::clock::now()).cloned()
	}

	/// A playlist lasting `span` lists this window's rows among another's (see [`Rendition::after`]).
	pub fn list(&self, span: Duration) {
		if self.state.read().listed.iter().any(|listed| *listed < span) {
			self.state.write_any().list(span);
		}
	}

	/// The replacement's playlist dropped the last of this closed window's rows, which stay served
	/// for the same grace as any that left the playlist.
	pub fn remove(&self) {
		if !self.removed() {
			self.state.write_any().removed.get_or_insert_with(kio::clock::now);
		}
	}

	/// Whether the replacement's playlist dropped every row (see [`remove`](Self::remove)).
	pub fn removed(&self) -> bool {
		self.state.read().removed.is_some()
	}

	/// How many rows are still served.
	pub fn served(&self) -> usize {
		self.state.read().served(kio::clock::now()).count()
	}

	/// Set the segment still open, or `None` when none may be served before it is listed. A window
	/// that no longer lists rows holds none.
	pub fn set_open(&self, open: Option<Open>) {
		let Ok(mut state) = self.state.write() else {
			return;
		};
		// Most frames close no part, and wake nobody.
		if !state.live() || state.open == open {
			return;
		}
		state.open = open;
	}

	/// The open segment's number, if any.
	#[cfg(test)]
	pub fn open_segment(&self) -> Option<u64> {
		self.state.read().open.as_ref().map(|open| open.segment)
	}

	/// Segment `segment` of the track tagged `tag`, while it is open.
	pub fn open(&self, tag: &str, segment: u64) -> Option<Open> {
		let state = self.state.read();
		state
			.open
			.as_ref()
			.filter(|open| &*open.tag == tag && open.segment == segment)
			.cloned()
	}

	pub fn resets(&self) -> u64 {
		self.state.read().resets
	}

	/// The segment the last playlist served opened at.
	pub fn front(&self) -> Option<u64> {
		self.state.read().front
	}

	/// Go on with a playlist that opened at `front` under a predecessor.
	pub fn with_front(self, front: Option<u64>) -> Self {
		self.state.write_any().front = front;
		self
	}

	/// A playlist opening at `segment` was served, unless the window was cleared more than `resets`
	/// times since.
	pub fn opened_at(&self, segment: u64, resets: u64) {
		if self.front() < Some(segment)
			&& let Ok(mut state) = self.state.write()
			&& state.resets == resets
		{
			state.front = state.front.max(Some(segment));
		}
	}

	/// [`clear`](Self::clear) the window as its media watcher stops: the next one joins on a backlog
	/// of its own.
	#[cfg(feature = "server")]
	pub fn leave(&self) {
		if let Ok(mut state) = self.state.write()
			&& !matches!(state.phase, Phase::Cut)
		{
			state.reset();
			state.caught_up = None;
		}
	}

	/// The media watcher read up to the live edge, unless the window was cleared more than `resets`
	/// times since.
	pub fn mark_caught_up(&self, resets: u64) {
		if let Ok(mut state) = self.state.write()
			&& state.resets == resets
		{
			state.caught_up = Some(resets);
		}
	}

	/// Whether [`mark_caught_up`](Self::mark_caught_up) last marked the window after `resets` clears.
	#[cfg(feature = "server")]
	pub fn caught_up(&self, resets: u64) -> bool {
		self.state.read().caught_up == Some(resets)
	}

	/// Poll until the media watcher first reads up to the live edge, or lists no more rows. Clearing
	/// the window under it refills from live media alone, with no backlog to wait for.
	pub fn poll_joined(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self
			.state
			.poll_ref(waiter, |state| match state.caught_up.is_some() || !state.live() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}) {
			Poll::Ready(_) => Poll::Ready(()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// Register before taking a playlist snapshot, including changes to its open segment.
	pub fn observe(&self, waiter: &kio::Waiter) {
		let _ = self.state.poll_ref(waiter, |_| Poll::<()>::Pending);
	}

	/// The row listing a segment opened under `tag` but listed cut short under another, numbered
	/// `segment`; see [`Opened::Cut`].
	pub fn cut_row(&self, tag: &str, segment: u64) -> Option<Row> {
		match self.state.read().opened(tag, segment, kio::clock::now()) {
			Some(Opened::Cut(row)) => Some(row),
			_ => None,
		}
	}

	/// Poll until segment `segment` of the track tagged `tag`, open with `held` groups read,
	/// holds more, is listed, or goes; see [`Opened`].
	pub fn poll_open(&self, waiter: &kio::Waiter, tag: &str, segment: u64, held: usize) -> Poll<Opened> {
		let now = kio::clock::now();
		let opened = |state: &State| {
			if let Some(opened) = state.opened(tag, segment, now) {
				return Poll::Ready(opened);
			}
			match &state.open {
				Some(open) if &*open.tag == tag && open.segment == segment => match open.groups.len() > held {
					true => Poll::Ready(Opened::Groups(open.groups.clone())),
					false => Poll::Pending,
				},
				_ => Poll::Ready(Opened::Gone),
			}
		};
		match self.state.poll_ref(waiter, |state| opened(state)) {
			Poll::Ready(Ok(opened)) => Poll::Ready(opened),
			// Closed, nothing more is listed or placed.
			Poll::Ready(Err(state)) => Poll::Ready(match opened(&state) {
				Poll::Ready(Opened::Groups(groups)) => Opened::Groups(groups),
				Poll::Ready(Opened::Listed(row)) => Opened::Listed(row),
				Poll::Ready(Opened::Cut(row)) => Opened::Cut(row),
				_ => Opened::Gone,
			}),
			Poll::Pending => Poll::Pending,
		}
	}

	/// The first groups of the newest segments holding media, to bootstrap an inline-parameter-set
	/// codec's init from (a segment starts at a group, and a group at a keyframe), in the order to
	/// try them: the newest whose first group is complete, read from cache at once, then the
	/// newest when its group may still be open.
	pub fn init_groups(&self) -> Vec<u64> {
		let state = self.state.read();
		let complete = |row: &Row| row.complete || row.groups.len() > 1;
		let mut media = state.rows.iter().rev().filter(|row| !row.stop);
		let Some(newest) = media.next().and_then(|row| Some((row, row.groups.first()?))) else {
			return Vec::new();
		};
		if complete(newest.0) {
			return vec![newest.1];
		}
		let older = media.find(|row| complete(row)).and_then(|row| row.groups.first());
		older.into_iter().chain([newest.1]).collect()
	}

	/// Poll until the window lists a row, ends, fails, or closes.
	pub fn poll_listed(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self
			.state
			.poll_ref(waiter, |state| match !state.rows.is_empty() || !state.live() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}) {
			Poll::Ready(_) => Poll::Ready(()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// Poll until the window serves segment `at` of the track tagged `tag`, or never will: it lists
	/// a later segment, or stops listing.
	#[cfg(feature = "server")]
	pub fn poll_indexed(&self, waiter: &kio::Waiter, tag: &str, at: At) -> Poll<()> {
		let now = kio::clock::now();
		let At::Sequence(segment) = at;
		// Every tag numbers segments on the one grid, so a later one passed it.
		let reached = |row: &Row| row.segment > segment || row.segment == segment && &*row.tag == tag;
		match self.state.poll_ref(waiter, |state| {
			let serves = state.holds(tag, at, now) || state.serves_open(tag, at, now);
			match !state.live() || serves || state.rows.iter().any(reached) {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}) {
			Poll::Ready(_) => Poll::Ready(()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// Poll until the window lists a row, even after it closed: a predecessor whose rows its
	/// replacement still lists (see [`Rendition::after`]).
	pub fn poll_rows(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self.state.poll_ref(waiter, |state| match state.rows.is_empty() {
			false => Poll::Ready(()),
			true => Poll::Pending,
		}) {
			Poll::Ready(Ok(())) => Poll::Ready(()),
			Poll::Ready(Err(state)) if !state.rows.is_empty() => Poll::Ready(()),
			_ => Poll::Pending,
		}
	}

	/// Ready once the window is closed: its media watcher lists no more rows.
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.state.poll_closed(waiter)
	}

	/// Whether the window lists segment `at` of the record track tagged `tag`, or still serves it
	/// after it left.
	pub fn holds(&self, tag: &str, at: At) -> bool {
		self.state.read().holds(tag, at, kio::clock::now())
	}

	/// Whether segment `at` of the record track tagged `tag` is listed, open, or listed cut short
	/// after it opened under that tag: whether this window serves any of it.
	pub fn serves(&self, tag: &str, at: At) -> bool {
		let state = self.state.read();
		let now = kio::clock::now();
		state.holds(tag, at, now) || state.serves_open(tag, at, now)
	}

	/// Poll until the window [serves](Self::serves) segment `at` of the track tagged `tag`.
	#[cfg(feature = "server")]
	pub fn poll_holds(&self, waiter: &kio::Waiter, tag: &str, at: At) -> Poll<()> {
		let now = kio::clock::now();
		let serves = |state: &State| state.holds(tag, at, now) || state.serves_open(tag, at, now);
		match self.state.poll_ref(waiter, |state| match serves(state) {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}) {
			Poll::Ready(Ok(())) => Poll::Ready(()),
			Poll::Ready(Err(state)) if serves(&state) => Poll::Ready(()),
			_ => Poll::Pending,
		}
	}

	/// Poll until the window fails.
	pub fn poll_failed(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self.state.poll_ref(waiter, |state| match state.phase {
			Phase::Failed(_) => Poll::Ready(()),
			_ => Poll::Pending,
		}) {
			Poll::Ready(Ok(())) => Poll::Ready(()),
			_ => Poll::Pending,
		}
	}

	/// A cursor over segments, starting from the oldest in the window whose media is still
	/// served.
	pub fn subscribe(&self, rendition: Arc<Rendition>) -> Consumer {
		let consumer = self.state.consume();
		let cursor = Cursor::open(&self.state.read());
		Consumer {
			state: consumer,
			rendition,
			cursor,
			// Yield after four misses: each opens a fresh subscription, and a long run of them must
			// not hold the task.
			skip_budget: kio::coop::Budget::new(3),
			feed: None,
			fetch: None,
			text_read: None,
			progress: Progress::default(),
		}
	}
}

pub use moq_mux::container::fmp4::Part;

/// The parts of one segment, in order, as [`Rendition::parts`] cuts them.
///
/// Every reader of a segment shares one cut: whichever polls drives it, and each reads every part
/// from the first.
pub struct Parts {
	cut: Arc<super::rendition::SharedCut>,
	/// The next part to read.
	next: usize,
	/// Whether the window listed the segment when the cursor opened.
	#[cfg(feature = "server")]
	listed: bool,
}

impl Parts {
	fn cut(&self) -> &super::rendition::Cut {
		self.cut.as_ref().borrow()
	}

	pub(crate) fn new(cut: Arc<super::rendition::SharedCut>, listed: bool) -> Self {
		#[cfg(not(feature = "server"))]
		let _ = listed;
		Self {
			cut,
			next: 0,
			#[cfg(feature = "server")]
			listed,
		}
	}

	/// The identity whose segment this is.
	pub(crate) fn owner(&self) -> &Arc<Rendition> {
		self.cut().owner()
	}

	/// The sources of the rendition that owns these bytes.
	#[cfg(feature = "server")]
	pub(crate) fn sources(&self) -> super::Sources {
		super::rendition::sources_for(self.owner())
	}

	/// Whether the window listed the segment when the cursor opened, so it will end whole unless
	/// its media is gone, rather than still open.
	#[cfg(feature = "server")]
	pub(crate) fn listed(&self) -> bool {
		self.listed
	}

	/// The next part, or how the segment ended.
	pub(crate) fn poll_cut(&mut self, waiter: &kio::Waiter) -> Poll<Result<Cutting>> {
		let cutting = ready!(self.cut().poll_part(waiter, self.next))?;
		if let Cutting::Part(_) = cutting {
			self.next += 1;
		}
		Poll::Ready(Ok(cutting))
	}

	/// The next part, or `None` once every part was read, so the segment is whole. Fails with
	/// [`SegmentUnavailable`](crate::Error::SegmentUnavailable) once no more of it will be served.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Part>>> {
		Poll::Ready(match ready!(self.poll_cut(waiter))? {
			Cutting::Part(part) => Ok(Some(part)),
			Cutting::Whole(_) => Ok(None),
			Cutting::Unavailable => Err(crate::Error::SegmentUnavailable {
				segment: self.cut().segment(),
			}),
		})
	}

	/// The rest of the segment, its parts back to back, once every part is cut, or `None` when no
	/// more of it will be served. Every reader shares one copy of the segment.
	pub(crate) fn poll_whole(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Bytes>>> {
		self.cut().poll_whole(waiter, self.next)
	}
}

/// A segment without its media, reported by [`Consumer::peek`].
pub struct Info {
	/// The segment number, as [`Segment::segment`].
	pub segment: u64,
	/// The bytes its groups carry on the wire; 0 for a gap. Its media is a little larger, adding
	/// ~12-16 bytes per frame plus a small header per part, so treat this as a lower bound.
	pub bytes: usize,
	/// Presentation duration.
	pub duration: Duration,
	/// Wall-clock start time, as [`Segment::program_date_time`].
	pub program_date_time: Option<Wall>,
	/// The absolute discontinuity sequence, as [`Segment::discontinuity`].
	pub discontinuity: u64,
}

/// A segment with its transmuxed media, yielded by a [`Consumer`].
pub struct Segment {
	/// The segment number (its URI is `seg/{tag}.{segment}.m4s`).
	pub segment: u64,
	/// The transmuxed CMAF media, fetched on demand by [`Consumer::next`]: one `moof`+`mdat`
	/// fragment per [part](Part), back to back. `None` for a gap: the rendition has no media for
	/// this span (`EXT-X-GAP`), but the segment keeps its number.
	pub media: Option<Bytes>,
	/// Presentation duration.
	pub duration: Duration,
	/// Wall-clock time of its first sample, when the catalog advertises its broadcast clock.
	pub program_date_time: Option<Wall>,
	/// The absolute discontinuity sequence within this broadcaster.
	///
	/// Use the first retained segment's value as `EXT-X-DISCONTINUITY-SEQUENCE`, then write
	/// `current - previous` `EXT-X-DISCONTINUITY` tags before each later segment; a skipped
	/// epoch makes that more than one. Cursors share this sequence regardless of when
	/// they start or which segments they skip. Recreating the broadcaster starts a new
	/// namespace: start a new recording or map it into a recording-wide sequence.
	pub discontinuity: u64,
}

/// A cursor over one rendition's segments, in order.
///
/// Obtained from [`Rendition::segments`](super::Rendition::segments). Each
/// [`next`](Self::next) awaits the next segment, then fetches and transmuxes it through the
/// path the HTTP serve path uses. The cursor also holds a live subscription to the media
/// track, so each group reaches the cache as it is published and that fetch is a hit. A
/// cursor reads every group anyway, so this costs no extra traffic, and a source that can't
/// serve history (moq-lite before 05) can serve a group no other way.
pub struct Consumer {
	state: kio::Consumer<State>,
	rendition: Arc<Rendition>,
	cursor: Cursor,
	/// Each skipped row starts a fresh fetch with its own group budget.
	skip_budget: kio::coop::Budget,
	feed: Option<Feed>,
	/// The next row's media being fetched or sized, kept across polls.
	fetch: Option<Fetch>,
	/// The next text row's WebVTT body being decoded, kept across polls.
	text_read: Option<super::rendition::text::Read>,
	progress: Progress,
}

/// Read a recording cursor's status while its owner awaits media.
#[derive(Clone)]
pub struct Status(Weak<Mutex<Option<Waiting>>>);

impl Status {
	/// The open group blocking the last poll of `peek` or `next`, or `None` after the cursor drops.
	pub fn waiting(&self) -> Option<Waiting> {
		self.0.upgrade()?.lock().expect("recording status poisoned").clone()
	}
}

/// A listed segment waiting for an open media group.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Waiting {
	/// The rendition's media kind.
	pub kind: super::Kind,
	/// The rendition's catalog ID.
	pub rendition: String,
	/// The listed segment number.
	pub segment: u64,
	/// The group's start in the track's timescale.
	pub group: u64,
}

#[derive(Default)]
struct Progress {
	waiting: Arc<Mutex<Option<Waiting>>>,
	// A peek and a fetch read the same row independently, as does a retry.
	warned: Option<u64>,
}

impl Progress {
	fn observe(&mut self, rendition: &Rendition, fetch: &Fetch) {
		let segment = fetch.row().segment;
		let mut waiting = self.waiting.lock().expect("recording status poisoned");
		let Some(group) = fetch.waiting_group() else {
			*waiting = None;
			return;
		};
		if waiting
			.as_ref()
			.is_some_and(|w| w.segment == segment && w.group == group)
		{
			return;
		}
		*waiting = Some(Waiting {
			kind: rendition.kind,
			rendition: rendition.name.clone(),
			segment,
			group,
		});
		drop(waiting);
		if self.warned != Some(segment) {
			self.warned = Some(segment);
			tracing::warn!(kind = rendition.kind.as_str(), rendition = %rendition.name, segment, group, "recording waits for an open group");
		}
	}
}

/// The live subscription a [`Consumer`] holds on its rendition's media track.
struct Feed {
	/// What it subscribed through: a re-issued sibling bind gets a fresh feed.
	binding: Arc<moq_mux::Binding>,
	state: FeedState,
}

enum FeedState {
	/// Waiting for the binding to resolve the broadcast.
	Binding,
	Subscribing(moq_net::track::Subscribing),
	Live(Box<moq_net::track::Subscriber>),
	/// The track can't be subscribed; fetches fail on their own.
	Failed,
}

impl Consumer {
	/// Monitor this cursor without keeping the recording alive.
	pub fn status(&self) -> Status {
		Status(Arc::downgrade(&self.progress.waiting))
	}

	/// The rendition's CMAF init segment, built once and cached; `None` until it can be built
	/// (an inline-parameter-set codec needs the first segment first).
	pub async fn init(&self) -> Result<Option<Bytes>> {
		if self.rendition.kind == super::Kind::Text {
			return Ok(None);
		}
		let mut load = LoadInit::default();
		kio::wait(|waiter| self.rendition.poll_latest_init(waiter, &mut load)).await
	}

	/// The next segment's [`Info`], so a caller can reserve memory and time before
	/// [`next`](Self::next) builds its media.
	///
	/// Counts each frame of the segment's groups as it is read, without decoding or keeping any,
	/// so nothing is held while the caller waits, and `next` reads them again. `None` once the
	/// rendition ends cleanly. Skips and fails as `next` would on a missing segment, and otherwise
	/// never advances the cursor.
	#[kio::wrapper]
	pub fn poll_peek(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Info>>> {
		if self.rendition.kind == super::Kind::Text {
			loop {
				let row = ready!(self.poll_row(waiter))?;
				let Some(row) = row else {
					return Poll::Ready(Ok(None));
				};
				if row.stop {
					self.text_read = None;
					self.cursor.read();
					return Poll::Ready(Ok(Some(Info {
						segment: row.segment,
						bytes: 0,
						duration: row.duration,
						program_date_time: self.rendition.wall_clock(row.media),
						discontinuity: row.discontinuity,
					})));
				}
				let result = {
					let read = self.text_read.get_or_insert_default();
					ready!(read.poll(&self.rendition, &row, waiter))
				};
				self.text_read = None;
				let body = result?;
				let Some(body) = body else {
					ready!(self.poll_skip(waiter, row.segment))?;
					continue;
				};
				self.cursor.read();
				return Poll::Ready(Ok(Some(Info {
					segment: row.segment,
					bytes: body.len(),
					duration: row.duration,
					program_date_time: self.rendition.wall_clock(row.media),
					discontinuity: row.discontinuity,
				})));
			}
		}
		if self.fetch.as_ref().is_some_and(|fetch| !fetch.sizes()) {
			self.fetch = None;
			*self.progress.waiting.lock().expect("recording status poisoned") = None;
		}
		let (row, bytes) = loop {
			let Some(fetch) = &mut self.fetch else {
				let Some(row) = ready!(self.poll_row(waiter))? else {
					return Poll::Ready(Ok(None));
				};
				if row.stop {
					break (row, 0);
				}
				self.fetch = Some(Fetch::sizing(row));
				continue;
			};
			let bytes = fetch.poll_size(&self.rendition, waiter);
			self.progress.observe(&self.rendition, fetch);
			let bytes = ready!(bytes);
			let row = self.fetch.take().expect("fetching above").row().clone();
			match bytes? {
				Some(bytes) => break (row, bytes),
				None => ready!(self.poll_skip(waiter, row.segment))?,
			}
		};
		// `next` yields this row, never skipping past it, and every row after it is one it would
		// omit, a gap included.
		self.cursor.read();
		Poll::Ready(Ok(Some(Info {
			segment: row.segment,
			bytes,
			duration: row.duration,
			program_date_time: self.rendition.wall_clock(row.media),
			discontinuity: row.discontinuity,
		})))
	}

	/// The next segment, with its media; `None` only once the rendition ends cleanly, so a
	/// recording that reads to `None` is complete.
	///
	/// Once the rendition's records fail, the cursor drains the segments it still covers, then
	/// fails every call with [`MediaFailed`](crate::Error::MediaFailed), as
	/// [`Rendition::playlist`] does; a failed catalog likewise with
	/// [`CatalogFailed`](crate::Error::CatalogFailed). A denied referenced broadcast fails every
	/// call with its authorization error.
	///
	/// Gaps keep their segment numbers and carry no media. Across a long pause the cursor
	/// skips gaps that have left the playlist, retaining media independently of those gaps.
	/// Until it first yields a segment, gap or media, it also skips rows already listed when the
	/// cursor opened whose media the source no longer serves.
	///
	/// A reset or lost media row fails with [`RecordingLagged`](crate::Error::RecordingLagged).
	/// Unavailable media fails with [`SegmentUnavailable`](crate::Error::SegmentUnavailable).
	/// Fetch and transmux errors leave the cursor in place for retry. A bound identity's retained
	/// media drains after End or Restart. A replacement's media is never read under the old rows.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Segment>>> {
		if self.rendition.kind == super::Kind::Text {
			return self.poll_next_text(waiter);
		}
		if self.fetch.as_ref().is_some_and(Fetch::sizes) {
			self.fetch = None;
			*self.progress.waiting.lock().expect("recording status poisoned") = None;
		}
		let (row, media) = loop {
			let Some(fetch) = &mut self.fetch else {
				let Some(row) = ready!(self.poll_row(waiter))? else {
					return Poll::Ready(Ok(None));
				};
				if row.stop {
					break (row, None);
				}
				self.fetch = Some(Fetch::new(row));
				continue;
			};
			let media = fetch.poll(&self.rendition, waiter);
			self.progress.observe(&self.rendition, fetch);
			let media = ready!(media);
			// A failure leaves the position for a retry to fetch the row afresh.
			let row = self.fetch.take().expect("fetching above").row().clone();
			match media? {
				Some(media) => break (row, Some(media)),
				None => ready!(self.poll_skip(waiter, row.segment))?,
			}
		};
		self.cursor.emit();
		Poll::Ready(Ok(Some(Segment {
			segment: row.segment,
			media,
			duration: row.duration,
			program_date_time: self.rendition.wall_clock(row.media),
			discontinuity: row.discontinuity,
		})))
	}

	fn poll_next_text(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Segment>>> {
		loop {
			let row = ready!(self.poll_row(waiter))?;
			let Some(row) = row else {
				return Poll::Ready(Ok(None));
			};
			if row.stop {
				self.cursor.emit();
				return Poll::Ready(Ok(Some(Segment {
					segment: row.segment,
					media: None,
					duration: row.duration,
					program_date_time: self.rendition.wall_clock(row.media),
					discontinuity: row.discontinuity,
				})));
			}
			let read = self.text_read.get_or_insert_default();
			let body = match ready!(read.poll(&self.rendition, &row, waiter)) {
				Ok(body) => body,
				Err(err) => {
					self.text_read = None;
					return Poll::Ready(Err(err));
				}
			};
			let Some(media) = body else {
				self.text_read = None;
				ready!(self.poll_skip(waiter, row.segment))?;
				continue;
			};
			self.text_read = None;
			self.cursor.emit();
			return Poll::Ready(Ok(Some(Segment {
				segment: row.segment,
				media: Some(media),
				duration: row.duration,
				program_date_time: self.rendition.wall_clock(row.media),
				discontinuity: row.discontinuity,
			})));
		}
	}

	fn poll_skip(&mut self, waiter: &kio::Waiter, segment: u64) -> Poll<Result<()>> {
		// Advance before yielding so the next poll starts at the next row.
		if let Err(err) = self.cursor.skip(segment) {
			return Poll::Ready(Err(err));
		}
		self.skip_budget.poll_yield(waiter).map(Ok)
	}

	fn poll_row(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Row>>> {
		self.poll_feed(waiter);
		// A refused binding never held media, so there is nothing to drain. `poll_feed` registered
		// the wake for a refusal that arrives while the window waits for rows.
		if let Err(err) = self.rendition.authorize() {
			return Poll::Ready(Err(err));
		}
		if self.rendition.is_minted() {
			return Poll::Ready(Err(crate::Error::IncompleteRecording));
		}
		let found = match ready!(self.state.poll(waiter, |state| -> Poll<Result<Option<Row>>> {
			match self.cursor.row(state)? {
				Next::Ready(row) => Poll::Ready(Ok(Some(row))),
				Next::Done => Poll::Ready(Ok(None)),
				Next::Pending => Poll::Pending,
			}
		})) {
			Ok(found) => found?,
			Err(_) => return Poll::Ready(Err(crate::Error::IncompleteRecording)),
		};
		if found.is_some() {
			return Poll::Ready(Ok(found));
		}
		Poll::Ready(self.rendition.check().map(|()| None))
	}

	/// Hold a live subscription on the media track the rendition is bound to now.
	fn poll_feed(&mut self, waiter: &kio::Waiter) {
		// Also ends the window on an ended sibling, which nothing else may wake this cursor for.
		let binding = self.rendition.poll_media(waiter);
		let feed = match &mut self.feed {
			Some(feed) if Arc::ptr_eq(&feed.binding, &binding) => feed,
			feed => feed.insert(Feed {
				binding,
				state: FeedState::Binding,
			}),
		};
		loop {
			feed.state = match &mut feed.state {
				FeedState::Binding => match self.rendition.poll_subscribe(&feed.binding, waiter) {
					Poll::Ready(Some(subscribing)) => FeedState::Subscribing(subscribing),
					Poll::Ready(None) => FeedState::Failed,
					Poll::Pending => return,
				},
				FeedState::Subscribing(subscribing) => match subscribing.poll_ok(waiter) {
					Poll::Ready(Ok(subscriber)) => FeedState::Live(Box::new(subscriber)),
					Poll::Ready(Err(_)) => FeedState::Failed,
					Poll::Pending => return,
				},
				FeedState::Live(subscriber) => {
					// Drop each group as it arrives: the cache keeps it for the fetch, and a
					// subscription that resumed across routes only pulls while it is read.
					while let Poll::Ready(Ok(Some(_))) = subscriber.poll_recv_group(waiter) {}
					return;
				}
				FeedState::Failed => return,
			};
		}
	}
}

#[cfg(test)]
mod model;
#[cfg(test)]
mod test;

#[cfg(test)]
mod tests {
	use super::*;

	/// The next row for a cursor at `(resets, next)` that already read media, and where the
	/// cursor ends up.
	fn next_at(state: &State, (resets, next): (u64, u64)) -> Result<(u64, Next)> {
		let mut cursor = Cursor {
			resets,
			next,
			listed: None,
		};
		let next = cursor.row(state)?;
		Ok((cursor.next, next))
	}

	fn row(segment: u64, group: u64, pts_ms: u64, duration_ms: u64) -> Row {
		let pts = moq_net::Timestamp::from_millis(pts_ms).unwrap();
		Row {
			index: segment,
			segment,
			tag: Arc::from(tag("video.hls", b"")),
			groups: super::super::grid::Groups::one(group),
			parts: Vec::new(),
			duration: Duration::from_millis(duration_ms),
			pts,
			media: pts,
			end: Duration::try_from(pts).unwrap() + Duration::from_millis(duration_ms),
			discontinuity: 0,
			broken: false,
			stop: false,
			complete: true,
			content: None,
			original: None,
		}
	}

	#[test]
	fn every_row_is_listed() {
		let live = Producer::new(0);
		live.push(row(0, 0, 0, 2_000), Duration::from_secs(30));
		live.push(row(1, 1, 2_000, 2_000), Duration::from_secs(30));

		let window = live.window();
		assert_eq!(window.sequence, 0);
		assert!(!window.ended);
		assert_eq!(window.segments.len(), 2, "rows are complete segments; all are listed");
		assert_eq!(window.segments[0].segment, 0);
		assert_eq!(window.segments[0].duration, Duration::from_secs(2));

		live.end();
		assert!(live.window().ended);
	}

	// An ended window lists nothing more: the playlist already went out with `EXT-X-ENDLIST`.
	#[test]
	fn an_ended_window_refuses_rows() {
		let live = Producer::new(0);
		let window = Duration::from_secs(30);
		live.push(row(0, 0, 0, 2_000), window);
		live.end();
		live.push(row(1, 1, 2_000, 2_000), window);
		let snapshot = live.window();
		assert!(snapshot.ended);
		let segments: Vec<_> = snapshot.segments.iter().map(|row| row.segment).collect();
		assert_eq!(segments, [0]);
	}

	// A restart still drops an ended window's rows, so the new run's generation never lists the
	// previous run's segments. The window stays ended.
	#[test]
	fn an_ended_window_still_clears() {
		let live = Producer::new(0);
		let window = Duration::from_secs(30);
		live.push(row(0, 0, 0, 2_000), window);
		live.end();
		live.clear();
		let snapshot = live.window();
		assert!(snapshot.ended);
		assert!(snapshot.segments.is_empty());
	}

	// A cut freezes the listed rows: later records, trims, resets, and failures are refused, and
	// the window reads as ended. One that failed first keeps its failure.
	#[test]
	fn a_cut_window_keeps_what_it_listed() {
		let live = Producer::new(0);
		let window = Duration::from_secs(30);
		live.push(row(0, 0, 0, 2_000), window);
		live.push(row(1, 1, 2_000, 2_000), window);
		live.cut();
		live.push(row(2, 2, 4_000, 2_000), window);
		live.clear();
		live.fail(crate::Error::IncompleteRecording);
		let snapshot = live.window();
		assert!(snapshot.ended);
		assert!(snapshot.failed.is_none());
		let segments: Vec<_> = snapshot.segments.iter().map(|row| row.segment).collect();
		assert_eq!(segments, [0, 1]);

		let failed = Producer::new(0);
		failed.fail(crate::Error::IncompleteRecording);
		failed.cut();
		assert!(failed.failure().is_some());
	}

	#[test]
	fn window_evicts_and_advances_sequence() {
		let live = Producer::new(0);
		let window = Duration::from_secs(4);
		for i in 0..6u64 {
			live.push(row(i, i, i * 2_000, 2_000), window);
		}

		let snapshot = live.window();
		// Segments still cover >= 4s after eviction, and the sequence is the first listed
		// segment's number.
		assert!(snapshot.sequence > 0);
		let span: Duration = snapshot.segments.iter().map(|s| s.duration).sum();
		assert!(span >= Duration::from_secs(4));
		assert_eq!(snapshot.segments.first().unwrap().segment, snapshot.sequence);
	}

	#[test]
	fn a_reset_clears_rows_before_the_next_segment() {
		let live = Producer::new(0);
		live.push(row(4, 4, 8_000, 2_000), Duration::from_secs(10));
		live.clear();
		live.push(row(10, 10, 20_000, 2_000), Duration::from_secs(10));

		let snapshot = live.window();
		assert_eq!(snapshot.sequence, 10);
		assert_eq!(
			snapshot.segments.iter().map(|row| row.segment).collect::<Vec<_>>(),
			vec![10]
		);
	}

	#[test]
	fn rows_and_the_init_groups() {
		let live = Producer::new(0);
		let window = Duration::from_secs(30);
		assert!(live.init_groups().is_empty());
		live.push(row(0, 0, 0, 1_000), window);
		assert_eq!(live.init_groups(), [0], "a listed row's successor already started");
		live.push(
			Row {
				stop: true,
				..row(1, 1, 1_000, 0)
			},
			window,
		);

		let tag = tag("video.hls", b"");
		assert_eq!(live.row(&tag, 0).unwrap().groups, super::super::grid::Groups::one(0));
		assert_eq!(live.row(&tag, 7), None, "unknown segments miss");
		assert_eq!(live.row("00000000", 0), None, "another record track's numbering misses");
		assert_eq!(live.init_groups(), [0], "a stop holds no media");
		live.push(row(2, 1, 1_000, 1_000), window);
		// Only the stop after it bounds group 2, which the row says before the stop is listed.
		live.push(
			Row {
				complete: false,
				..row(3, 2, 2_000, 1_000)
			},
			window,
		);
		assert_eq!(
			live.init_groups(),
			[1, 2],
			"a group only a stop bounds may be open, so a complete one goes first"
		);
		live.push(
			Row {
				stop: true,
				..row(4, 3, 3_000, 0)
			},
			window,
		);
		assert_eq!(live.init_groups(), [1, 2]);
	}

	#[test]
	fn backwards_jump_resets_the_window() {
		let live = Producer::new(0);
		let window = Duration::from_secs(30);
		live.push(row(0, 0, 10_000, 2_000), window);
		live.push(row(1, 1, 12_000, 2_000), window);
		live.push(row(2, 2, 1_000, 2_000), window); // restart: pts rewound

		let snapshot = live.window();
		assert_eq!(snapshot.segments.len(), 1, "the window restarted at the new row");
		assert_eq!(snapshot.segments[0].segment, 2);

		// A segment number that rewinds (a restarted publisher) resets the same way.
		live.push(row(0, 0, 2_000, 2_000), window);
		assert_eq!(live.window().segments.len(), 1);
		assert_eq!(live.state.read().resets, 2);
	}

	#[test]
	fn cursor_walks_segments() {
		let live = Producer::new(0);
		let window = Duration::from_secs(30);
		live.push(row(0, 0, 0, 2_000), window);
		live.push(row(1, 1, 2_000, 2_000), window);

		let (0, Next::Ready(first)) = next_at(&live.state.read(), (0, 0)).unwrap() else {
			panic!("expected a segment");
		};
		assert_eq!(first.segment, 0);
		let next = |segment| (0, segment);
		let (1, Next::Ready(second)) = next_at(&live.state.read(), next(1)).unwrap() else {
			panic!("expected a segment");
		};
		assert_eq!(second.segment, 1);
		assert!(
			matches!(next_at(&live.state.read(), next(2)).unwrap().1, Next::Pending),
			"nothing further while live"
		);

		live.end();
		assert!(matches!(next_at(&live.state.read(), next(2)).unwrap().1, Next::Done));
	}

	#[test]
	fn recording_across_a_long_pause_keeps_only_a_window_of_media() {
		let live = Producer::new(0);
		let window = Duration::from_secs(4);
		let resume = MAX_SEGMENTS as u64 + 10;
		live.push(row(0, 0, 0, 2_000), window);
		for i in 1..resume {
			live.push(
				Row {
					stop: true,
					groups: Default::default(),
					..row(i, i, i * 2_000, 2_000)
				},
				window,
			);
		}
		live.push(row(resume, 1, resume * 2_000, 2_000), window);
		assert_eq!(live.window().sequence, resume - 1);
		assert!(matches!(next_at(&live.state.read(), (0, 0)), Ok((0, Next::Ready(r))) if r.segment == 0));
		live.push(row(resume + 1, 2, (resume + 1) * 2_000, 2_000), window);
		assert!(matches!(
			next_at(&live.state.read(), (0, 0)),
			Err(crate::Error::RecordingLagged)
		));
		assert!(
			matches!(next_at(&live.state.read(), (0, 1)), Ok((at, Next::Ready(r))) if at == resume && r.segment == resume)
		);
	}

	#[test]
	fn cursors_refuse_lost_rows_and_resets() {
		let live = Producer::new(0);
		// Two rows cover the window, so a third evicts the first.
		let window = Duration::from_secs(4);
		for segment in 5..8 {
			live.push(row(segment, segment, segment * 2_000, 2_000), window);
		}
		// One cursor consumed the evicted row, another has not read anything yet.
		assert!(matches!(
			next_at(&live.state.read(), (0, 0)),
			Err(crate::Error::RecordingLagged)
		));
		assert!(matches!(next_at(&live.state.read(), (0, 1)), Ok((_, Next::Ready(..)))));
		live.push(row(8, 8, 16_000, 2_000), window);
		assert!(matches!(
			next_at(&live.state.read(), (0, 1)),
			Err(crate::Error::RecordingLagged)
		));
		assert!(matches!(next_at(&live.state.read(), (0, 3)), Ok((_, Next::Ready(..)))));
		assert!(matches!(next_at(&live.state.read(), (0, 4)), Ok((_, Next::Pending))));
		live.clear();
		live.push(row(0, 0, 0, 2_000), window);
		assert!(matches!(
			next_at(&live.state.read(), (0, 4)),
			Err(crate::Error::RecordingLagged)
		));
		assert!(matches!(next_at(&live.state.read(), (1, 4)), Ok((_, Next::Ready(..)))));
	}

	#[test]
	fn tags_tell_tracks_apart() {
		assert_ne!(tag("video.hls", b""), tag("video2.hls", b""));
		assert_ne!(tag("video.hls", b"a"), tag("video.hls", b"b"));
		// The separator keeps a name's tail from passing for a config's head.
		assert_ne!(tag("video.hls", b"x"), tag("video.hlsx", b""));
		assert_eq!(tag("video.hls", b"").len(), 11);
		// Edges on other releases derive the same URLs: the first 4 bytes of SHA-256("video.hls\0a").
		assert_eq!(tag("video.hls", b"a"), "r9-93317179");
		assert!(tag("a.b/c", b"")[3..].chars().all(|c| c.is_ascii_hexdigit()));
	}

	/// A tag leads with the rules that cut its segments, so another rules' tag is refused at once
	/// while one of these rules still waits to be indexed.
	#[test]
	#[cfg(feature = "server")]
	fn a_tag_names_its_rules() {
		let current = tag("video.hls", b"");
		assert!(current.starts_with(&format!("r{}-", super::super::grid::RULES)));
		assert!(super::current(&current));
		assert!(super::current(&cut(&current, Some(3), Duration::from_secs(1))));
		let older = format!("r{}-{}", super::super::grid::RULES - 1, &current[3..]);
		for other in [&older, "0123abcd", "r-0123abcd", "rx-0123abcd", ""] {
			assert!(!super::current(other), "{other}");
		}
	}
}
