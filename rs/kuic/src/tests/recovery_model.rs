//! Check the actual alarm, probe transmission and ACK path across a finite outage.
//! Restoring the link is the one step it takes to recover, after any number of drops.

use super::*;
use crate::path::Id;
use klaw::{Disabled, Machine, Property};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Action {
	DropFlight,
	Restore,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Recovery {
	actions: Vec<Action>,
	acknowledged: bool,
}

impl Machine for Recovery {
	type Event = Action;

	fn step(&self, event: Action, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		let next = cx.mutate();
		next.actions.push(event);
		crate::entropy::reseed(0);
		let mut pair = Pair::default();
		pair.latency = Duration::from_millis(10);
		let (ch, _) = pair.connect();
		let stream = pair.client_streams(ch).open(Dir::Uni, Default::default()).unwrap();
		assert_eq!(pair.client_send(ch, stream).write(&mut &b"x"[..]).unwrap(), 1);
		pair.client.drive_outgoing(pair.time);
		for &a in &next.actions {
			assert!(!pair.client.outbound.is_empty());
			let conn = pair.client_conn_mut(ch);
			assert!(conn.bytes_in_flight() > 0);
			let before = conn.packet_numbers(SpaceId::Data).0;
			let due = conn
				.loss_detection_at(Id::ZERO)
				.expect("unanswered data needs a recovery timer");
			assert!(due > pair.time);
			if a == Action::Restore {
				assert!(!pair.drive_bounded());
				next.acknowledged = pair.client_send(ch, stream).acked_len() == 1;
				assert_eq!(pair.client_conn_mut(ch).loss_detection_at(Id::ZERO), None);
				break;
			}
			pair.client.outbound.clear();
			pair.time = due;
			pair.client.drive_outgoing(due);
			let conn = pair.client_conn_mut(ch);
			assert!(conn.packet_numbers(SpaceId::Data).0 > before);
			assert!(conn.pto_count(Id::ZERO).unwrap() > 0);
		}
		Ok(())
	}

	fn events(&self, out: &mut Vec<Action>) {
		if !self.actions.contains(&Action::Restore) {
			if self.actions.len() < 3 {
				out.push(Action::DropFlight);
			}
			out.push(Action::Restore);
		}
	}
	fn quiet(&self) -> Result<(), &'static str> {
		self.acknowledged.then_some(()).ok_or("delivery stalled")
	}
}

#[test]
fn pto_rearms_until_recovery() {
	klaw::checker(Recovery::default())
		.cover("recovery after every drop", |s| s.acknowledged && s.actions.len() == 4)
		.properties(&[Property::recoverable_within("Acked", 1, |s: &Recovery| s.acknowledged)])
		.unwrap();
}
