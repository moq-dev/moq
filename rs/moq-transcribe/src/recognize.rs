//! Turn a backend's recognition events into transcript groups and frames.
//!
//! Pure bookkeeping, with every time already on the source clock in microseconds: the caller maps
//! the backend's times through the [`Timeline`](crate::timeline::Timeline) of the audio it sent.
//!
//! One group per utterance, keyed by where the speech starts: the backend's speech onset when it
//! falls inside the first result's audio, or else that result's first word. Each result is one
//! frame: interim results revise the open segment, and a final result ends it, so the next result
//! opens the next segment. The backend's utterance end finishes the group at the last word's end.
//!
//! Every event carries the stretch of audio it falls in, split at each break in what the backend
//! heard. No group spans a break: a result from a later stretch ends the utterance open before it,
//! and one from a stretch the recognizer already left is ignored.

use bytes::Bytes;
use serde::Serialize;

use crate::timeline::Point;

/// How many consecutive final segments must agree on a language before the rendition takes it.
const AGREE: u32 = 3;

/// One recognized word, on the source clock.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Word {
	pub text: String,
	pub start: u64,
	pub end: u64,
	pub confidence: Option<f32>,
	pub lang: Option<String>,
}

/// One recognition result, on the source clock: an interim revision of the open segment, or its
/// final text.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Heard {
	/// The span of audio the result covers, which bounds a speech onset that belongs to it.
	pub start: u64,
	pub end: u64,
	pub final_: bool,
	/// The result answers a request to finalize: no utterance end follows it.
	pub finalized: bool,
	/// The stretch of audio it belongs to.
	pub stretch: u64,
	pub text: String,
	pub words: Vec<Word>,
}

/// One event, on the source clock.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Event {
	/// The backend heard speech start.
	Onset(Point),
	/// A recognition result.
	Heard(Heard),
	/// The backend heard the utterance end, after its last word ending here.
	End(Point),
}

/// What the recognizer asks its writer to do.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Output {
	/// Write a frame to the group keyed `group`, creating the group if this is its first frame:
	/// then `timestamp` equals `group`.
	Frame { group: u64, timestamp: u64, payload: Bytes },
	/// Finish the group keyed `group` whole at `end`.
	Finish { group: u64, end: u64 },
	/// The final segments agree on this language.
	Lang(String),
}

/// One transcript segment revision, as the format's JSON.
#[derive(Clone, Debug, Serialize)]
struct Segment<'a> {
	id: u64,
	#[serde(rename = "final")]
	final_: bool,
	start: f64,
	end: f64,
	#[serde(skip_serializing_if = "Option::is_none")]
	lang: Option<&'a str>,
	text: &'a str,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	words: Vec<SegmentWord<'a>>,
}

#[derive(Clone, Debug, Serialize)]
struct SegmentWord<'a> {
	text: &'a str,
	start: f64,
	end: f64,
	#[serde(skip_serializing_if = "Option::is_none")]
	confidence: Option<f32>,
}

/// Seconds on the source clock, as the format writes them.
fn seconds(micros: u64) -> f64 {
	micros as f64 / 1_000_000.0
}

/// The utterance being transcribed.
#[derive(Debug)]
struct Utterance {
	/// The group key: where the speech starts.
	start: u64,
	/// The id of the segment the next result revises.
	next: u64,
	/// The last interim revision of the open segment, which a close finalizes as it stands.
	pending: Option<Heard>,
	/// The latest any segment ends.
	end: u64,
	/// The backend heard the utterance end while a segment was still open: finish once it is final.
	ending: bool,
}

/// Recognition state for one backend session.
#[derive(Debug, Default)]
pub(crate) struct Recognizer {
	utterance: Option<Utterance>,
	/// A speech onset heard while silent, for the next result to start its group at.
	onset: Option<Point>,
	/// No group starts before this: the previous group's end.
	floor: u64,
	/// No group reaches this: the next group a gap run must not overlap.
	ceiling: Option<u64>,
	/// The language of the latest final segments, and how many agreed in a row.
	lang: Option<(String, u32)>,
	/// Set once the rendition took a language.
	agreed: bool,
	/// The stretch of audio being transcribed: events from earlier ones are ignored.
	stretch: u64,
}

impl Recognizer {
	/// A recognizer whose groups start at or after `floor`, and all end at or before `ceiling` when
	/// set.
	pub fn new(floor: u64, ceiling: Option<u64>) -> Self {
		Self {
			floor,
			ceiling,
			..Self::default()
		}
	}

	/// The key of the group being written, if an utterance is open.
	pub fn open(&self) -> Option<u64> {
		self.utterance.as_ref().map(|utterance| utterance.start)
	}

	/// Whether the open utterance has a segment still being revised, which a final would end.
	pub fn revising(&self) -> bool {
		self.utterance
			.as_ref()
			.is_some_and(|utterance| utterance.pending.is_some())
	}

	/// Move on to `stretch`, past a break in the audio: the utterance open before it ends with what
	/// was heard, and events still to come from before it are ignored.
	pub fn advance(&mut self, stretch: u64) -> Vec<Output> {
		let mut out = Vec::new();
		self.step(stretch, &mut out);
		out
	}

	/// Handle one event, returning what to write.
	pub fn event(&mut self, event: Event) -> Vec<Output> {
		let mut out = Vec::new();
		match event {
			Event::Onset(onset) => {
				// Speech past a break starts the next utterance, even while the one before is open.
				let free = match onset.stretch.cmp(&self.stretch) {
					std::cmp::Ordering::Less => false,
					std::cmp::Ordering::Equal => self.utterance.is_none(),
					std::cmp::Ordering::Greater => true,
				};
				if free && self.ceiling.is_none_or(|ceiling| onset.at < ceiling) {
					self.onset = Some(onset);
				}
			}
			Event::Heard(heard) => self.heard(heard, &mut out),
			// Only the stretch being transcribed has an utterance to end.
			Event::End(end) if end.stretch == self.stretch => {
				self.onset = self.onset.filter(|onset| onset.stretch > end.stretch);
				if let Some(utterance) = &mut self.utterance {
					utterance.end = utterance.end.max(end.at);
					match utterance.pending {
						Some(_) => utterance.ending = true,
						None => self.finish(&mut out),
					}
				}
			}
			Event::End(_) => {}
		}
		out
	}

	/// End the session: finalize the open segment as it stands and finish its group.
	pub fn close(&mut self) -> Vec<Output> {
		let mut out = Vec::new();
		if let Some(pending) = self.utterance.as_mut().and_then(|utterance| utterance.pending.take()) {
			let heard = Heard {
				final_: true,
				finalized: true,
				..pending
			};
			self.revise(heard, &mut out);
		}
		if self.utterance.is_some() {
			self.finish(&mut out);
		}
		out
	}

	/// Move on to a later `stretch`, ending the utterance open before it.
	fn step(&mut self, stretch: u64, out: &mut Vec<Output>) {
		if stretch <= self.stretch {
			return;
		}
		out.extend(self.close());
		self.stretch = stretch;
		self.onset = self.onset.filter(|onset| onset.stretch >= stretch);
	}

	fn heard(&mut self, heard: Heard, out: &mut Vec<Output>) {
		// A late answer from audio before a break the session already moved past.
		if heard.stretch < self.stretch {
			return;
		}
		// The first result past a break: the utterance open before it ends there.
		self.step(heard.stretch, out);

		// Speech reaching the next kept group ends the utterance there, and opens none.
		let start = heard.words.first().map_or(heard.start, |word| word.start);
		if self.ceiling.is_some_and(|ceiling| start >= ceiling) {
			self.onset = None;
			out.extend(self.close());
			return;
		}
		self.revise(heard, out);
	}

	/// Apply a result from the stretch being transcribed.
	fn revise(&mut self, heard: Heard, out: &mut Vec<Output>) {
		let start = heard.words.first().map_or(heard.start, |word| word.start);
		let end = heard.words.last().map_or(heard.end, |word| word.end).max(start);

		let utterance = match &mut self.utterance {
			Some(utterance) => utterance,
			None => {
				// A result with nothing heard opens nothing, nor does one wholly before the previous
				// group's end, as when a restarted session rereads audio a group already covers.
				if (heard.text.is_empty() && heard.words.is_empty()) || end <= self.floor {
					return;
				}
				// The onset starts the group when it belongs to this result's audio.
				let key = match self.onset.take() {
					Some(onset) if onset.stretch == heard.stretch && (heard.start..=start).contains(&onset.at) => {
						onset.at
					}
					_ => start,
				}
				.max(self.floor);
				self.utterance.insert(Utterance {
					start: key,
					next: 0,
					pending: None,
					end: key,
					ending: false,
				})
			}
		};

		// An empty final with nothing open to close revises nothing.
		let closes = utterance.pending.is_some();
		if heard.text.is_empty() && heard.words.is_empty() && !closes {
			if heard.final_ && (heard.finalized || utterance.ending) {
				self.finish(out);
			}
			return;
		}

		let id = utterance.next;
		// The first segment starts the group, so the frame that creates the group carries its key.
		let segment_start = match id {
			0 => utterance.start,
			_ => start.max(utterance.start),
		};
		let segment_end = end.max(segment_start);
		let lang = majority(&heard.words);
		let words = heard
			.words
			.iter()
			.map(|word| SegmentWord {
				text: &word.text,
				start: seconds(word.start),
				end: seconds(word.end.max(word.start)),
				confidence: word.confidence.filter(|confidence| (0.0..=1.0).contains(confidence)),
			})
			.collect();
		let segment = Segment {
			id,
			final_: heard.final_,
			start: seconds(segment_start),
			end: seconds(segment_end),
			lang: lang.as_deref(),
			text: &heard.text,
			words,
		};
		let payload = Bytes::from(serde_json::to_vec(&segment).expect("a segment always serializes"));
		out.push(Output::Frame {
			group: utterance.start,
			timestamp: segment_start,
			payload,
		});
		utterance.end = utterance.end.max(segment_end);

		if !heard.final_ {
			utterance.pending = Some(heard);
			return;
		}
		utterance.next += 1;
		utterance.pending = None;
		let finish = heard.finalized || utterance.ending;
		self.agree(lang, out);
		if finish {
			self.finish(out);
		}
	}

	/// Count a final segment's language toward the rendition's.
	fn agree(&mut self, lang: Option<String>, out: &mut Vec<Output>) {
		let Some(lang) = lang else { return };
		if self.agreed {
			return;
		}
		let count = match &self.lang {
			Some((last, count)) if *last == lang => count + 1,
			_ => 1,
		};
		if count >= AGREE {
			self.agreed = true;
			out.push(Output::Lang(lang.clone()));
		}
		self.lang = Some((lang, count));
	}

	fn finish(&mut self, out: &mut Vec<Output>) {
		let Some(utterance) = self.utterance.take() else { return };
		// The group's span holds no other group's start, so it stops short of the next kept one. A
		// word straddling that start stays in this group's text.
		let end = match self.ceiling {
			Some(ceiling) => utterance.end.min(ceiling),
			None => utterance.end,
		}
		.max(utterance.start);
		out.push(Output::Finish {
			group: utterance.start,
			end,
		});
		self.floor = end;
	}
}

/// The language most of `words` carry, the earliest heard on a tie.
fn majority(words: &[Word]) -> Option<String> {
	let mut counts: Vec<(&str, usize)> = Vec::new();
	for lang in words.iter().filter_map(|word| word.lang.as_deref()) {
		match counts.iter_mut().find(|(seen, _)| *seen == lang) {
			Some((_, count)) => *count += 1,
			None => counts.push((lang, 1)),
		}
	}
	let mut best: Option<(&str, usize)> = None;
	for (lang, count) in counts {
		if best.is_none_or(|(_, most)| count > most) {
			best = Some((lang, count));
		}
	}
	best.map(|(lang, _)| lang.to_string())
}

#[cfg(test)]
pub(crate) mod tests {
	use super::*;

	pub(crate) fn word(text: &str, start: u64, end: u64) -> Word {
		Word {
			text: text.to_string(),
			start,
			end,
			confidence: Some(0.9),
			lang: Some("en".to_string()),
		}
	}

	pub(crate) fn heard(final_: bool, words: Vec<Word>) -> Heard {
		let text = words
			.iter()
			.map(|word| word.text.as_str())
			.collect::<Vec<_>>()
			.join(" ");
		Heard {
			start: words.first().map_or(0, |word| word.start),
			end: words.last().map_or(0, |word| word.end),
			final_,
			finalized: false,
			stretch: 0,
			text,
			words,
		}
	}

	/// A time in the first stretch.
	pub(crate) fn point(at: u64) -> Point {
		Point { at, stretch: 0 }
	}

	/// `heard` in `stretch`.
	fn within(stretch: u64, heard: Heard) -> Heard {
		Heard { stretch, ..heard }
	}

	fn json(output: &Output) -> serde_json::Value {
		match output {
			Output::Frame { payload, .. } => serde_json::from_slice(payload).unwrap(),
			other => panic!("not a frame: {other:?}"),
		}
	}

	#[test]
	fn an_utterance_is_one_group_of_revised_segments() {
		let mut recognizer = Recognizer::default();
		assert!(recognizer.event(Event::Onset(point(900_000))).is_empty());

		let mut first = heard(false, vec![word("hello", 1_000_000, 1_200_000)]);
		first.start = 800_000;
		let out = recognizer.event(Event::Heard(first));
		// The onset lies in the result's audio, so the group starts there.
		assert!(matches!(
			out[..],
			[Output::Frame {
				group: 900_000,
				timestamp: 900_000,
				..
			}]
		));
		let segment = json(&out[0]);
		assert_eq!(segment["id"], 0);
		assert_eq!(segment["final"], false);
		assert_eq!(segment["start"], 0.9);
		assert_eq!(segment["text"], "hello");
		assert_eq!(segment["lang"], "en");

		let out = recognizer.event(Event::Heard(heard(
			true,
			vec![word("hello", 1_000_000, 1_200_000), word("there", 1_300_000, 1_500_000)],
		)));
		let segment = json(&out[0]);
		assert_eq!(
			(segment["id"].as_u64(), segment["final"].as_bool()),
			(Some(0), Some(true))
		);
		assert_eq!(segment["end"], 1.5);

		// The next result opens the next segment, at its own start.
		let out = recognizer.event(Event::Heard(heard(false, vec![word("friend", 1_600_000, 1_900_000)])));
		assert!(matches!(
			out[..],
			[Output::Frame {
				group: 900_000,
				timestamp: 1_600_000,
				..
			}]
		));
		assert_eq!(json(&out[0])["id"], 1);

		// The utterance end waits for the open segment's final.
		assert!(recognizer.event(Event::End(point(1_900_000))).is_empty());
		let out = recognizer.event(Event::Heard(heard(true, vec![word("friend", 1_600_000, 1_950_000)])));
		assert_eq!(json(&out[0])["final"], true);
		assert_eq!(
			out[1],
			Output::Finish {
				group: 900_000,
				end: 1_950_000
			}
		);
		assert_eq!(recognizer.open(), None);
	}

	#[test]
	fn an_onset_outside_the_result_is_ignored() {
		let mut recognizer = Recognizer::default();
		recognizer.event(Event::Onset(point(100_000)));
		let mut result = heard(false, vec![word("late", 5_000_000, 5_200_000)]);
		result.start = 4_000_000;
		let out = recognizer.event(Event::Heard(result));
		assert!(matches!(out[..], [Output::Frame { group: 5_000_000, .. }]));
	}

	#[test]
	fn empty_results_open_nothing() {
		let mut recognizer = Recognizer::default();
		let mut result = heard(true, vec![]);
		result.start = 1_000_000;
		result.end = 2_000_000;
		assert!(recognizer.event(Event::Heard(result)).is_empty());
		assert!(recognizer.event(Event::End(point(2_000_000))).is_empty());
		assert_eq!(recognizer.open(), None);
	}

	#[test]
	fn an_empty_final_closes_an_open_interim() {
		let mut recognizer = Recognizer::default();
		recognizer.event(Event::Heard(heard(false, vec![word("uh", 1_000_000, 1_100_000)])));
		let mut retracted = heard(true, vec![]);
		retracted.start = 1_000_000;
		retracted.end = 1_500_000;
		let out = recognizer.event(Event::Heard(retracted));
		let segment = json(&out[0]);
		assert_eq!(segment["final"], true);
		assert_eq!(segment["text"], "");
	}

	#[test]
	fn close_finalizes_the_open_segment_as_it_stands() {
		let mut recognizer = Recognizer::default();
		recognizer.event(Event::Heard(heard(false, vec![word("cut", 1_000_000, 1_300_000)])));
		let out = recognizer.close();
		let segment = json(&out[0]);
		assert_eq!(
			(segment["final"].as_bool(), segment["text"].as_str()),
			(Some(true), Some("cut"))
		);
		assert_eq!(
			out[1],
			Output::Finish {
				group: 1_000_000,
				end: 1_300_000
			}
		);
	}

	#[test]
	fn a_finalized_result_finishes_the_group() {
		let mut recognizer = Recognizer::default();
		recognizer.event(Event::Heard(heard(false, vec![word("paused", 1_000_000, 1_300_000)])));
		let mut finalized = heard(true, vec![word("paused", 1_000_000, 1_300_000)]);
		finalized.finalized = true;
		let out = recognizer.event(Event::Heard(finalized));
		assert!(matches!(
			out[1],
			Output::Finish {
				group: 1_000_000,
				end: 1_300_000
			}
		));
	}

	#[test]
	fn the_ceiling_ends_an_utterance_short_of_the_next_group() {
		let mut recognizer = Recognizer::new(0, Some(2_000_000));
		recognizer.event(Event::Heard(heard(
			true,
			vec![word("runs", 1_500_000, 1_800_000), word("into", 1_900_000, 2_100_000)],
		)));
		// Speech past the ceiling ends the group there, and opens none of its own.
		let out = recognizer.event(Event::Heard(heard(false, vec![word("kept", 2_200_000, 2_400_000)])));
		assert_eq!(
			out,
			vec![Output::Finish {
				group: 1_500_000,
				end: 2_000_000
			}]
		);
		assert!(
			recognizer
				.event(Event::Heard(heard(true, vec![word("kept", 2_200_000, 2_400_000)])))
				.is_empty()
		);
	}

	#[test]
	fn a_group_never_starts_before_the_previous_one_ends() {
		let mut recognizer = Recognizer::default();
		recognizer.event(Event::Heard(heard(true, vec![word("one", 1_000_000, 2_000_000)])));
		recognizer.event(Event::End(point(2_000_000)));
		let out = recognizer.event(Event::Heard(heard(false, vec![word("two", 1_900_000, 2_500_000)])));
		assert!(matches!(
			out[..],
			[Output::Frame {
				group: 2_000_000,
				timestamp: 2_000_000,
				..
			}]
		));
	}

	#[test]
	fn a_result_wholly_before_the_floor_opens_nothing() {
		// A restarted session rereads audio the group before it already covers.
		let mut recognizer = Recognizer::new(2_000_000, None);
		recognizer.event(Event::Onset(point(1_900_000)));
		let mut reread = heard(true, vec![word("again", 1_900_000, 2_000_000)]);
		reread.finalized = true;
		assert!(recognizer.event(Event::Heard(reread)).is_empty());
		assert_eq!(recognizer.open(), None);
		// New speech opens the next group.
		let out = recognizer.event(Event::Heard(heard(false, vec![word("new", 2_500_000, 2_700_000)])));
		assert!(matches!(out[..], [Output::Frame { group: 2_500_000, .. }]));
	}

	#[test]
	fn a_late_final_for_a_stretch_left_behind_opens_none() {
		let mut recognizer = Recognizer::default();
		recognizer.event(Event::Heard(heard(false, vec![word("before", 1_000_000, 1_900_000)])));
		// The idle fallback gives up on the stretch before the backend's final arrives.
		let out = recognizer.advance(1);
		assert_eq!(
			out[1],
			Output::Finish {
				group: 1_000_000,
				end: 1_900_000
			}
		);
		// The final revises the word to end later, past the group's end.
		let mut late = heard(true, vec![word("before", 1_000_000, 1_950_000)]);
		late.finalized = true;
		assert!(recognizer.event(Event::Heard(late)).is_empty());
		assert!(recognizer.event(Event::End(point(1_950_000))).is_empty());
		assert_eq!(recognizer.open(), None);
		// Advancing to a stretch already reached changes nothing.
		assert!(recognizer.advance(1).is_empty());
		// Speech past the break opens the next group.
		let after = within(1, heard(false, vec![word("after", 2_500_000, 2_700_000)]));
		let out = recognizer.event(Event::Heard(after));
		assert!(matches!(out[..], [Output::Frame { group: 2_500_000, .. }]));
	}

	#[test]
	fn the_first_result_past_a_break_ends_the_utterance_before_it() {
		let mut recognizer = Recognizer::default();
		recognizer.event(Event::Heard(heard(false, vec![word("one", 1_000_000, 1_300_000)])));
		// A regular final already in flight ends the segment, and the Finalize finds nothing left.
		recognizer.event(Event::Heard(heard(
			true,
			vec![word("one", 1_000_000, 1_300_000), word("two", 1_300_000, 1_500_000)],
		)));
		assert_eq!(recognizer.open(), Some(1_000_000));
		// An onset past the break neither ends the utterance nor is lost to it.
		assert!(
			recognizer
				.event(Event::Onset(Point {
					at: 2_000_000,
					stretch: 1
				}))
				.is_empty()
		);
		assert_eq!(recognizer.open(), Some(1_000_000));
		let mut three = within(1, heard(false, vec![word("three", 2_100_000, 2_300_000)]));
		three.start = 2_000_000;
		let out = recognizer.event(Event::Heard(three));
		assert_eq!(
			out[0],
			Output::Finish {
				group: 1_000_000,
				end: 1_500_000
			}
		);
		assert!(matches!(
			out[1..],
			[Output::Frame {
				group: 2_000_000,
				timestamp: 2_000_000,
				..
			}]
		));
		// The break is passed: later speech joins the new utterance.
		let four = within(1, heard(false, vec![word("four", 2_400_000, 2_600_000)]));
		recognizer.event(Event::Heard(four));
		assert_eq!(recognizer.open(), Some(2_000_000));
	}

	#[test]
	fn breaks_crossed_before_any_answer_each_end_a_group() {
		// Codex round 5, finding 1: a fill sends audio across two breaks before the first answer.
		let mut recognizer = Recognizer::default();
		let mut groups = Vec::new();
		for (stretch, at) in [(0, 1_000_000), (1, 3_000_000), (2, 5_000_000)] {
			let speech = within(stretch, heard(false, vec![word("w", at, at + 500_000)]));
			for output in recognizer.event(Event::Heard(speech)) {
				if let Output::Finish { group, end } = output {
					groups.push((group, end));
				}
			}
		}
		assert_eq!(groups, vec![(1_000_000, 1_500_000), (3_000_000, 3_500_000)]);
		assert_eq!(recognizer.open(), Some(5_000_000));
	}

	#[test]
	fn speech_after_an_utterance_end_before_a_break_opens_its_group() {
		// Codex round 5, finding 2: the utterance open at a break ends normally, then the next
		// one's results, from before the break, arrive.
		let mut recognizer = Recognizer::default();
		recognizer.event(Event::Heard(heard(true, vec![word("one", 1_000_000, 1_500_000)])));
		let out = recognizer.event(Event::End(point(1_500_000)));
		assert!(matches!(out[..], [Output::Finish { group: 1_000_000, .. }]));
		let out = recognizer.event(Event::Heard(heard(false, vec![word("two", 2_000_000, 2_400_000)])));
		assert!(matches!(out[..], [Output::Frame { group: 2_000_000, .. }]));
		// The answer to the Finalize at the break ends it there.
		let mut finalized = heard(true, vec![word("two", 2_000_000, 2_500_000)]);
		finalized.finalized = true;
		let out = recognizer.event(Event::Heard(finalized));
		assert_eq!(
			out[1],
			Output::Finish {
				group: 2_000_000,
				end: 2_500_000
			}
		);
	}

	/// A deterministic xorshift generator, so a failing seed replays.
	struct Rng(u64);

	impl Rng {
		fn next(&mut self) -> u64 {
			self.0 ^= self.0 << 13;
			self.0 ^= self.0 >> 7;
			self.0 ^= self.0 << 17;
			self.0
		}

		fn below(&mut self, n: u64) -> u64 {
			self.next() % n
		}
	}

	#[test]
	fn seeded_stretches_keep_groups_inside_them_and_apart() {
		// Stretch `s` holds audio from `s * STRIDE` for `LEN`, as `map` clamps every time into it.
		const STRIDE: u64 = 10_000_000;
		const LEN: u64 = 6_000_000;
		let inside = |stretch: u64, at: u64| (stretch * STRIDE..=stretch * STRIDE + LEN).contains(&at);

		for seed in 1..=300u64 {
			let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
			let mut recognizer = Recognizer::default();
			let mut outputs = Vec::new();
			for stretch in 0..6u64 {
				let mut at = stretch * STRIDE;
				let mut words = Vec::new();
				while at + 400_000 < stretch * STRIDE + LEN {
					let step = 50_000 + rng.below(300_000);
					let event = match rng.below(10) {
						0 => {
							words.clear();
							Event::Onset(Point { at, stretch })
						}
						1 => {
							let end = words.last().map_or(at, |word: &Word| word.end);
							words.clear();
							Event::End(Point { at: end, stretch })
						}
						// A late answer from the stretch before.
						2 if stretch > 0 => {
							let late = (stretch - 1) * STRIDE + rng.below(LEN - 200_000);
							let mut late = within(
								stretch - 1,
								heard(rng.below(2) == 0, vec![word("late", late, late + 200_000)]),
							);
							late.finalized = rng.below(2) == 0;
							Event::Heard(late)
						}
						_ => {
							words.push(word("w", at, at + step));
							let final_ = rng.below(3) == 0;
							let mut result = within(stretch, heard(final_, words.clone()));
							result.finalized = final_ && rng.below(3) == 0;
							if final_ {
								words.clear();
							}
							Event::Heard(result)
						}
					};
					outputs.extend(recognizer.event(event));
					at += step;
					// The idle fallback gives up on the stretch now and then.
					if rng.below(25) == 0 {
						outputs.extend(recognizer.advance(stretch + 1));
						break;
					}
				}
			}
			outputs.extend(recognizer.close());

			// Every group stays inside the stretch it starts in, and finished groups never overlap.
			let mut open: Option<u64> = None;
			let mut finished: Vec<(u64, u64)> = Vec::new();
			for output in &outputs {
				match output {
					Output::Frame { group, timestamp, .. } => {
						let stretch = group / STRIDE;
						assert!(
							inside(stretch, *group),
							"seed {seed}: group {group} outside its stretch"
						);
						assert!(
							inside(stretch, *timestamp),
							"seed {seed}: frame {timestamp} leaves group {group}"
						);
						let segment = json(output);
						let end = (segment["end"].as_f64().unwrap() * 1e6).round() as u64;
						assert!(
							inside(stretch, end),
							"seed {seed}: segment end {end} leaves group {group}"
						);
						match open {
							Some(key) => assert_eq!(key, *group, "seed {seed}: two groups open at once"),
							None => {
								assert!(
									finished.iter().all(|(key, _)| key != group),
									"seed {seed}: group {group} reopened"
								);
								open = Some(*group);
							}
						}
					}
					Output::Finish { group, end } => {
						assert_eq!(open.take(), Some(*group), "seed {seed}: finished a group not open");
						assert!(inside(group / STRIDE, *end), "seed {seed}: group {group} ends at {end}");
						finished.push((*group, *end));
					}
					Output::Lang(_) => {}
				}
			}
			assert_eq!(open, None, "seed {seed}: close left a group open");
			for pair in finished.windows(2) {
				assert!(
					pair[0].1 <= pair[1].0,
					"seed {seed}: {:?} overlaps {:?}",
					pair[0],
					pair[1]
				);
			}
		}
	}

	#[test]
	fn finals_that_agree_set_the_language() {
		let mut recognizer = Recognizer::default();
		let mut langs = Vec::new();
		for (index, lang) in ["es", "en", "en", "en", "en"].into_iter().enumerate() {
			let start = index as u64 * 1_000_000;
			let mut spoken = word("word", start, start + 500_000);
			spoken.lang = Some(lang.to_string());
			for output in recognizer.event(Event::Heard(heard(true, vec![spoken]))) {
				if let Output::Lang(lang) = output {
					langs.push(lang);
				}
			}
		}
		assert_eq!(langs, vec!["en".to_string()]);
	}

	#[test]
	fn the_majority_language_wins_a_segment() {
		let mut words = vec![word("hola", 0, 1), word("amigo", 2, 3), word("hi", 4, 5)];
		words[0].lang = Some("es".to_string());
		words[1].lang = Some("es".to_string());
		assert_eq!(majority(&words).as_deref(), Some("es"));
		assert_eq!(majority(&[]), None);
	}
}
