use super::*;

fn asking() -> Asking {
	Asking {
		priority: 0,
		order: Order::Ascending,
		max_age: std::time::Duration::MAX,
	}
}

fn ask_from(start: u64, end: u64, frame_end: Option<u64>) -> Ask {
	Ask {
		start: Position::group(start),
		end,
		frame_end,
		skips: Default::default(),
		asking: asking(),
	}
}

fn ask(end: u64, frame_end: Option<u64>) -> Ask {
	ask_from(10, end, frame_end)
}

#[test]
fn displaced_last_group_remains_joinable_after_wider_withdrawal() {
	let shared = kio::Shared::new(FillState::default());
	let first = {
		let mut fills = shared.lock();
		fills.add_handler();
		let (joins, _) = fills.join(&shared, &ask(13, Some(5)));
		assert_eq!(joins[0].id, 0);
		assert_eq!(fills.pop(), Some(0));
		drop(fills);
		joins
	};

	let second = {
		let mut fills = shared.lock();
		let (joins, _) = fills.join(&shared, &ask_from(12, 13, None));
		assert_eq!(joins.len(), 1);
		assert_eq!(joins[0].id, 1);
		drop(fills);
		joins
	};
	assert_eq!(shared.lock().asking_from(12, 0, Some(5)), Some(0));

	shared.lock().withdraw(1);
	assert_eq!(shared.lock().asking_from(12, 0, Some(5)), Some(0));
	drop(second);
	drop(first);
}

#[test]
fn unrouted_index_tracks_split_and_cleanup() {
	let mut fills = FillState::default();
	fills.mark_unrouted(7, 10..13);
	fills.mark_unrouted(8, 11..12);
	assert_eq!(fills.unrouted.get(&10), Some(&BTreeSet::from([7])));
	assert_eq!(fills.unrouted.get(&11), Some(&BTreeSet::from([7, 8])));
	fills.clear_unrouted(8, 11..12);
	assert_eq!(
		fills.unrouted.range(..=11).next_back().map(|(_, ids)| ids),
		Some(&BTreeSet::from([7]))
	);
	fills.clear_unrouted(7, 10..13);
	assert!(fills.unrouted.is_empty());
}

#[cfg(feature = "async")]
#[test]
fn is_empty_includes_unrouted_index() {
	let mut fills = FillState::default();
	assert!(fills.is_empty());
	fills.mark_unrouted(7, 10..11);
	assert!(!fills.is_empty());
	fills.clear_unrouted(7, 10..11);
	assert!(fills.is_empty());
}
