use super::*;

impl Rendition {
	/// Stop cutting parts, as when a segment's bytes stall, while still following the window.
	pub(crate) fn stall_cuts(&self) {
		let stalled = self.fanout.spawn(|_: &kio::Waiter| Poll::Pending);
		self.watcher.lock().unwrap().parts = Some(stalled);
	}
}

#[test]
fn missing_entries_are_outside_the_cutting_horizon() {
	let index = Index {
		listed: Some(7),
		..Index::default()
	};
	let generation: Option<Arc<str>> = None;
	let tag: Arc<str> = Arc::from("video");
	let groups = grid::Groups::one(0);

	assert!(!index.is_cutting(&generation, &tag, 6, &groups));
	assert!(!index.is_listed_cutting(&generation, &tag, 6, &groups));
	assert!(!index.is_listed_cutting(&generation, &tag, 7, &groups));
}

#[test]
fn only_the_published_edge_can_hold_a_cutting_row() {
	let generation: Option<Arc<str>> = None;
	let tag: Arc<str> = Arc::from("video");
	let groups = grid::Groups::one(0);
	let key = (generation.clone(), tag.clone(), 7, groups.first());
	let mut cuts = HashMap::new();
	cuts.insert(key, Entry::Cutting(Vec::new()));
	let index = Index {
		listed: Some(7),
		cuts,
		..Index::default()
	};

	assert!(index.is_listed_cutting(&generation, &tag, 7, &groups));
	assert!(!index.is_listed_cutting(&generation, &tag, 6, &groups));
}

#[test]
fn unavailable_entries_are_not_publishable() {
	let generation: Option<Arc<str>> = None;
	let tag: Arc<str> = Arc::from("video");
	let groups = grid::Groups::one(0);
	let key = (generation.clone(), tag.clone(), 7, groups.first());
	let mut cuts = HashMap::new();
	cuts.insert(key, Entry::Unavailable);
	let index = Index {
		cuts,
		..Index::default()
	};

	assert!(index.is_unavailable(&generation, &tag, 7, &groups));
	assert!(!index.is_unavailable(&generation, &tag, 8, &groups));
}
