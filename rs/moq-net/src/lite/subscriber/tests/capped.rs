//! A route handover caps the copy it replaces mid-group, so a long-lived subscription is capped
//! at one group after another. Only the ones whose stream may still end here need remembering.

use super::accounting::Incoming;
use super::*;

/// A cap outlives later ones while its stream is in flight, so the bare FIN still marks the
/// copy cut short, and is forgotten once its group is accounted for, however it was.
#[kio::test]
async fn caps_are_kept_only_while_their_groups_are_in_flight() {
	const CAPS: u64 = 60;
	let (serve, mut serving, tail, _broadcast) = lite07_serving(Duration::MAX).await;
	*tail.write().ok().unwrap() = Tail::proven();
	let copy = serving.serving.clone();
	let subscriber = &serve.subscriber;
	let _ = subscriber.peer_setup.set(lite::Setup::default());
	subscriber.subscribes.lock().insert(
		0,
		TrackEntry::accepted(copy.clone(), lite07(Some(Timescale::MILLI)), tail.clone()),
	);
	let waiter = &kio::Waiter::noop();
	let mut open: Option<(u64, UniServe, Incoming)> = None;
	for key in 1..=CAPS {
		let demand = Subscription {
			cap: Some(Position::new(key, 1)),
			..Subscription::default().with_range(0..key)
		};
		serve
			.handle_subscription(&mut serving.serving, &mut serving.sub, Some(demand), true)
			.await
			.unwrap();
		{
			let subscribes = subscriber.subscribes.lock();
			let entry = subscribes.get(&0).unwrap();
			assert!(entry.capped.contains_key(&key));
			// This cap, the stream still open below it, and the one that ended since the last.
			assert!(entry.capped.len() <= 3, "kept {:?}", entry.capped);
		}

		// The stream the previous cap left open ends only now, under a later cap.
		if let Some((key, mut stream, incoming)) = open.take() {
			assert!(subscriber.subscribes.lock().get(&0).unwrap().capped.contains_key(&key));
			incoming.end(None);
			assert!(stream.poll_serve(waiter).is_ready());
			assert!(
				copy.consume().fetch_group(key, None).now_or_never().is_none(),
				"a copy cut short at a cap answered for the whole of group {key}"
			);
		}

		match key % 3 {
			// Never opened: the publisher gave it up.
			0 => serving
				.apply_response(
					&serve,
					lite::SubscribeResponse::Drop(lite::SubscribeDrop { groups: key..key + 1 }),
				)
				.unwrap(),
			// Opened, then reset or left open past the next cap.
			kind => {
				let incoming = Incoming::default();
				incoming.push(&open_group_bytes(key, b'x'));
				let mut stream = UniServe::incoming(subscriber.clone(), incoming.clone());
				assert!(stream.poll_serve(waiter).is_pending());
				if kind == 1 {
					incoming.end(Some(crate::StreamError::Cancel.to_code()));
					assert!(stream.poll_serve(waiter).is_ready());
				} else {
					open = Some((key, stream, incoming));
				}
			}
		}
	}
}

/// A publisher that never accounts for the groups it is capped at costs a fixed amount.
#[kio::test]
async fn caps_of_groups_never_accounted_for_are_bounded() {
	let tail = kio::Producer::new(Tail::proven());
	let mut entry = TrackEntry::new(None, tail);
	let max = crate::ledger::MAX_RUNS as u64;
	// Seeded, since every mark scans the ones before it.
	entry.capped = (0..max).map(|key| (key, None)).collect();
	for key in max..max + 3 {
		entry.mark_capped(key, None);
		assert_eq!(entry.capped.len() as u64, max);
		assert!(entry.capped.contains_key(&key), "the latest cap was forgotten");
	}
}
