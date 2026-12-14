use proptest::prelude::*;

use super::Tally;
use crate::{Prefixes, auth::Grant};

/// Prefixes drawn from a small tree, so grants nest, overlap, and repeat.
fn prefixes() -> impl Strategy<Value = Prefixes> {
	let prefix = prop::sample::select(vec!["", "a", "a/b", "a/b/c", "a/c", "b", "b/a", "c\\/d", "c"]);
	prop::collection::vec(prefix, 0..4).prop_map(|texts| {
		texts
			.into_iter()
			.map(|text| text.parse().expect("a valid prefix"))
			.collect()
	})
}

fn grant() -> impl Strategy<Value = Option<Grant>> {
	let expires = prop::option::of((1u64..4).prop_map(kio::clock::Wall::from_unix_secs));
	prop::option::of(
		(prefixes(), prefixes(), expires).prop_map(|(publish, subscribe, expires)| {
			let mut grant = Grant::default();
			grant.publish = publish;
			grant.subscribe = subscribe;
			grant.expires = expires;
			grant
		}),
	)
}

proptest! {
	/// Replacing grants one at a time keeps the union [`Grant::union`] rebuilds from all of
	/// them, and says it changed exactly when it did.
	#[test]
	fn matches_rebuilt_union(steps in prop::collection::vec((0usize..3, grant()), 1..24)) {
		let mut tally = Tally::default();
		let mut slots: [Option<Grant>; 3] = Default::default();
		let mut union = Grant::union(std::iter::empty());
		for (slot, grant) in steps {
			let changed = tally.replace(slots[slot].as_ref(), grant.as_ref());
			slots[slot] = grant;
			let rebuilt = Grant::union(slots.iter().flatten());
			prop_assert_eq!(&tally.union(), &rebuilt);
			prop_assert_eq!(changed, rebuilt != union);
			prop_assert_eq!(tally.is_empty(), slots.iter().all(|slot| slot.as_ref().is_none_or(|grant| *grant == Grant::default())));
			union = rebuilt;
		}
	}
}
