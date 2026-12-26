//! Both ends drive the real connection. GOAWAY can cross another
//! GOAWAY, a range change, or the reader leaving. Quiesce and close
//! from either side, including with an unfinished group on abort.
use super::*;
use klaw::{Disabled, Explore, Machine};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Event {
	Drain(usize),
	Update,
	Leave,
	Close(usize),
	Abort(usize),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Connection(Vec<Event>);

impl Connection {
	async fn replay(&self) {
		let Setup {
			pair,
			track,
			remote,
			broadcast: _route,
		} = setup("moq-lite-07").await;
		let ends = [pair.client, pair.server];
		let mut group = track.append_next().unwrap();
		group.write_frame(Frame::new(Timestamp::ZERO, b"x".as_slice())).unwrap();
		let mut reader = remote.track("video").unwrap().subscribe(None).await.unwrap();
		let received = reader.recv_group().await.unwrap().unwrap();
		assert_eq!(received.start, 0);
		let mut live = Some((reader, received));
		for &event in &self.0 {
			use Event::*;
			match event {
				Drain(i) => {
					ends[i].goaway(crate::goaway::Goaway::new()).unwrap();
					let peer = ends[1 - i].draining();
					kio::wait(|w| peer.poll(w)).await.unwrap();
					assert!(ends[i].goaway(crate::goaway::Goaway::new()).is_err());
				}
				Update => live
					.as_mut()
					.unwrap()
					.0
					.update(crate::track::Subscription::default().with_range(0..2))
					.unwrap(),
				Leave => {
					drop(live.take());
					for end in &ends {
						settles(end, "reader left").await;
					}
				}
				Close(i) | Abort(i) => {
					if matches!(event, Close(_)) {
						group.finish().unwrap();
						let _finished = track.finish().unwrap();
						ends[i].clone().close().await.unwrap();
					} else {
						ends[i].abort(crate::Error::Session(crate::SessionError::Cancel));
					}
					for end in &ends {
						assert!(matches!(
							end.closed().await,
							crate::Error::Session(crate::SessionError::Cancel)
						));
						settles(end, "closed session still busy").await;
					}
					return;
				}
			}
			assert!(ends.iter().all(|end| idle(end) == live.is_none()), "{:?}", self.0);
		}
	}
}

impl Machine for Connection {
	type Event = Event;
	type Output = ();
	fn step(&mut self, event: Event, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.0.push(event);
		kio::clock::sim::run_seeded(0, Box::pin(self.replay()));
		Ok(())
	}
}

impl Explore for Connection {
	fn quiet(&self) -> Result<(), &'static str> {
		if matches!(self.0.last(), Some(Event::Close(_) | Event::Abort(_))) {
			Ok(())
		} else {
			Err("PrematureStop")
		}
	}

	fn events(&self, out: &mut Vec<Event>) {
		use Event::*;
		if matches!(self.0.last(), Some(Close(_) | Abort(_))) {
			return;
		}
		out.extend([Close(0), Close(1), Abort(0), Abort(1)]);
		if !self.0.contains(&Leave) {
			out.push(Leave);
			if !self.0.contains(&Update) {
				out.push(Update);
			}
		}
		for i in 0..2 {
			if !self.0.contains(&Drain(i)) {
				out.push(Drain(i));
			}
		}
	}
}

#[test]
#[cfg_attr(miri, ignore = "replays in-memory connections")]
fn both_ends_release_their_work() {
	let stats = klaw::checker(Connection::default()).check().unwrap();
	// All permutations of the two drains, update and leave where the
	// update precedes leave, plus their prefixes and four terminal events.
	assert_eq!(stats.distinct, (1 + 4 + 11 + 18 + 12) * 5);
}
