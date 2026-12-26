//! The decision is per group. Race the feed's group or verdict against readers
//! joining, changing budget and leaving, including after a recovery answered.
//! Replay each prefix on a fresh relay copy. An upstream reply is fair only once
//! the relay actually opened a recovery. Each reader reads the group at most once.

use super::*;
use crate::lite::test_transport::{Close, ScriptedSession};
use klaw::{Disabled, Explore, Fair, Machine, Property};
use std::cell::Cell;

thread_local! {
	static WITNESSES: Cell<u8> = const { Cell::new(0) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Event {
	Join(usize),
	Leave(usize),
	Widen,
	Arrive(Feed),
	Answer(bool),
}

/// What the feed says of group 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Feed {
	/// Its group stream delivers it.
	Group,
	Drop,
	Old(Duration),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Relay {
	events: Vec<Event>,
	owed: usize,
	asked: bool,
	stale: usize,
	/// Recoveries opened upstream.
	opened: usize,
	/// A reader joined after a recovery succeeded and read the group from the cache.
	reused: bool,
}

impl Relay {
	async fn replay(&mut self) {
		let (_, mut serving, tail, _broadcast) = lite07_serving(Duration::from_secs(2)).await;
		let session = ScriptedSession::new(Vec::new());
		let serve = serve_over(session.clone(), Version::Lite07);
		let mut copy = serving.serving.clone();
		copy.start_resolved(0).unwrap();
		copy.time_starts([(0, Some(0))]);
		*tail.write().ok().unwrap() = Tail::proven();
		let requests = copy.requests();
		let waiter = &kio::Waiter::noop();
		// The successor bounds the gap. No local eviction or age judgement
		// may answer it in lieu of the verdict under test.
		let mut group = copy.create_empty(group::Info { start: 1 }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
		let mut readers: [Option<track::Subscriber>; 3] = Default::default();
		let mut budgets = [Some(Duration::from_millis(100)), Some(Duration::from_secs(1)), None];
		let sub = |max| Subscription::default().with_ranges([track::Range::from(track::Start::live(max))]);
		let mut arrived = None;
		let mut waiting: [Option<track::Ordered>; 3] = Default::default();
		let mut stale = [false; 3];
		// How often each reader read group 0: at most once, whichever copy served it.
		let mut got = [0; 3];
		let mut recovered = false;
		*self = Self {
			events: std::mem::take(&mut self.events),
			..Self::default()
		};
		for event in &self.events {
			match *event {
				Event::Join(i) => readers[i] = Some(copy.subscribe(sub(budgets[i]))),
				Event::Leave(i) => {
					readers[i] = None;
					waiting[i] = None;
					stale[i] = false;
				}
				Event::Widen => {
					budgets[0] = None;
					readers[0].as_mut().unwrap().update(sub(None)).unwrap();
				}
				Event::Arrive(feed) => {
					arrived = Some(feed);
					let msg = match feed {
						Feed::Group => {
							// The feed's group stream: its header accounts the start.
							tail.write().ok().unwrap().account(0..1, serve.subscriber.runtime.now());
							let mut group = copy.create_empty(group::Info { start: 0 }).unwrap();
							group
								.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
								.unwrap();
							group.finish_at(1).unwrap();
							None
						}
						Feed::Old(max_age) => Some(lite::SubscribeResponse::Old(lite::SubscribeOld {
							groups: 0..1,
							max_age,
						})),
						Feed::Drop => Some(lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: 0..1 })),
					};
					if let Some(msg) = msg {
						serving.apply_response(&serve, msg).unwrap();
					}
				}
				Event::Answer(_) => {}
			}
			assert_eq!(tail.read().covers(0..1), arrived.is_some());
			let Some(feed) = arrived else { continue };
			copy.report_oldest(Some(crate::track::Oldest {
				group: 0,
				through: None,
			}));
			for (i, max) in budgets.into_iter().enumerate() {
				let Some(mut reader) = readers[i].take() else { continue };
				// A recovered group is held, so no reader joining after it is judged stale.
				let expected = match feed {
					Feed::Old(named) if !recovered => {
						Some(named).filter(|&named| max.is_some_and(|budget| budget <= named))
					}
					_ => None,
				};
				match reader.poll_drop(waiter) {
					Poll::Ready((range, hole)) => {
						assert_eq!(range, 0..1);
						assert_eq!(
							Some(hole),
							expected.map(track::Hole::stale),
							"NoPoison {self:?}, reader {max:?}"
						);
						stale[i] = true;
					}
					Poll::Pending => {
						assert!(expected.is_none(), "a narrow reader missed its stale verdict {self:?}");
						// Ask for precisely the missing group, without the live
						// edge also providing an answer to this ordered read.
						reader.update(Subscription::default().with_range(0..1)).unwrap();
						let mut ordered = reader.ordered();
						match ordered.poll_next_item(waiter) {
							Poll::Ready(Ok(Some(track::Item::Group(group)))) => {
								assert_eq!(group.start, 0);
								assert!(feed == Feed::Group || recovered, "read a group never delivered");
								self.reused |= recovered;
								got[i] += 1;
							}
							Poll::Pending => {
								assert!(feed != Feed::Group && !recovered, "missed the cached group");
								waiting[i] = Some(ordered);
							}
							_ => panic!("unexpected read {self:?}"),
						}
					}
				}
			}
			self.stale = stale.iter().filter(|&&s| s).count();
			let before = session.log.bi_opens();
			let fills = &mut serving.range_fills;
			while let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(waiter) {
				fills.push(fill);
			}
			fills.poll(&serve, &copy, Some(&tail), true, waiter).unwrap();
			self.owed = waiting.iter().flatten().count();
			// A new audience after a refusal can ask again. Overlapping
			// readers share one recovery and never trigger another.
			let opens = session.log.bi_opens();
			assert_eq!(
				opens - before,
				usize::from(!self.asked && self.owed > 0),
				"SentOnce {self:?}"
			);
			self.opened = opens;
			self.asked = fills.recovering();
			assert_eq!(self.asked, self.owed > 0, "unwanted recovery {self:?}");
			if let Event::Answer(ok) = *event {
				assert!(self.asked);
				let mut responses = vec![lite::SubscribeResponse::Start(lite::SubscribeStart {
					id: 0,
					start: Some(0),
					largest: lite::Edge::Unknown,
				})];
				if ok {
					let mut entries = serve.subscriber.subscribes.lock();
					let (&subscribe, entry) = entries.iter_mut().next().expect("recovery registered");
					let header = lite::Group {
						subscribe,
						key: 0,
						frame_start: 0,
					};
					let Open::Group(opened) = entry
						.open(&header, Version::Lite07, serve.subscriber.runtime.now())
						.unwrap()
					else {
						panic!("duplicate recovery")
					};
					let mut group = opened.group.into_inner();
					group
						.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
						.unwrap();
					group.finish_at(1).unwrap();
				} else {
					responses.push(lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: 0..1 }));
				}
				session.push(&encode_responses(Version::Lite07, responses));
				session.close(Close::Fin);
				fills.poll(&serve, &copy, Some(&tail), true, waiter).unwrap();
				for (i, slot) in waiting.iter_mut().enumerate() {
					let Some(reader) = slot else { continue };
					match reader.poll_next_item(waiter) {
						Poll::Ready(Ok(Some(track::Item::Group(group)))) if ok => {
							assert_eq!(group.start, 0);
							got[i] += 1;
						}
						Poll::Ready(Err(_)) if !ok => {}
						Poll::Ready(Ok(Some(track::Item::Gap { range, .. }))) if !ok => assert_eq!(range, 0..1),
						Poll::Pending => continue,
						_ => panic!("recovery answer changed"),
					}
					*slot = None;
					self.owed -= 1;
				}
				assert_eq!(session.log.bi_opens(), opens, "SentOnce");
				assert!(serve.subscriber.subscribes.lock().is_empty());
				// The next recovery opens a fresh stream.
				session.reopen();
				recovered |= ok;
				self.asked = false;
			}
			assert!(got.iter().all(|&n| n <= 1), "delivered twice {self:?}");
		}
	}
}

impl Machine for Relay {
	type Event = Event;
	type Output = ();

	fn step(&mut self, event: Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.events.push(event);
		kio::clock::sim::run_seeded(0, self.replay());
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let mut witnesses = 0;
		witnesses |= u8::from(self.stale == 1 && self.owed == 2 && self.asked);
		witnesses |= u8::from(self.opened == 2) << 1;
		witnesses |= u8::from(self.reused) << 2;
		WITNESSES.with(|seen| seen.set(seen.get() | witnesses));
		Ok(())
	}
}

impl Explore for Relay {
	fn events(&self, out: &mut Vec<Event>) {
		use Event::*;
		if self.asked {
			out.extend([Answer(true), Answer(false)]);
		}
		if !self.events.iter().any(|e| matches!(e, Arrive(_))) {
			out.extend(
				[
					Feed::Group,
					Feed::Drop,
					Feed::Old(Duration::from_millis(100)),
					Feed::Old(Duration::from_secs(1)),
				]
				.map(Arrive),
			);
		}
		// Three reader edits place the verdict and any recovery answer before, during
		// or after a full audience, a withdrawal or a widening, or a reader joining
		// once another's recovery was answered.
		if self
			.events
			.iter()
			.filter(|e| matches!(e, Join(_) | Leave(_) | Widen))
			.count() == 3
		{
			return;
		}
		for i in 0..3 {
			if !self.events.contains(&Join(i)) {
				out.push(Join(i));
			} else if !self.events.contains(&Leave(i)) {
				out.push(Leave(i));
				if i == 0 && !self.events.contains(&Widen) && !self.events.iter().any(|e| matches!(e, Arrive(_))) {
					out.push(Widen);
				}
			}
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		if self.owed == 0 { Ok(()) } else { Err("QuietIsSettled") }
	}
}

impl Fair for Relay {
	type Class = ();
	fn fairness(&self, event: &Event) -> Option<()> {
		matches!(event, Event::Answer(_)).then_some(())
	}
	fn strong(_: &()) -> bool {
		false
	}
}

#[test]
#[cfg_attr(miri, ignore = "replays relay histories")]
fn relay_settles_every_reader() {
	WITNESSES.with(|seen| seen.set(0));
	let report = klaw::checker(Relay::default())
		.live(&[Property::settles("Settled", |m: &Relay| m.owed == 0)])
		.unwrap();
	eprintln!("relay: {:?}", report);
	for (name, bit) in [
		("shared", 1),
		("asks again after a refusal", 2),
		("reuses a recovered group", 4),
	] {
		assert_ne!(WITNESSES.with(Cell::get) & bit, 0, "{name}");
	}
}
