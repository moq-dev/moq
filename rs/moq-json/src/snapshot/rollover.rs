//! Replay publisher and reader interleavings on an in-process track. The oracle keeps
//! complete revisions, independent of the consumer's merge patches and frame cursor.
//! Each snapshot names its base and omits the field added by deltas, so treating a
//! snapshot as a patch (or a patch as a snapshot) changes the observed document.

use std::collections::VecDeque;
use std::task::Poll;

use klaw::{Disabled, Machine};
use moq_net::{Timestamp, frame::Frame};
use serde_json::{Value, json};

use super::Consumer;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Action {
	Roll,
	Delta,
	Bad,
	Abort,
	Next,
	Latest,
}
use Action::*;

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
struct Snapshot(Vec<Action>);

impl Snapshot {
	fn replay(&self) -> Result<Option<u64>, &'static str> {
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		let track = moq_net::broadcast::Info::new()
			.produce()
			.create_track("data", info)
			.unwrap();
		let mut consumer = Consumer::<Value>::new(track.consume(), Default::default());
		let waiter = kio::Waiter::noop();
		let mut group: Option<moq_net::group::Producer> = None;
		let mut base = 0;
		// An abort evicts the group. Only frames already prefetched by an
		// earlier read survive, including a malformed frame if it was in that batch.
		let mut prefetched = None;
		let mut pending = VecDeque::new();
		let mut buffered = VecDeque::new();
		let mut last = None;
		for (i, &action) in self.0.iter().enumerate() {
			let revision = i as u64;
			let at = Timestamp::from_millis(revision).unwrap();
			match action {
				Roll => {
					if let Some(previous) = group.take() {
						previous.finish().unwrap();
					}
					// Only an already acquired group can still have buffered frames for next.
					if prefetched.take().is_some() {
						buffered = pending.drain(..).flatten().collect();
					}
					base = revision;
					let value = json!({"base": base, "revision": revision});
					group = Some(track.append_group(Frame::new(at, value.to_string())).unwrap());
					pending = VecDeque::from([Some((base, revision))]);
				}
				Delta | Bad => {
					// Keep the first error at the tail as a barrier to all subsequent deltas.
					if !matches!(pending.back(), Some(None)) {
						pending.push_back((action == Delta).then_some((base, revision)));
					}
					let payload = match action {
						Bad => "{".to_owned(),
						_ => json!({"revision":revision, "patched":true}).to_string(),
					};
					group.as_mut().unwrap().write_frame(Frame::new(at, payload)).unwrap();
				}
				Abort => {
					group.take().unwrap().abort();
					pending.truncate(prefetched.unwrap_or_default());
				}
				Next | Latest => {
					let read = if action == Next {
						consumer.poll_next(&waiter)
					} else {
						consumer.poll_latest(&waiter)
					};
					let corrupt = matches!(pending.back(), Some(None));
					let expected = if action == Latest {
						buffered.clear();
						prefetched = Some(0);
						if corrupt {
							pending = VecDeque::from([None]);
							None
						} else {
							pending.drain(..).next_back().flatten()
						}
					} else {
						buffered.pop_front().or_else(|| {
							let batch = prefetched.filter(|&len| len > 0).unwrap_or(pending.len());
							prefetched = Some(batch.saturating_sub(1));
							let next = pending.front().copied().flatten()?;
							pending.pop_front();
							Some(next)
						})
					};
					let rule = if corrupt {
						"DecodeErrorDiscardsPartialGroup"
					} else if group.is_none() {
						"TransportLossPreservesValidPrefix"
					} else {
						"RevisionMatchesPublisher"
					};
					let actual = match read {
						Poll::Pending => None,
						Poll::Ready(result) => {
							let state = result.unwrap().ok_or(rule)?;
							let n = state.at.value();
							if last.is_some_and(|prev| n <= prev) {
								return Err("LatestNeverRewinds");
							}
							last = Some(n);
							Some((n, state.value))
						}
					};
					let expected = expected.map(|(start, n)| {
						let mut value = json!({"base": start, "revision": n});
						if n != start {
							value["patched"] = json!(true);
						}
						(n, value)
					});
					if actual != expected {
						eprintln!("{self:?}: {actual:?} expected {expected:?}");
						return Err(rule);
					}
				}
			}
		}
		Ok(last)
	}
}

impl Machine for Snapshot {
	type Event = Action;

	fn step(&self, event: Action, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		cx.mutate().0.push(event);
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		if matches!(self.0.last(), Some(Next | Latest)) {
			self.replay()?;
		}
		Ok(())
	}

	fn events(&self, out: &mut Vec<Action>) {
		// Reserve the final step for a read, the only observable action.
		if self.0.len() == 6 {
			return;
		}
		if !self.0.is_empty() {
			out.extend([Next, Latest]);
		}
		if self.0.len() < 5 {
			out.push(Roll);
			if self.0.iter().rev().find(|a| matches!(a, Roll | Abort)) == Some(&Roll) {
				out.extend([Delta, Bad]);
				// Lose a group during consumption. Before the first poll an abort
				// can remove it from the cache without ever reaching this consumer.
				if self
					.0
					.iter()
					.rev()
					.take_while(|a| **a != Roll)
					.any(|a| matches!(a, Next | Latest))
				{
					out.push(Abort);
				}
			}
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

#[test]
#[cfg_attr(miri, ignore = "exhaustive history replay")]
fn recovery() {
	let mut checker = klaw::checker(Snapshot::default());
	for (name, path, last) in [
		("recovery from a bad delta", [Roll, Bad, Delta, Latest, Roll, Next], 4),
		(
			"valid prefix after an abort",
			[Roll, Delta, Next, Abort, Latest, Next],
			1,
		),
		("recovery from an abort", [Roll, Next, Abort, Latest, Roll, Latest], 4),
	] {
		checker = checker.cover(name, move |s| s.0 == path && s.replay() == Ok(Some(last)));
	}
	checker.check().unwrap();
}
