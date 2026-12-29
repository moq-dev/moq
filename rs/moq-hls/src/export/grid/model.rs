//! Exhaustively place every short stream of groups on the real [`Grid`] as several edges see it:
//! joining at each group, and hearing each group's later frames and GROUP_END before its
//! successor, after it, or never. Edges may only differ in what they have not proved yet:
//!
//! - `EdgeAgreement`: two edges list the same gaps, and the same groups and `EXTINF` for every
//!   segment both know whole, so `EXT-X-MEDIA-SEQUENCE` and every number match.
//! - `GroupNeverSplit`: a group lands in one segment, the same one on every edge.
//! - `NonFinalExtinfBounded`: every slot a later one bounds fits twice the segment length.
//! - `FinalOverrunPreserved`: once the track ends, every group heard since the last rewind is
//!   listed, the final segment running to the content's end however far past the grid.

use std::collections::BTreeMap;
use std::time::Duration;

use klaw::{Disabled, Machine};
use moq_net::Timestamp;

use super::{Grid, Groups, Slot};

/// The segment length, whose slack past each line is 125 ms.
const LENGTH: u64 = 2_000;
/// One gap per skip, so an overrun lists fewer gaps than the slots it covers.
const MAX_GAPS: usize = 1;
/// The most groups a stream holds: enough for an overrun or rewind between two groups and a late
/// join on either side. A fourth takes the search from under a second to 17 in a debug build.
const MAX_GROUPS: usize = 3;

/// Where a group starts, relative to the one before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Step {
	/// On the next line.
	Line,
	/// Within the slack past the next line.
	Slack,
	/// Half a second later, often in the same slot.
	Short,
	/// Off the grid, often containing the next line.
	Across,
	/// Past several lines: an overrun, or a pause, listing more slots than gaps.
	Overrun,
	/// Before it: the publisher restarted its timeline.
	Rewind,
}

impl Step {
	const ALL: [Self; 6] = [
		Self::Line,
		Self::Slack,
		Self::Short,
		Self::Across,
		Self::Overrun,
		Self::Rewind,
	];

	/// The start after one at `prev`, or `None` where a rewind has nowhere to go.
	fn after(self, prev: u64) -> Option<u64> {
		let line = (prev / LENGTH + 1) * LENGTH;
		Some(match self {
			Self::Line => line,
			Self::Slack => line + 60,
			Self::Short => prev + 500,
			Self::Across => prev + 1_700,
			Self::Overrun => prev + 5_300,
			Self::Rewind => prev.checked_sub(2_300)?,
		})
	}
}

/// What a group carries past its keyframe, known only once it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Content {
	/// Its keyframe alone, ending where the next starts.
	Key,
	/// A frame just before its end, which may pass the next line.
	Frame,
	/// A GROUP_END halfway to the next group: its content stops before the next starts.
	Early,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Group {
	start: u64,
	content: Content,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Event {
	/// The first group, at an offset into the first slot.
	First(u64, Content),
	Next(Step, Content),
	/// The track ends, its last group's content running to one step past its start.
	Finish(Step),
}

/// How an edge hears the frames and GROUP_END of each group but the newest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Profile {
	/// Neither: only each successor bounds a group.
	Successor,
	/// Both, before the successor. The newest group's GROUP_END arrives with the track's end:
	/// one heard first that passes the next line closes the final segment at that line, where an
	/// edge without GROUP_END lists it intact
	/// (<https://github.com/moq-dev/moq/issues/12381>).
	Early,
	/// GROUP_END before the successor for every other group, and frames for the rest; the
	/// other GROUP_ENDs arrive after the successor, which ignores them.
	Mixed,
	/// Neither, but each successor's first frame before it is known to hold media, as an edge
	/// reading headers does.
	Next,
	/// [`Early`](Self::Early), also hearing the newest group's GROUP_END before the track's end,
	/// as an edge with GROUP_END does. Left out of [`PROFILES`] until
	/// <https://github.com/moq-dev/moq/issues/12381> is fixed; see
	/// `a_final_group_end_heard_first_diverges`.
	EarlyFinal,
}

const PROFILES: [Profile; 4] = [Profile::Successor, Profile::Early, Profile::Mixed, Profile::Next];

/// A group's frames as the stream lays them out once its end `until` is known.
#[derive(Clone, Copy, Debug)]
struct Laid {
	start: u64,
	/// Its last frame's pts.
	frame: u64,
	/// Its GROUP_END.
	end: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Stream {
	groups: Vec<Group>,
	/// Where the last group's content runs to, once the track ended.
	tail: Option<u64>,
}

/// A slot one edge listed, keyed by the timeline it numbers: a rewind starts a new one.
#[derive(Clone, Debug)]
struct Listed {
	epoch: usize,
	slot: Slot,
	/// Listed by the track's end rather than by a later group or line.
	last: bool,
}

fn ms(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).unwrap()
}

fn millis(at: Timestamp) -> u64 {
	at.as_millis().unwrap() as u64
}

impl Stream {
	/// Each group laid out, the newest only once the track ended.
	fn laid(&self) -> Vec<Laid> {
		let mut laid = Vec::new();
		for (index, group) in self.groups.iter().enumerate() {
			let until = match self.groups.get(index + 1) {
				// A rewound successor bounds nothing: this group stops half a second in.
				Some(next) if next.start > group.start => next.start,
				Some(_) => group.start + 500,
				None => match self.tail {
					Some(tail) => tail,
					None => break,
				},
			};
			let end = match group.content {
				Content::Early => group.start + (until - group.start) / 2,
				_ => until,
			};
			let frame = match group.content {
				Content::Frame if end - group.start > 10 => end - 10,
				_ => group.start,
			};
			laid.push(Laid {
				start: group.start,
				frame,
				end,
			});
		}
		laid
	}

	/// The rewinds at or before group `index`.
	fn rewinds(&self, index: usize) -> usize {
		(1..=index)
			.filter(|i| self.groups[*i].start < self.groups[*i - 1].start)
			.count()
	}

	/// Run one edge joining at group `join`, hearing frames and ends as `profile` says.
	fn edge(&self, join: usize, profile: Profile, length: u64) -> Vec<Listed> {
		let laid = self.laid();
		let mut grid = Grid::new(Duration::from_millis(length), MAX_GAPS);
		let mut epoch = self.rewinds(join);
		let mut out = Vec::new();
		let list = |slots: Vec<Slot>, last: bool, epoch: &mut usize, out: &mut Vec<Listed>| {
			for slot in slots {
				match slot {
					Slot::Reset => *epoch += 1,
					slot => out.push(Listed {
						epoch: *epoch,
						slot,
						last,
					}),
				}
			}
		};
		for (index, group) in self.groups.iter().enumerate().skip(join) {
			let mut slots = match profile {
				Profile::Next => grid.next(ms(group.start), ms(group.start)),
				_ => Vec::new(),
			};
			slots.extend(grid.group(index as u64, ms(group.start), ms(group.start)));
			list(slots, false, &mut epoch, &mut out);
			// The newest group's frames and end are heard only with the track's end.
			let Some(laid) = laid.get(index).filter(|_| index + 1 < self.groups.len()) else {
				continue;
			};
			let (frame, end) = match profile {
				Profile::Successor | Profile::Next => (false, false),
				Profile::Early | Profile::EarlyFinal => (true, true),
				Profile::Mixed => (index % 2 == 0, index % 2 == 1),
			};
			if frame && laid.frame > laid.start {
				let slots = grid.reach(ms(laid.frame));
				list(slots, false, &mut epoch, &mut out);
			}
			if end {
				let slots = grid.end(ms(laid.end));
				list(slots, false, &mut epoch, &mut out);
			}
		}
		if self.tail.is_some()
			&& let Some(last) = laid.last()
		{
			if profile == Profile::EarlyFinal {
				let slots = grid.end(ms(last.end));
				list(slots, false, &mut epoch, &mut out);
			}
			let slots = grid.finish(Some(ms(last.frame)), Some(ms(last.end)));
			list(slots, false, &mut epoch, &mut out);
			// Only the segment the end lists last has no later segment bounding it.
			if let Some(listed) = out.last_mut() {
				listed.last = true;
			}
		}
		out
	}

	/// Every edge: each join point under each profile, on a grid `length` long.
	fn edges(&self, length: u64) -> Vec<(usize, Vec<Listed>)> {
		let mut edges = Vec::new();
		for join in 0..self.groups.len() {
			for profile in PROFILES {
				edges.push((join, self.edge(join, profile, length)));
			}
		}
		edges
	}

	fn check(&self, length: u64) -> Result<(), &'static str> {
		let edges = self.edges(length);
		let mut placed: BTreeMap<u64, (usize, u64)> = BTreeMap::new();
		for (join, edge) in &edges {
			let mut seen = BTreeMap::new();
			for listed in edge {
				let segment = listed.slot.segment().expect("resets are not listed");
				if let Slot::Media { groups, .. } = &listed.slot {
					for group in groups.starts() {
						if seen.insert(group, segment).is_some() {
							return Err("GroupNeverSplit");
						}
						// Every edge places a group in the same segment of the same timeline.
						if *placed.entry(group).or_insert((listed.epoch, segment)) != (listed.epoch, segment) {
							return Err("GroupNeverSplit");
						}
					}
				}
				let (start, end) = match &listed.slot {
					Slot::Media { start, end, .. } | Slot::Gap { pts: start, end, .. } => {
						(millis(*start), millis(*end))
					}
					Slot::Reset => unreachable!(),
				};
				if !listed.last && end - start > 2 * length {
					return Err("NonFinalExtinfBounded");
				}
			}
			numbered(edge)?;
			if let Some(tail) = self.tail {
				self.finished(*join, edge, tail)?;
			}
		}
		let indexed: Vec<Index> = edges.iter().map(|(_, edge)| index(edge)).collect();
		for (at, a) in indexed.iter().enumerate() {
			for b in &indexed[at + 1..] {
				agree(a, b)?;
			}
		}
		Ok(())
	}

	/// After the track's end, an edge joining at `join` listed every group it heard since its
	/// last rewind once, the final segment running to the content's end however far past the
	/// grid that is.
	fn finished(&self, join: usize, edge: &[Listed], tail: u64) -> Result<(), &'static str> {
		let epoch = edge.last().map_or(0, |listed| listed.epoch);
		let first = (join..self.groups.len())
			.rev()
			.find(|index| *index == join || self.groups[*index].start < self.groups[*index - 1].start)
			.expect("the join itself");
		let mut listed: Vec<u64> = edge
			.iter()
			.filter(|listed| listed.epoch == epoch)
			.flat_map(|listed| match &listed.slot {
				Slot::Media { groups, .. } => groups.starts().collect(),
				_ => Vec::new(),
			})
			.collect();
		listed.sort();
		let heard: Vec<u64> = (first as u64..self.groups.len() as u64).collect();
		if listed != heard {
			return Err("FinalOverrunPreserved");
		}
		let Some(Listed {
			slot: Slot::Media { groups, end, .. },
			last: true,
			..
		}) = edge.last()
		else {
			return Err("FinalOverrunPreserved");
		};
		let laid = self.laid();
		let last = laid.last().expect("a finished stream has a group");
		debug_assert!(tail >= last.end);
		if groups.last() != Some(self.groups.len() as u64 - 1) || millis(*end) != last.end {
			return Err("FinalOverrunPreserved");
		}
		Ok(())
	}
}

/// A slot as its number, groups, `EXTINF` span in ms, and whether it is known whole; a gap
/// holds no groups. Timestamps compare by value, whatever timescale built them.
type Shape = (u64, Vec<u64>, u64, u64, bool);

fn shape(slot: &Slot) -> Shape {
	match slot {
		Slot::Media {
			segment,
			groups,
			start,
			end,
			whole,
			..
		} => (
			*segment,
			groups.starts().collect(),
			millis(*start),
			millis(*end),
			*whole,
		),
		Slot::Gap { segment, pts, end } => (*segment, Vec::new(), millis(*pts), millis(*end), true),
		Slot::Reset => unreachable!("resets are not listed"),
	}
}

/// An edge's slots by timeline and number, each with whether it is a gap.
type Index = BTreeMap<(usize, u64), (bool, Shape)>;

fn index(edge: &[Listed]) -> Index {
	edge.iter()
		.map(|listed| {
			let gap = matches!(listed.slot, Slot::Gap { .. });
			(
				(listed.epoch, listed.slot.segment().unwrap()),
				(gap, shape(&listed.slot)),
			)
		})
		.collect()
}

/// An edge numbers each timeline's slots consecutively, so a playlist's position names each
/// one, except where a skip lists only its newest [`MAX_GAPS`] gaps: a jump lands on that run.
fn numbered(edge: &[Listed]) -> Result<(), &'static str> {
	for (index, pair) in edge.windows(2).enumerate() {
		let (a, b) = (&pair[0], &pair[1]);
		let (from, to) = (a.slot.segment().unwrap(), b.slot.segment().unwrap());
		if a.epoch != b.epoch || to == from + 1 {
			continue;
		}
		let run = edge[index + 1..]
			.iter()
			.take_while(|listed| listed.epoch == b.epoch && matches!(listed.slot, Slot::Gap { .. }))
			.count();
		if to <= from || run != MAX_GAPS {
			return Err("EdgeAgreement");
		}
	}
	Ok(())
}

/// Two edges list the same slots wherever both prove them: within each timeline, the same
/// numbers between the newer of their first and the older of their last, the same gaps, and the
/// same groups and `EXTINF` for every segment both know whole. One not known whole lists the
/// other's newest groups.
fn agree(a: &Index, b: &Index) -> Result<(), &'static str> {
	let span = |index: &Index, epoch: usize| {
		let mut numbers = index.range((epoch, 0)..=(epoch, u64::MAX)).map(|((_, n), _)| *n);
		let first = numbers.next()?;
		Some((first, numbers.next_back().unwrap_or(first)))
	};
	let epochs: std::collections::BTreeSet<usize> = a.keys().map(|(epoch, _)| *epoch).collect();
	for epoch in epochs {
		let (Some((a_first, a_last)), Some((b_first, b_last))) = (span(a, epoch), span(b, epoch)) else {
			continue;
		};
		let shared = (epoch, a_first.max(b_first))..=(epoch, a_last.min(b_last));
		if shared.start() <= shared.end()
			&& !a
				.range(shared.clone())
				.map(|(k, _)| k)
				.eq(b.range(shared).map(|(k, _)| k))
		{
			return Err("EdgeAgreement");
		}
	}
	for (key, (a_gap, a)) in a {
		let Some((b_gap, b)) = b.get(key) else {
			continue;
		};
		let agrees = match (*a_gap, *b_gap, a.4, b.4) {
			(true, true, ..) | (false, false, true, true) => a == b,
			(false, false, true, false) => a.1.ends_with(&b.1),
			(false, false, false, true) => b.1.ends_with(&a.1),
			(false, false, false, false) => a.1.ends_with(&b.1) || b.1.ends_with(&a.1),
			_ => false,
		};
		if !agrees {
			return Err("EdgeAgreement");
		}
	}
	Ok(())
}

impl Machine for Stream {
	type Event = Event;

	fn step(&self, event: Event, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		if self.tail.is_some() {
			return Err(Disabled);
		}
		let last = self.groups.last().map(|group| group.start);
		match (event, last) {
			(Event::First(start, content), None) => cx.mutate().groups.push(Group { start, content }),
			(Event::Next(step, content), Some(prev)) if self.groups.len() < MAX_GROUPS => {
				let start = step.after(prev).ok_or(Disabled)?;
				cx.mutate().groups.push(Group { start, content });
			}
			(Event::Finish(step), Some(prev)) if step != Step::Rewind => {
				let tail = step.after(prev).ok_or(Disabled)?;
				cx.mutate().tail = Some(tail);
			}
			_ => return Err(Disabled),
		}
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		self.check(LENGTH)
	}

	fn events(&self, out: &mut Vec<Event>) {
		for content in CONTENTS {
			for offset in [0, 60, 700] {
				out.push(Event::First(offset, content));
			}
			for step in Step::ALL {
				out.push(Event::Next(step, content));
			}
		}
		for step in Step::ALL {
			out.push(Event::Finish(step));
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

const CONTENTS: [Content; 3] = [Content::Key, Content::Frame, Content::Early];

/// The rules hold on every stream, and the search reaches the cases each is about.
#[test]
#[cfg_attr(miri, ignore = "exhaustive stream search")]
fn edges_agree_on_every_stream() {
	let stats = klaw::checker(Stream::default())
		// A segment completed by its GROUP_END before the next group started.
		.cover("early completion", |s| {
			s.groups.len() >= 2 && s.edge(0, Profile::Early, LENGTH).len() > s.edge(0, Profile::Successor, LENGTH).len()
		})
		// Gaps after an overrun, and fewer of them than the slots it skipped.
		.cover("gaps", |s| {
			s.edge(0, Profile::Successor, LENGTH)
				.iter()
				.any(|l| matches!(l.slot, Slot::Gap { .. }))
		})
		// A late joiner whose first segment isn't whole, beside one that is.
		.cover("partial join", |s| {
			s.groups.len() >= 2
				&& s.edge(1, Profile::Successor, LENGTH)
					.iter()
					.any(|l| matches!(l.slot, Slot::Media { whole: false, .. }))
				&& s.edge(0, Profile::Successor, LENGTH)
					.iter()
					.filter(|l| matches!(l.slot, Slot::Media { .. }))
					.count() >= 2
		})
		// A rewind starting a new timeline.
		.cover("rewind", |s| {
			s.rewinds(s.groups.len().saturating_sub(1)) > 0 && s.tail.is_some()
		})
		// A final segment overrunning twice the length, listed intact.
		.cover("final overrun", |s| {
			s.edge(0, Profile::Successor, LENGTH).iter().any(|l| match &l.slot {
				Slot::Media { start, end, .. } => l.last && millis(*end) - millis(*start) > 2 * LENGTH,
				_ => false,
			})
		})
		.cover("final GROUP_END heard first", diverges)
		.check()
		.unwrap()
		.stats;
	assert!(stats.distinct > 1_000, "{stats:?}");
}

/// Edges on different lengths disagree: the agreement check has teeth even where the grid is
/// right.
#[test]
#[cfg_attr(miri, ignore = "exhaustive stream search")]
fn edges_on_different_lengths_disagree() {
	let stream = Stream {
		groups: vec![
			Group {
				start: 0,
				content: Content::Key,
			},
			Group {
				start: 3_000,
				content: Content::Key,
			},
			Group {
				start: 6_000,
				content: Content::Key,
			},
		],
		tail: Some(8_000),
	};
	stream.check(LENGTH).unwrap();
	let a = stream.edge(0, Profile::Successor, LENGTH);
	let b = stream.edge(0, Profile::Successor, 3_000);
	assert_eq!(agree(&index(&a), &index(&b)), Err("EdgeAgreement"));
}

/// An edge hearing the final group's GROUP_END before the track's end closes the final segment at
/// its line, so it disagrees with one listing that segment intact
/// (<https://github.com/moq-dev/moq/issues/12381>). The proof leaves that order out until the fix
/// lands; [`edges_agree_on_every_stream`] requires a counterexample, and fails once none reproduces.
fn diverges(s: &Stream) -> bool {
	let heard = index(&s.edge(0, Profile::EarlyFinal, LENGTH));
	s.tail.is_some() && agree(&heard, &index(&s.edge(0, Profile::Successor, LENGTH))).is_err()
}

#[test]
fn a_final_group_end_heard_first_diverges() {
	// The issue's overrun: a last group at 0 whose content runs to 5.3 s.
	let overrun = Stream {
		groups: vec![Group {
			start: 0,
			content: Content::Key,
		}],
		tail: Some(5_300),
	};
	assert!(diverges(&overrun));
}

/// A listing missing an interior gap fails the checks, alone and beside the full one.
#[test]
fn a_missing_gap_is_caught() {
	let stream = Stream {
		groups: vec![
			Group {
				start: 0,
				content: Content::Key,
			},
			Group {
				start: 4_000,
				content: Content::Key,
			},
		],
		tail: Some(6_000),
	};
	stream.check(LENGTH).unwrap();
	let full = stream.edge(0, Profile::Successor, LENGTH);
	assert!(
		full.iter().any(|l| matches!(l.slot, Slot::Gap { segment: 1, .. })),
		"{full:?}"
	);
	let missing: Vec<_> = full
		.iter()
		.filter(|l| !matches!(l.slot, Slot::Gap { .. }))
		.cloned()
		.collect();
	assert_eq!(numbered(&missing), Err("EdgeAgreement"));
	assert_eq!(agree(&index(&full), &index(&missing)), Err("EdgeAgreement"));
}

/// Every prefix starts with a key on the line. Vary the frames inside the slack,
/// at the part step, on either side of the next line and into the next segment.
const TIMES: [u64; 8] = [0, 60, 500, 1_100, 1_700, 2_000, 2_060, 2_600];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sample {
	Key,
	Delta,
	Skip,
}

struct Parts;

#[derive(Clone, Copy, Default)]
struct Coverage {
	serving: usize,
	partial: bool,
	multiple: bool,
}

impl klaw::History for Parts {
	type Event = Sample;
	type Observation = Result<Coverage, &'static str>;

	fn events(&self, history: &[Sample], _: &Self::Observation, out: &mut Vec<Sample>) {
		out.push(Sample::Key);
		if !history.is_empty() {
			out.extend([Sample::Delta, Sample::Skip]);
		}
	}

	fn replay(&self, history: &[Sample], _: &mut klaw::ReplayCx) -> Result<Self::Observation, Disabled> {
		Ok(open_parts(history))
	}

	fn invariant(&self, result: &Self::Observation) -> Result<(), &'static str> {
		result.map(|_| ())
	}
}

fn open_parts(history: &[Sample]) -> Result<Coverage, &'static str> {
	use crate::export::tests::{video_config, vp8_frame};
	use moq_mux::container::fmp4::Muxer;

	let length = Duration::from_millis(LENGTH);
	let mut keys = Vec::new();
	let mut frames = Vec::new();
	let mut edges = Vec::new();
	let mut listed = Vec::new();
	for (&sample, at) in history.iter().zip(TIMES) {
		if sample == Sample::Skip {
			continue;
		}
		let key = sample == Sample::Key;
		if key {
			keys.push(at);
			edges.push(Grid::new(length, MAX_GAPS));
		}
		frames.push((*keys.last().unwrap(), vp8_frame(at * 1_000, key)));
		for (i, grid) in edges.iter_mut().enumerate() {
			let slots = if key {
				grid.group(at, ms(at), ms(at))
			} else {
				grid.reach(ms(at))
			};
			if i == 0 {
				listed.extend(slots);
			}
		}
	}

	let mut coverage = Coverage::default();
	let Some(warm) = edges.first() else { return Ok(coverage) };
	// Finish the earliest join independently of opened(). A pending key may
	// land in this segment or the next one, but cannot change a placed group.
	let placed = keys.len() - usize::from(warm.pending());
	let reach = frames.last().unwrap().1.timestamp;
	let open: Vec<_> = edges
		.iter()
		.map(|edge| edge.opened().map(|(n, groups, whole)| (n, groups.clone(), whole)))
		.collect();
	listed.extend(edges[0].finish(Some(reach), None));
	let last = keys[placed - 1];
	let Some(Slot::Media { segment, groups, .. }) = listed
		.iter()
		.find(|slot| matches!(slot, Slot::Media { groups, .. } if groups.starts().any(|start| start == last)))
	else {
		return Err("PlacedGroupMissing");
	};

	let muxer = Muxer::video(&video_config()).unwrap();
	let cut = |segment, groups: &Groups, step| {
		let mut parts = muxer.parts(segment, Timestamp::from_micros(0).unwrap(), step).unwrap();
		let mut bytes = Vec::new();
		for (start, frame) in &frames {
			if groups.starts().any(|key| key == *start) {
				bytes.extend(parts.push(frame.clone()).unwrap().into_iter().map(|part| part.bytes));
			}
		}
		bytes
	};
	// A two-second segment cuts every 500 ms. Only parts closed by a following
	// frame are observable before listing, even when another group is pending.
	let expected = cut(*segment, &groups.through(last), Duration::from_millis(500));
	for (join, opened) in keys.into_iter().zip(open) {
		if join > last {
			if opened.is_some() {
				return Err("PendingServed");
			}
			continue;
		}
		let (number, held, whole) = opened.ok_or("MissingOpen")?;
		check_open(join, last, (*segment, groups), (number, &held, whole))?;
		if whole {
			let bytes = cut(number, &held, super::part_step(length));
			if bytes != expected {
				return Err("OpenPartBytes");
			}
			coverage.serving += usize::from(!bytes.is_empty());
			coverage.multiple |= bytes.len() > 1 && held.len() > 1;
		} else {
			coverage.partial |= held.first() != groups.first();
		}
	}
	Ok(coverage)
}

fn check_open(
	join: u64,
	last: u64,
	(segment, groups): (u64, &Groups),
	(number, held, whole): (u64, &Groups, bool),
) -> Result<(), &'static str> {
	let starts = groups.starts().filter(|start| (join..=last).contains(start));
	if number != segment || !held.starts().eq(starts) {
		return Err("OpenGroups");
	}
	// Only the first slot after joining may have missed an earlier group.
	if whole != (held.first() != Some(join) || join <= number * LENGTH) {
		return Err("OpenWhole");
	}
	Ok(())
}

#[test]
fn a_missing_open_group_or_false_whole_is_caught() {
	let mut warm = Grid::new(Duration::from_millis(LENGTH), MAX_GAPS);
	let mut late = Grid::new(Duration::from_millis(LENGTH), MAX_GAPS);
	warm.group(0, ms(0), ms(0));
	warm.group(60, ms(60), ms(60));
	late.group(60, ms(60), ms(60));
	let (segment, groups, _) = warm.opened().unwrap();
	let (number, held, whole) = late.opened().unwrap();
	let listed = (segment, groups);
	check_open(60, 60, listed, (number, held, whole)).unwrap();
	assert_eq!(check_open(60, 60, listed, (number, held, true)), Err("OpenWhole"));
	assert_eq!(check_open(0, 60, listed, (number, held, true)), Err("OpenGroups"));
}

#[test]
#[cfg_attr(miri, ignore = "exhaustive open-part search")]
fn edges_agree_on_open_parts() {
	klaw::history(Parts)
		.up_to(TIMES.len())
		.cover(
			"two serving edges and a late join missing groups",
			|_, result| matches!(result, Ok(c) if c.serving >= 2 && c.partial),
		)
		.cover(
			"multiple parts across groups",
			|_, result| matches!(result, Ok(c) if c.multiple),
		)
		.check()
		.unwrap();
}
