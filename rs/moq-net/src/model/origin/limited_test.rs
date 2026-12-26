use super::*;

fn identity(name: &str) -> Identity {
	name.parse().unwrap()
}

fn path(path: &str) -> Path {
	Path::new(path).unwrap()
}

fn read(limited: &mut Limited) -> Option<Affected> {
	match limited.poll(&kio::Waiter::noop()) {
		Poll::Ready(moved) => Some(moved),
		Poll::Pending => None,
	}
}

#[test]
fn only_a_limited_identity_is_recorded_once_per_filing() {
	let mut changes = Changes::default();
	let mut limited = changes.subscribe();
	changes.record(&identity("i1"), &path("a"), 10);
	assert_eq!(read(&mut limited), None);
	changes.add(&identity("i1"));
	for at in ["a", "b", "a"] {
		changes.record(&identity("i1"), &path(at), 10);
	}
	changes.record(&identity("i2"), &path("a"), 10);
	let moved = ["b", "a"].map(|at| (identity("i1"), path(at))).to_vec();
	assert_eq!(read(&mut limited), Some(Affected::Filings(moved)));
	assert_eq!(read(&mut limited), None);
	changes.remove(&identity("i1"));
	assert!(changes.is_empty());
}

#[test]
fn a_reader_left_behind_judges_everything() {
	let mut changes = Changes::default();
	changes.add(&identity("i1"));
	let mut behind = changes.subscribe();
	for at in ["a", "b", "c"] {
		changes.record(&identity("i1"), &path(at), 2);
	}
	assert_eq!(read(&mut behind), Some(Affected::All));
	// One that keeps up reads only what changed.
	changes.record(&identity("i1"), &path("d"), 2);
	assert_eq!(
		read(&mut behind),
		Some(Affected::Filings(vec![(identity("i1"), path("d"))]))
	);
}

#[test]
fn a_held_identity_is_recorded_once_no_route_of_it_is_limited() {
	let mut changes = Changes::default();
	let mut limited = changes.subscribe();
	changes.add(&identity("i1"));
	let holds = [limited.hold(&identity("i1")), limited.hold(&identity("i1"))];
	changes.remove(&identity("i1"));
	for hold in holds {
		assert!(!changes.is_empty());
		changes.record(&identity("i1"), &path("a"), 10);
		assert!(read(&mut limited).is_some());
		drop(hold);
	}
	assert!(changes.is_empty());
	changes.record(&identity("i1"), &path("a"), 10);
	assert_eq!(read(&mut limited), None);
}
