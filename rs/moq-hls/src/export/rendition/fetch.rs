//! Fetching a segment's groups on demand and cutting them into parts.

use std::sync::{Arc, Weak};
use std::task::{Poll, ready};

use bytes::Bytes;
use moq_mux::container::fmp4::Muxer;

use super::super::{Sources, grid, segments};
use super::Rendition;
use super::read::{GroupRead, GroupReading, GroupTrack, Span};
use crate::Result;

/// A segment's run, track tag, number, and first group: a restart or a reset window reuses tags
/// and numbers for other groups, whose requests must never join this fetch. Then whether it asks
/// [ahead](Rendition::share).
pub(super) type FetchKey = (Option<Arc<str>>, Arc<str>, u64, Option<u64>, bool);

impl Rendition {
	/// Fetch and transmux the segment a [`Resource::Segment`](super::super::Resource::Segment) URL names.
	///
	/// Fetches every group the segment holds on this rendition (an audio segment packs many
	/// short groups) and cuts them into its [parts](Self::parts), back to back. A segment that left
	/// the playlist window stays served for its duration plus that of the longest playlist that
	/// listed it, then is found by number in the recording again, as a [`vod`](Self::vod) playlist
	/// lists it. `None` when neither holds it, it is a gap, or any group is unavailable. A metadata-only
	/// listing can outlive the publisher without ever caching the payload. After End or Restart,
	/// only the bound identity's retained media can satisfy the request. A denied referenced
	/// broadcast returns its authorization error even when the requested row is absent.
	///
	/// Only the current run's URLs are served: `None` when `id` names another
	/// [generation](super::super::Broadcaster::set_generation), since a restart reuses segment numbers
	/// and another run's URL would name different bytes.
	///
	/// Concurrent requests through this method and [`parts`](Self::parts) share one group fetch and one cut.
	pub async fn segment(self: &Arc<Self>, id: &segments::Id) -> Result<Option<Bytes>> {
		Ok(self.segment_with_sources(id).await?.map(|(body, _)| body))
	}

	/// [`segment`](Self::segment) and the source of the groups muxed into it.
	pub(crate) async fn segment_with_sources(self: &Arc<Self>, id: &segments::Id) -> Result<Option<(Bytes, Sources)>> {
		if self.kind == super::Kind::Text {
			return self.text_segment(id).await;
		}
		let parts = match self.share(id, true, false)? {
			Some(parts) => Some(parts),
			None => self.recorded(id).await?,
		};
		let Some(mut parts) = parts else {
			return Ok(None);
		};
		// The cut ends unavailable if a generation change while fetching swapped the rows.
		let body = kio::wait(|waiter| parts.poll_whole(waiter)).await?;
		Ok(body.map(|body| (body, parts.owner().sources())))
	}

	pub(crate) async fn text_segment(&self, id: &segments::Id) -> Result<Option<(Bytes, Sources)>> {
		let owner = self
			.lineage()
			.into_iter()
			.find(|rendition| rendition.live.serves(&id.tag, id.at));
		let owner = owner.as_deref().unwrap_or(self);
		owner.authorize()?;
		if owner.media.is_minted() || owner.generation().as_deref() != id.generation.as_deref() {
			return Ok(None);
		}
		let segments::At::Sequence(segment) = id.at;
		let Some(row) = owner.live.row(&id.tag, segment) else {
			return Ok(None);
		};
		let mut read = super::text::Read::default();
		let body = kio::wait(|waiter| read.poll(owner, &row, waiter)).await?;
		Ok(body.map(|body| (body, owner.sources())))
	}

	/// Cut one fixed-time LL-HLS part from the segment named by `id`.
	///
	/// The groups are fetched only for this request. A completed part is immutable, so concurrent
	/// requests share the same in-flight cut and a CDN can cache the URL for the listing window.
	#[cfg(feature = "server")]
	pub(crate) async fn part_with_sources(
		self: &Arc<Self>,
		id: &segments::Id,
		part: usize,
	) -> Result<Option<(Bytes, Sources)>> {
		let Some(mut parts) = self.share(id, false, true)? else {
			return Ok(None);
		};
		let sources = parts.sources();
		let mut index = 0;
		loop {
			match kio::wait(|waiter| parts.poll_cut(waiter)).await? {
				Cutting::Part(value) => {
					if index == part {
						return Ok(Some((value.bytes, sources)));
					}
					index += 1;
				}
				Cutting::Whole(_) | Cutting::Unavailable => return Ok(None),
			}
		}
	}

	/// The parts of the segment `id` names, as [`segment`](Self::segment) cuts them, so a player
	/// can start on a segment before it is whole. Each is a CMAF fragment of the frames arriving in
	/// one of the equal windows, of at most half a second, that the segment splits into. A window
	/// no frame arrives in has no part.
	///
	/// Unlike [`segment`](Self::segment), the segment may still be open: its parts are cut as its
	/// groups arrive, once the grid has placed its first group and proved where it starts, so every
	/// edge cuts the same bytes. `None` when the window neither lists it nor has it open, and did not
	/// list it recently enough for [`segment`](Self::segment) to serve it without the recording. The
	/// cursor fails with [`SegmentUnavailable`](crate::Error::SegmentUnavailable) once no more of it will
	/// be served: a group is gone, or the segment was cut short or never listed. A segment cut short
	/// by a reconfigure still serves the parts cut before its cut under its original URL.
	pub fn parts(self: &Arc<Self>, id: &segments::Id) -> Result<Option<segments::Parts>> {
		if self.kind == super::Kind::Text {
			return Ok(None);
		}
		self.share(id, false, false)
	}

	/// The shared cut of the segment `id` names, owned by whichever identity in this one's lineage
	/// serves it; with `listed`, only a segment the window lists. `ahead` asks for all an open
	/// segment's groups at once, for a caller that reads on until it has what it wants: a client
	/// that stops reading a streamed segment would never end that request.
	pub(crate) fn share(
		self: &Arc<Self>,
		id: &segments::Id,
		listed: bool,
		ahead: bool,
	) -> Result<Option<segments::Parts>> {
		// A predecessor's segments still served, its cut among them, are muxed under its config. A
		// config that returns gets its tag back, but the identities' segment numbers never overlap.
		let owner = self
			.lineage()
			.into_iter()
			.find(|rendition| match listed {
				true => rendition.live.holds(&id.tag, id.at),
				false => rendition.live.serves(&id.tag, id.at),
			})
			.unwrap_or_else(|| self.clone());
		let Some(mut fetch) = owner.fetch_own(id, listed)? else {
			return Ok(None);
		};
		let listed = fetch.listed();
		fetch.ahead = ahead && !listed;
		// Each request authorized and matched the run above.
		Ok(Some(segments::Parts::new(owner.coalesce(id, fetch), listed)))
	}

	/// [`parts`](Self::parts), or those of a segment only the recording holds, and the source of
	/// the groups cut into them.
	#[cfg(feature = "server")]
	pub(crate) async fn parts_with_sources(
		self: &Arc<Self>,
		id: &segments::Id,
	) -> Result<Option<(segments::Parts, Sources)>> {
		let parts = match self.share(id, false, false)? {
			Some(parts) => Some(parts),
			None => self.recorded(id).await?,
		};
		Ok(parts.map(|parts| {
			let sources = parts.owner().sources();
			(parts, sources)
		}))
	}

	/// The cut of `fetch`'s segment already under way, else `fetch` itself, shared with every later
	/// request for the segment until the last one reading it drops. A cut that failed is retried.
	pub(super) fn coalesce(self: &Arc<Self>, id: &segments::Id, fetch: Fetch) -> Arc<SharedCut> {
		let key = (
			id.generation.as_deref().map(Arc::from),
			Arc::from(id.tag.as_str()),
			fetch.segment(),
			fetch.first(),
			fetch.ahead,
		);
		let mut cuts = self.cuts.lock().expect("cuts lock poisoned");
		if let Some(cut) = cuts.get(&key).and_then(Weak::upgrade)
			&& !cut.as_ref().borrow().failed()
			&& !(fetch.listed() && cut.as_ref().borrow().unavailable())
		{
			return cut;
		}
		// Forget the cuts nobody reads any more, so the map holds only those under way.
		cuts.retain(|_, cut| cut.strong_count() > 0);
		let cut: Arc<SharedCut> = Arc::new(Cut::new(self.clone(), fetch, key.0.clone()));
		cuts.insert(key, Arc::downgrade(&cut));
		cut
	}

	/// Ready once the window lists the segment `id` names, or never will: it lists a later
	/// segment of that track, stops listing, or `id` names another generation. A server that just
	/// started following a broadcast indexes its renditions one by one, so a URL another server
	/// listed may name a segment this one has yet to index. Bounding the wait is the caller's
	/// policy.
	#[cfg(feature = "server")]
	#[kio::wrapper]
	pub(crate) fn poll_indexed(&self, waiter: &kio::Waiter, id: &segments::Id) -> Poll<()> {
		self.poll_media(waiter);
		if self.media.is_minted() {
			return Poll::Ready(());
		}
		if self.generation().as_deref() != id.generation.as_deref() {
			return Poll::Ready(());
		}
		// A predecessor's segment still served is indexed, as `segment` finds it, and one
		// still listing may index it yet.
		for rendition in self.lineage() {
			if rendition.live.poll_holds(waiter, &id.tag, id.at).is_ready() {
				return Poll::Ready(());
			}
		}
		self.live.poll_indexed(waiter, &id.tag, id.at)
	}

	/// The fetch of the segment `id` names among this identity's own rows, or, unless `listed`,
	/// its open segment or a cut segment's original tag; see [`parts`](Self::parts).
	fn fetch_own(&self, id: &segments::Id, listed: bool) -> Result<Option<Fetch>> {
		self.authorize()?;
		if self.media.is_minted() {
			return Ok(None);
		}
		if self.generation().as_deref() != id.generation.as_deref() {
			return Ok(None);
		}
		let segments::At::Sequence(segment) = id.at;
		if let Some(row) = self.live.row(&id.tag, segment) {
			return Ok(Some(Fetch::new(row)));
		}
		if listed {
			return Ok(None);
		}
		if let Some(open) = self.live.open(&id.tag, segment) {
			return Ok(Some(Fetch::open(open.tag, open.segment, open.pts, open.groups)));
		}
		Ok(self.live.cut_row(&id.tag, segment).map(Fetch::cut))
	}
}

/// Fetches a segment's groups on a rendition and cuts them into parts; see [`Rendition::segment`].
pub(crate) struct Fetch {
	plan: Plan,
	state: Fetching,
	/// Whether one request asks for every group of an open segment, the ones still to come among
	/// them.
	ahead: bool,
	/// Set when only sizing the row: each frame is counted and dropped as it is read, never
	/// decoded or kept for a part.
	sizing: Option<Size>,
	/// Every part cut so far, in order, kept so each reader reads them by index whenever it
	/// polls.
	parts: Vec<moq_mux::container::fmp4::Part>,
}

/// What a [`Fetch`] cut next.
pub(crate) enum Cutting {
	/// The next part, in order.
	Part(moq_mux::container::fmp4::Part),
	/// Every part is cut: back to back, they are the segment, joined once for every reader.
	Whole(#[cfg_attr(not(feature = "server"), expect(dead_code, reason = "ranges slice it"))] Bytes),
	/// No more of the segment can be served: it is a stop, a group is gone, or an open segment
	/// was never listed under its tag. The parts already cut stay valid.
	Unavailable,
}

/// The groups a [`Fetch`] reads.
enum Plan {
	/// A listed row: its groups are final, and its last part ends where it says.
	Row(segments::Row),
	/// The segment still open on the track tagged `tag`, its groups so far: more arrive as the
	/// grid places them, until the window lists it.
	Open {
		tag: Arc<str>,
		segment: u64,
		pts: moq_net::Timestamp,
		groups: grid::Groups,
	},
	/// An open segment listed only cut short, under another tag (see [`segments::cut`]): its
	/// groups are final, but the part its cut ends may differ from what its own tag would have
	/// cut there, so only the parts before it are served under its own tag.
	Cut(segments::Row),
}

/// Where a [`Plan`]'s next group is.
pub(super) enum Next {
	/// The group starting here.
	Group(u64),
	/// Every group was read.
	Done,
	/// The segment won't be listed as read so far.
	Gone,
}

impl Plan {
	fn segment(&self) -> u64 {
		match self {
			Self::Row(row) | Self::Cut(row) => row.segment,
			Self::Open { segment, .. } => *segment,
		}
	}

	/// Whether the window listed the segment, so its groups are final.
	fn listed(&self) -> bool {
		!matches!(self, Self::Open { .. })
	}

	fn groups(&self) -> &grid::Groups {
		match self {
			Self::Row(row) | Self::Cut(row) => &row.groups,
			Self::Open { groups, .. } => groups,
		}
	}

	fn part_start(&self) -> moq_net::Timestamp {
		match self {
			Self::Row(row) | Self::Cut(row) => row.pts,
			Self::Open { pts, .. } => *pts,
		}
	}

	/// The group at `index`, waiting for an open segment to place it, list itself, or go.
	fn poll_group(&mut self, waiter: &kio::Waiter, live: &segments::Producer, index: usize) -> Poll<Next> {
		loop {
			if let Some(start) = self.groups().get(index) {
				return Poll::Ready(Next::Group(start));
			}
			if self.listed() {
				return Poll::Ready(Next::Done);
			}
			if ready!(self.poll_window(waiter, live, index)) {
				return Poll::Ready(Next::Gone);
			}
		}
	}

	/// Follow an open segment through the window, `read` of its groups read: ready once it holds
	/// more groups or is listed, and `true` once it won't be listed as read, as when a publisher
	/// takes the broadcast over mid-segment.
	fn poll_window(&mut self, waiter: &kio::Waiter, live: &segments::Producer, read: usize) -> Poll<bool> {
		let Self::Open {
			tag,
			segment,
			pts,
			groups,
		} = self
		else {
			return Poll::Ready(false);
		};
		let opened = ready!(live.poll_open(waiter, tag, *segment, groups.len()));
		// What the window lists must start with the groups read, else they are another
		// segment's, as a reset window renumbers them.
		let prefix = groups.prefix(read).to_vec();
		*self = match opened {
			segments::Opened::Groups(more) if more.prefix(read) == prefix => Self::Open {
				tag: tag.clone(),
				segment: *segment,
				pts: *pts,
				groups: more,
			},
			segments::Opened::Listed(row) if row.groups.prefix(read) == prefix => Self::Row(row),
			segments::Opened::Cut(row) if row.groups.prefix(read) == prefix => Self::Cut(row),
			_ => return Poll::Ready(true),
		};
		Poll::Ready(false)
	}
}

/// What a sizing [`Fetch`] counted so far, of the frames as its groups carry them.
#[derive(Default)]
pub(super) struct Size {
	pub(super) frames: usize,
	pub(super) bytes: usize,
}

#[expect(
	clippy::large_enum_variant,
	reason = "one per segment request, and the reading variant is the working state"
)]
enum Fetching {
	Start,
	Track {
		binding: Arc<moq_mux::Binding>,
		epoch: u64,
	},
	Groups {
		_binding: Arc<moq_mux::Binding>,
		epoch: u64,
		source: GroupTrack,
		muxer: Muxer,
		/// Every group's frames, cut into parts as they are read, so duration inference sees each
		/// frame's true successor whichever group holds it.
		cut: moq_mux::container::fmp4::Parts,
		/// One subscription to the segment's groups, delivered oldest first. An open segment's has
		/// no end until the segment is listed. `None` on an untimed track, or for a client reading
		/// an open segment, which look each group up as the grid places it.
		span: Option<Span>,
		/// Whether `span` still has no end.
		endless: bool,
		/// How many of the plan's groups were read or are being read.
		next: usize,
		group: Option<GroupRead>,
		/// Where the newest group read ends, as its GROUP_END says.
		declared: Option<moq_net::Timestamp>,
	},
	/// Every group was read: the parts back to back are the segment, joined once. A sizing
	/// fetch keeps no parts.
	Whole(Bytes),
	/// No more of the segment will be served: it is a stop, a group is gone, or an open segment
	/// was never listed under its tag. The parts already cut stay valid.
	Unavailable,
	/// Reading failed, so a new request fetches afresh. Never changed once stored, so a panic
	/// can't leave it half-written, and the cursors holding a fetch stay unwind-safe.
	Failed(std::panic::AssertUnwindSafe<crate::Error>),
}

/// How far [`Fetch::poll_groups`] got.
enum Reached {
	/// A part is cut.
	Cut,
	/// Every group was read.
	Whole,
	/// It is a stop, or its media is gone.
	Missing,
}

impl Fetch {
	pub(crate) fn new(row: segments::Row) -> Self {
		Self::plan(Plan::Row(row))
	}

	fn plan(plan: Plan) -> Self {
		Self {
			plan,
			state: Fetching::Start,
			ahead: false,
			sizing: None,
			parts: Vec::new(),
		}
	}

	/// The segment numbered `segment` and still open on the track tagged `tag`, its groups so far.
	pub(crate) fn open(tag: Arc<str>, segment: u64, pts: moq_net::Timestamp, groups: grid::Groups) -> Self {
		Self::plan(Plan::Open {
			tag,
			segment,
			pts,
			groups,
		})
	}

	/// `row`, listed cut short under another tag than the one it opened under; see [`Plan::Cut`].
	pub(crate) fn cut(row: segments::Row) -> Self {
		Self::plan(Plan::Cut(row))
	}

	/// A fetch that only sizes the row; see [`poll_size`](Self::poll_size).
	pub(crate) fn sizing(row: segments::Row) -> Self {
		Self {
			sizing: Some(Size::default()),
			..Self::new(row)
		}
	}

	/// Whether this fetch only sizes the row.
	pub(crate) fn sizes(&self) -> bool {
		self.sizing.is_some()
	}

	/// After a pending poll, only a group already in hand can be waiting for more frames.
	/// A span lookup or a retry still looking for a copy says nothing about whether it is open.
	pub(crate) fn waiting_group(&self) -> Option<u64> {
		let Fetching::Groups { group: Some(read), .. } = &self.state else {
			return None;
		};
		matches!(read.state, GroupReading::Reading { .. }).then_some(read.sequence)
	}

	/// The listed row fetched.
	pub(crate) fn row(&self) -> &segments::Row {
		match &self.plan {
			Plan::Row(row) | Plan::Cut(row) => row,
			#[expect(clippy::panic, reason = "only listed segments have callers requesting their row")]
			Plan::Open { .. } => panic!("an open segment has no row yet"),
		}
	}

	/// The segment's number.
	pub(crate) fn segment(&self) -> u64 {
		self.plan.segment()
	}

	/// Whether the window listed the segment.
	pub(crate) fn listed(&self) -> bool {
		matches!(self.plan, Plan::Row(_))
	}

	/// The first group the segment holds.
	pub(crate) fn first(&self) -> Option<u64> {
		self.plan.groups().first()
	}

	/// Whether the fetch failed, so a new request should fetch afresh.
	fn failed(&self) -> bool {
		matches!(self.state, Fetching::Failed(_))
	}

	/// How many parts were cut, and whether the fetch ended: what a poll that made progress changed.
	fn progress(&self) -> (usize, bool) {
		let ended = matches!(
			self.state,
			Fetching::Whole(_) | Fetching::Unavailable | Fetching::Failed(_)
		);
		(self.parts.len(), ended)
	}

	/// The row's media, its parts back to back, or `None` when it is a stop or its media is gone.
	pub(crate) fn poll(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Result<Option<Bytes>>> {
		self.poll_whole(rendition, waiter, 0)
	}

	/// The segment from part `from` on, its parts back to back, once every part is cut, or `None`
	/// when no more of it will be served.
	fn poll_whole(&mut self, rendition: &Rendition, waiter: &kio::Waiter, from: usize) -> Poll<Result<Option<Bytes>>> {
		loop {
			if let Some(whole) = self.whole(from) {
				return Poll::Ready(whole);
			}
			ready!(self.poll_advance(rendition, waiter));
		}
	}

	/// [`poll_whole`](Self::poll_whole), once the fetch ended, without reading further.
	fn whole(&self, from: usize) -> Option<Result<Option<Bytes>>> {
		match &self.state {
			Fetching::Whole(body) => {
				let skip = self.parts[..from.min(self.parts.len())]
					.iter()
					.map(|part| part.bytes.len())
					.sum::<usize>();
				Some(Ok(Some(body.slice(skip..))))
			}
			Fetching::Unavailable => Some(Ok(None)),
			Fetching::Failed(err) => Some(Err(err.0.clone())),
			_ => None,
		}
	}

	/// Part `index`, cutting it if it is the next, or how the segment ended before it. An empty
	/// segment is unavailable.
	pub(crate) fn poll_part(
		&mut self,
		rendition: &Rendition,
		waiter: &kio::Waiter,
		index: usize,
	) -> Poll<Result<Cutting>> {
		loop {
			if let Some(cutting) = self.cutting(index) {
				return Poll::Ready(cutting);
			}
			ready!(self.poll_advance(rendition, waiter));
		}
	}

	/// [`poll_part`](Self::poll_part), once part `index` is cut or the fetch ended, without reading
	/// further.
	fn cutting(&self, index: usize) -> Option<Result<Cutting>> {
		if let Some(part) = self.parts.get(index) {
			return Some(Ok(Cutting::Part(part.clone())));
		}
		match &self.state {
			Fetching::Whole(body) => Some(Ok(Cutting::Whole(body.clone()))),
			Fetching::Unavailable => Some(Ok(Cutting::Unavailable)),
			Fetching::Failed(err) => Some(Err(err.0.clone())),
			_ => None,
		}
	}

	/// Read on until a part is cut or the fetch ends.
	fn poll_advance(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<()> {
		debug_assert!(!self.sizes(), "a sizing fetch keeps no frames");
		self.state = match ready!(self.poll_groups(rendition, waiter)) {
			Ok(Reached::Cut) => return Poll::Ready(()),
			Ok(Reached::Missing) => Fetching::Unavailable,
			Ok(Reached::Whole) => match self.finish(rendition) {
				Ok(state) => state,
				Err(err) => Fetching::Failed(std::panic::AssertUnwindSafe(err)),
			},
			Err(err) => Fetching::Failed(std::panic::AssertUnwindSafe(err)),
		};
		Poll::Ready(())
	}

	/// Cut the last part once every group was read, ending it where the plan says, and join the
	/// parts into the segment.
	fn finish(&mut self, rendition: &Rendition) -> Result<Fetching> {
		let Fetching::Groups {
			epoch,
			muxer,
			cut,
			declared,
			..
		} = std::mem::replace(&mut self.state, Fetching::Unavailable)
		else {
			unreachable!("read every group");
		};
		let row = match &self.plan {
			Plan::Row(row) => row,
			// The part its cut ends is the cut's own.
			Plan::Cut(_) => return Ok(Fetching::Unavailable),
			Plan::Open { .. } => unreachable!("an open segment reads until it is listed"),
		};
		// The last presented sample has no successor to time it, so the segment ends where its
		// last group's GROUP_END says, else where the next group starts, unless its codec or a
		// duration marker times it. Read from the group itself, the end is the same on every edge
		// whether it arrived before or after the next group.
		let content = row
			.content
			.and_then(|content| moq_net::Timestamp::from_micros(content.as_micros() as u64).ok());
		self.parts.extend(cut.finish(row.duration, declared.or(content))?);
		if self.parts.is_empty() {
			return Ok(Fetching::Unavailable);
		}
		#[cfg(feature = "_bench")]
		crate::bench::FRAGMENTS.with(|n| n.set(n.get() + 1));
		// Inline codec metadata was already decoded from these completed groups.
		// Reuse it instead of fetching a newer, possibly unfinished group.
		if let Some(bytes) = muxer.init()? {
			rendition.cache_init(epoch, bytes);
		}
		// Joined once, each part then a slice of the segment, so readers share one copy.
		let mut body = bytes::BytesMut::with_capacity(self.parts.iter().map(|part| part.bytes.len()).sum());
		for part in &self.parts {
			body.extend_from_slice(&part.bytes);
		}
		let body = body.freeze();
		let mut offset = 0;
		for part in &mut self.parts {
			let len = part.bytes.len();
			part.bytes = body.slice(offset..offset + len);
			offset += len;
		}
		rendition.serve(body.len(), row.duration);
		Ok(Fetching::Whole(body))
	}

	/// The bytes a [`sizing`](Self::sizing) fetch's groups carry, without decoding them, or
	/// `None` when it is a stop or its media is gone. Keeps no segment-wide accumulation.
	pub(crate) fn poll_size(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Result<Option<usize>>> {
		let result = ready!(self.poll_groups(rendition, waiter)).map(|read| {
			let size = self.sizing.as_ref().expect("a sizing fetch");
			(matches!(read, Reached::Whole) && size.frames > 0).then_some(size.bytes)
		});
		self.state = match &result {
			Ok(Some(_)) => Fetching::Whole(Bytes::new()),
			Ok(None) => Fetching::Unavailable,
			Err(err) => Fetching::Failed(std::panic::AssertUnwindSafe(err.clone())),
		};
		Poll::Ready(result)
	}

	/// Read the plan's groups, cutting or counting their frames, until a part is cut or every
	/// group was read.
	fn poll_groups(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Result<Reached>> {
		let plan = &mut self.plan;
		loop {
			match &mut self.state {
				Fetching::Start => {
					let binding = rendition.authorize()?;
					// Read the run before resolving the row (see `restart`), so an init decoded from
					// its groups is never cached for a run that started while they were being fetched.
					let epoch = rendition.run().epoch;
					if let Plan::Row(row) = plan
						&& row.stop
					{
						return Poll::Ready(Ok(Reached::Missing));
					}
					// A segment must be served whole. If its group span exceeds the safety cap (a
					// publisher grouping far finer than its interval), 404 rather than silently
					// truncating it to a segment shorter than its advertised duration. The live window
					// lists such a segment as a gap instead, so only a row from elsewhere reaches this.
					if plan.groups().len() as u64 > rendition.max_groups() {
						tracing::warn!(
							groups = ?plan.groups(),
							"segment spans more groups than one request fetches; refusing to truncate"
						);
						return Poll::Ready(Ok(Reached::Missing));
					}
					self.state = Fetching::Track { binding, epoch };
				}
				Fetching::Track { binding, epoch } => {
					#[cfg(feature = "_bench")]
					ready!(crate::bench::poll_range(waiter));
					let Some(source) = ready!(rendition.media.poll_group_track(binding, waiter, false))? else {
						return Poll::Ready(Ok(Reached::Missing));
					};
					let groups = plan.groups();
					let (Some(first), Some(last)) = (groups.first(), groups.last()) else {
						return Poll::Ready(Ok(Reached::Missing));
					};
					// One request for the segment, rather than a round trip per group. An untimed copy
					// can't tell the keys between groups from lost ones, so a span there asks upstream
					// about each gap. Looking up each group alone crosses none.
					let span = (source.timed && (plan.listed() || self.ahead)).then(|| {
						#[cfg(feature = "_bench")]
						crate::bench::RANGES.with(|n| {
							let (ranges, groups) = n.get();
							n.set((ranges + 1, groups + plan.groups().len()));
						});
						source.span(first, plan.listed().then_some(last))
					});
					let muxer = rendition.muxer()?;
					let cut = muxer.parts(plan.segment(), plan.part_start(), rendition.part_step())?;
					self.state = Fetching::Groups {
						_binding: binding.clone(),
						epoch: *epoch,
						source,
						muxer,
						cut,
						span,
						endless: !plan.listed(),
						next: 0,
						group: None,
						declared: None,
					};
				}
				Fetching::Groups {
					epoch,
					source,
					muxer,
					cut,
					span,
					endless,
					next,
					group,
					declared,
					..
				} => {
					let broadcast = &source.broadcast;
					// A group of an open segment may never arrive or end once it is cut short, so its
					// window is watched while waiting for either.
					if !plan.listed()
						&& let Poll::Ready(gone) = plan.poll_window(waiter, &rendition.live, *next)
					{
						if gone {
							return Poll::Ready(Ok(Reached::Missing));
						}
						continue;
					}
					// Listed with groups still owed: the next segment's groups are not this one's to ask for.
					if *endless
						&& plan.listed() && (group.is_some() || *next < plan.groups().len())
						&& let (Some(span), Some(first), Some(last)) =
							(span.as_mut(), plan.groups().first(), plan.groups().last())
					{
						span.end_at(first, last);
						*endless = false;
					}
					let read = match group {
						Some(read) => read,
						None => {
							let sequence = match ready!(plan.poll_group(waiter, &rendition.live, *next)) {
								Next::Group(sequence) => sequence,
								Next::Done => return Poll::Ready(Ok(Reached::Whole)),
								Next::Gone => return Poll::Ready(Ok(Reached::Missing)),
							};
							if plan.groups().len() as u64 > rendition.max_groups() {
								tracing::warn!(
									segment = plan.segment(),
									"open segment spans more groups than one request fetches; abandoning it"
								);
								return Poll::Ready(Ok(Reached::Missing));
							}
							let found = match span {
								None => GroupRead::lookup(source, sequence),
								Some(span) => match ready!(span.poll_group(waiter, sequence, broadcast))? {
									Ok(found) => GroupRead::read(source, found),
									Err(miss) => {
										tracing::warn!(
											segment = plan.segment(),
											group = sequence,
											err = %miss,
											"abandoning an advertised segment: a group is unavailable"
										);
										return Poll::Ready(Ok(Reached::Missing));
									}
								},
							};
							*next += 1;
							group.insert(found)
						}
					};
					let sequence = read.sequence;
					let miss = match &mut self.sizing {
						Some(size) => ready!(read.poll_size(waiter, broadcast, size))?.err(),
						None => match ready!(read.poll_parts(waiter, muxer, cut, broadcast))? {
							Ok(Some(parts)) => {
								self.parts.extend(parts);
								// Inline-codec metadata arrives with the first keyframe group. Cache it
								// as soon as a part is cut so reloads wait on the same map rendering uses.
								if let Some(bytes) = muxer.init()? {
									rendition.cache_init(*epoch, bytes);
								}
								return Poll::Ready(Ok(Reached::Cut));
							}
							Ok(None) => None,
							Err(miss) => Some(miss),
						},
					};
					let Some(miss) = miss else {
						*declared = group.take().and_then(|read| read.declared());
						continue;
					};
					tracing::warn!(
						segment = plan.segment(),
						group = sequence,
						err = %miss,
						"abandoning an advertised segment: a group is unavailable"
					);
					return Poll::Ready(Ok(Reached::Missing));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				Fetching::Whole(_) | Fetching::Unavailable | Fetching::Failed(_) => {
					panic!("polled a finished segment fetch")
				}
			}
		}
	}
}

/// One segment's parts as one [`Fetch`] cuts them, shared by every [`segments::Parts`] reading
/// it: whichever reader polls drives the fetch, and every reader waiting wakes once it cuts more.
///
/// It serves only the run its URL named: once the broadcast's generation changes, the rows may
/// have been swapped under the fetch, so every read ends unavailable.
pub(crate) struct Cut {
	rendition: Arc<Rendition>,
	segment: u64,
	/// The generation the URL named.
	generation: Option<Arc<str>>,
	cutter: kio::Bridge<Cutter>,
}

struct Cutter {
	fetch: Fetch,
	/// Polls the fetch with the bridge's waker, held while it waits.
	park: kio::Park,
}

/// Prove thread safety when sharing the cut so neither the weak cache nor a
/// reader has to prove it through the fetch and back into the owning rendition.
pub(crate) type SharedCut = dyn std::borrow::Borrow<Cut> + Send + Sync + std::panic::RefUnwindSafe;

impl Cut {
	fn new(rendition: Arc<Rendition>, fetch: Fetch, generation: Option<Arc<str>>) -> Self {
		Self {
			rendition,
			segment: fetch.segment(),
			generation,
			cutter: kio::Bridge::new(Cutter {
				fetch,
				park: kio::Park::default(),
			}),
		}
	}

	/// The identity whose segment this is.
	pub(crate) fn owner(&self) -> &Arc<Rendition> {
		&self.rendition
	}

	/// Whether the fetch failed, so a new request should fetch afresh.
	fn failed(&self) -> bool {
		self.cutter.lock().fetch.failed()
	}

	/// Whether the fetch ended unavailable, so a newly listed request should fetch afresh.
	fn unavailable(&self) -> bool {
		matches!(self.cutter.lock().fetch.state, Fetching::Unavailable)
	}

	/// Whether the broadcast moved on to another generation than the URL named.
	fn stale(&self) -> bool {
		self.rendition.generation().as_deref() != self.generation.as_deref()
	}

	/// The segment's number.
	pub(crate) fn segment(&self) -> u64 {
		self.segment
	}

	/// Part `index`, cutting it if no reader has yet, or how the cut ended before it.
	pub(crate) fn poll_part(&self, waiter: &kio::Waiter, index: usize) -> Poll<Result<Cutting>> {
		if self.stale() {
			return Poll::Ready(Ok(Cutting::Unavailable));
		}
		let cutting = ready!(self.poll_fetch(
			waiter,
			|fetch| fetch.cutting(index),
			|fetch, rendition, waiter| fetch.poll_part(rendition, waiter, index),
		));
		Poll::Ready(match self.stale() {
			true => Ok(Cutting::Unavailable),
			false => cutting,
		})
	}

	/// The segment from part `from` on, its parts back to back, once every part is cut, or `None`
	/// when no more of it will be served. Every reader shares one copy of the segment.
	pub(crate) fn poll_whole(&self, waiter: &kio::Waiter, from: usize) -> Poll<Result<Option<Bytes>>> {
		if self.stale() {
			return Poll::Ready(Ok(None));
		}
		let whole = ready!(self.poll_fetch(
			waiter,
			|fetch| fetch.whole(from),
			|fetch, rendition, waiter| fetch.poll_whole(rendition, waiter, from),
		));
		Poll::Ready(match self.stale() {
			true => Ok(None),
			false => whole,
		})
	}

	/// What `known` reads of the shared fetch, else `poll` it, waking every other reader waiting
	/// once it cut more or ended.
	fn poll_fetch<T>(
		&self,
		waiter: &kio::Waiter,
		known: impl FnOnce(&Fetch) -> Option<T>,
		poll: impl FnOnce(&mut Fetch, &Rendition, &kio::Waiter) -> Poll<T>,
	) -> Poll<T> {
		self.cutter.poll(waiter, |cutter, cx| {
			let Cutter { fetch, park } = cutter;
			// Answered without the park, which drops on ready the waiter a fetch still reading for
			// another reader registered.
			if let Some(known) = known(fetch) {
				return Poll::Ready(known);
			}
			let before = fetch.progress();
			let result = park.poll(cx, |waiter| poll(fetch, &self.rendition, waiter));
			if fetch.progress() != before {
				// Deferred until the handle unlocks, this reaches every reader registered.
				cx.waker().wake_by_ref();
			}
			result
		})
	}
}
