//! Race an overlapping SKIP or DROP against a real group stream on a proven
//! tail. The stream stalls after its header until the peer ends it. The live
//! demand starts bounded to group 0, and widening it through the subscription
//! owes one more key, never a timer. The last reader leaving cancels the
//! subscription: the unfinished group leaves the cache, but a reader that
//! already holds it reads on until the stream ends. Aborting drops the
//! stream, as the driver that owns it does.
use super::accounting::Incoming;
use super::*;
use klaw::{Disabled, Machine};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Event {
	Header,
	Whole,
	/// A bare FIN: every frame sent arrived, which a skip leaves alone.
	Fin,
	/// A bare FIN on a group a Position End capped, which a skip supersedes.
	Slice,
	Reset,
	Skip,
	Drop,
	Extend,
	Unsubscribe,
	Abort,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct TailRun {
	events: Vec<Event>,
	/// A group stream is open, waiting on the peer.
	stalled: bool,
}

impl TailRun {
	async fn replay(&mut self) {
		let (serve, mut serving, tail, _broadcast) = lite07_serving(Duration::MAX).await;
		*tail.write().ok().unwrap() = Tail::proven();
		let copy = serving.serving.clone();
		let subscriber = &serve.subscriber;
		let _ = subscriber.peer_setup.set(lite::Setup::default());
		subscriber.subscribes.lock().insert(
			0,
			TrackEntry::accepted(copy.clone(), lite07(Some(Timescale::MILLI)), tail.clone()),
		);
		let cleanup = SubscriptionCleanup(subscriber.subscribes.clone(), subscriber.datagrams.clone());
		let bounded = |end| Some(Subscription::default().with_range(0..end));
		serve
			.handle_subscription(&mut serving.serving, &mut serving.sub, bounded(1), true)
			.await
			.unwrap();
		// A reader that took group 0 before the subscription went idle.
		let mut held: Option<group::Consumer> = None;
		let now = subscriber.runtime.now();
		let waiter = &kio::Waiter::noop();
		let mut settle = Settle::new(&subscriber.runtime, tail.consume());
		let mut stream: Option<(UniServe, Incoming)> = None;
		let mut pipe = None;
		let mut whole = false;
		let mut header = false;
		let mut verdict = None;
		let mut gone = false;
		let mut end = 1;
		for &event in &self.events {
			use Event::*;
			match event {
				Header => {
					let incoming = Incoming::default();
					incoming.push(&open_group_bytes(0, b'x'));
					stream = Some((
						UniServe::incoming(subscriber.clone(), incoming.clone()),
						incoming.clone(),
					));
					pipe = Some(incoming);
					header = true;
				}
				Whole | Fin | Slice | Reset => {
					let (_, incoming) = stream.as_ref().unwrap();
					match event {
						Whole | Fin => {
							if event == Whole {
								// GROUP_END one past frame 0.
								incoming.push(&[0, 1]);
							}
							incoming.end(None);
							whole = verdict != Some(Skip);
						}
						Slice => {
							if let Some(entry) = subscriber.subscribes.lock().get_mut(&0) {
								entry.capped.insert(0, None);
							}
							incoming.end(None);
						}
						_ => incoming.end(Some(crate::StreamError::Cancel.to_code())),
					}
				}
				Skip | Drop => {
					verdict = Some(event);
					let response = if event == Skip {
						lite::SubscribeResponse::Skip(lite::SubscribeSkip { groups: 0..2 })
					} else {
						lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: 0..2 })
					};
					serving.apply_response(&serve, response).unwrap();
				}
				Extend => {
					end = 2;
					serve
						.handle_subscription(&mut serving.serving, &mut serving.sub, bounded(2), true)
						.await
						.unwrap();
				}
				Unsubscribe => {
					serve
						.handle_subscription(&mut serving.serving, &mut serving.sub, None, true)
						.await
						.unwrap();
					gone = true;
				}
				Abort => {
					cleanup.abort(&Error::Session(crate::SessionError::Cancel));
					// The driver owns the stream and drops it.
					drop(stream.take());
					gone = true;
				}
			}
			if let Some((uni, _)) = &mut stream
				&& uni.poll_serve(waiter).is_ready()
			{
				stream = None;
			}
			self.stalled = stream.is_some();
			if event == Header && !self.stalled {
				// Only a verdict refuses a late copy, and a skip always does.
				assert!(verdict.is_some(), "{:?}", self.events);
				assert!(copy.consume().peek_group(0).is_none() || verdict == Some(Drop));
			}
			// A verdict ends the copy it supersedes, so its stream stops holding the writer.
			if matches!(event, Skip | Drop) {
				assert!(!self.stalled, "a verdict left its stream reading: {:?}", self.events);
			}
			if event == Header && self.stalled {
				let mut reader = copy.consume().peek_group(0).expect("the stream opened group 0");
				assert!(matches!(reader.poll_read_frame(waiter), Poll::Ready(Ok(Some(_)))));
				held = Some(reader);
			}
			if event == Unsubscribe && self.stalled {
				assert!(
					copy.consume().peek_group(0).is_none(),
					"an idle copy kept an unfinished group"
				);
			}
			// The held reader waits while the stream is open, and ends with it.
			if let Some(reader) = &mut held {
				let read = reader.poll_read_frame(waiter);
				assert_eq!(read.is_pending(), self.stalled, "{:?}: {read:?}", self.events);
				if read.is_ready() {
					held = None;
				}
			}
			if let Some(pipe) = &pipe
				&& !self.stalled
			{
				assert!(pipe.released(), "credit held after the stream ended: {:?}", self.events);
			}
			assert_eq!(tail.read().is_reading(), self.stalled, "{:?}", self.events);
			if verdict == Some(Skip) {
				assert_eq!(copy.skipped(0..1).is_empty(), whole, "{:?}", self.events);
				assert_eq!(
					copy.consume().peek_group(0).is_some(),
					whole,
					"SkipSupersedes {:?}",
					self.events
				);
			}
			if gone {
				assert!(subscriber.subscribes.lock().is_empty());
				if !self.stalled {
					assert!(tail.write().ok().unwrap().drop_groups(0..2, now).is_empty());
				}
				continue;
			}
			let answered = verdict.is_some() || (header && end == 1);
			assert_eq!(tail.read().covers(0..end), answered, "{:?}", self.events);
			assert_eq!(
				settle.poll(waiter, |t, now| t.answered(0..end, now)).is_ready(),
				answered && !self.stalled
			);
		}
	}
}

impl Machine for TailRun {
	type Event = Event;

	fn step(&self, event: Event, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		let next = cx.mutate();
		next.events.push(event);
		kio::clock::sim::run_seeded(0, next.replay());
		Ok(())
	}

	fn quiet(&self) -> Result<(), &'static str> {
		let torn = self
			.events
			.iter()
			.any(|e| matches!(e, Event::Unsubscribe | Event::Abort));
		if torn && !self.stalled {
			Ok(())
		} else {
			Err("PrematureStop")
		}
	}

	fn events(&self, out: &mut Vec<Event>) {
		use Event::*;
		if self.stalled {
			out.extend([Whole, Fin, Slice, Reset]);
		}
		if self.events.iter().any(|e| matches!(e, Unsubscribe | Abort)) {
			// Torn down: only the peer can still end a stream left to its reader.
			return;
		}
		out.extend([Unsubscribe, Abort]);
		if !self.events.contains(&Extend) {
			out.push(Extend);
		}
		if !self.events.contains(&Header) {
			out.push(Header);
		}
		if !self.events.contains(&Skip) && !self.events.contains(&Drop) {
			out.extend([Skip, Drop]);
		}
	}
}

#[test]
#[cfg_attr(miri, ignore = "replays subscription histories")]
fn skips_and_teardown_release_their_writers() {
	use Event::*;
	klaw::checker(TailRun::default())
		.cover("skip during a frame", |m| m.events == [Header, Slice, Skip])
		.cover("skip before the header", |m| m.events == [Skip, Header])
		.cover("frame after an unsubscribe", |m| {
			m.events == [Header, Extend, Unsubscribe, Whole]
		})
		.cover("skip after the end", |m| m.events == [Header, Fin, Skip])
		.cover("abort mid-group", |m| m.events == [Header, Abort])
		.check()
		.unwrap();
}
