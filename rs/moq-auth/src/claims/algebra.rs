//! A finite tree of segment vectors is the oracle. Flatten only at the API
//! boundary so the oracle shares no path operations with the implementation.

use super::{Claims, Permissions, Scope};
use crate::{Prefix, Prefixes};

const TREE: &[&[&str]] = &[
	&[],
	&["live"],
	&["live", "cam"],
	&["live", ".meta"],
	&["lively"],
	&[r"live\/cam"],
	&[r"live\\"],
	&[r"live\\", "cam"],
];

fn prefix(parts: &[&str]) -> Prefix {
	parts.join("/").parse().unwrap()
}

#[test]
fn intersection_is_pointwise_conjunction() {
	for a in TREE {
		for b in TREE {
			let left = Prefixes::from(prefix(a));
			let right = Prefixes::from(prefix(b));
			let both = left.intersect(&right);
			for path in TREE {
				assert_eq!(
					both.matches(&path.join("/")),
					path.starts_with(a) && path.starts_with(b)
				);
			}
		}
	}
}

#[test]
fn delegation_and_rebasing_preserve_each_role() {
	for publish in TREE {
		for subscribe in TREE {
			let scope = Scope::new("", prefix(publish), prefix(subscribe));
			for root in TREE {
				// Express one requested subtree two ways, moving its final
				// segment across the root boundary when there is one.
				for split in root.len().saturating_sub(1)..=root.len() {
					let mut claims = Claims::default().with_root(root[..split].join("/"));
					let requested = prefix(&root[split..]);
					for (write, read) in [(true, false), (false, true), (true, true)] {
						claims.publish.path = write.then(|| requested.clone()).into_iter().collect();
						claims.subscribe.path = read.then(|| requested.clone()).into_iter().collect();
						assert_eq!(
							scope.allows(&claims),
							(!write || root.starts_with(publish)) && (!read || root.starts_with(subscribe))
						);
					}
				}
			}

			let claims = Claims::default()
				.with_publish([prefix(publish)])
				.with_subscribe([prefix(subscribe)]);
			let claims: Claims = serde_json::from_slice(&serde_json::to_vec(&claims).unwrap()).unwrap();
			for mount in TREE {
				let actual = claims.authorize(&mount.join("/")).ok();
				let relative = |parts: &[&str]| -> Prefixes {
					if mount.starts_with(parts) {
						Prefixes::all()
					} else {
						parts.strip_prefix(*mount).map(prefix).into_iter().collect()
					}
				};
				let expected = Permissions::new(relative(publish), relative(subscribe));
				assert_eq!(actual, (!expected.is_empty()).then_some(expected));
			}
		}
	}
}

/// The token's signed window and both key lookup orders agree on the
/// half-open interval, including immediately before and at either boundary.
#[kio::test]
async fn signed_window_never_reopens() {
	use crate::{Algorithm, SigningKey, VerifyingSet};
	use std::time::Duration;

	let key = |name: &str| SigningKey::generate(Algorithm::HS256, Some(name.parse().unwrap())).unwrap();
	let signer = key("source")
		.with_scope(Scope::new("live", Prefixes::all(), Prefixes::new()))
		.unwrap();
	let other = key("other");
	let sets = [
		VerifyingSet::new([signer.verifying().unwrap(), other.verifying().unwrap()]).unwrap(),
		VerifyingSet::new([other.verifying().unwrap(), signer.verifying().unwrap()]).unwrap(),
	];
	let now = kio::clock::wall();
	let claims = Claims::default()
		.with_root("live")
		.with_publish([prefix(&["cam"])])
		.with_not_before(now + Duration::from_secs(1))
		.with_expires(now + Duration::from_secs(3));
	let token = signer.sign(&claims).unwrap();
	let mut previous = 0;
	for millis in [0, 999, 1000, 2999, 3000, 3001, 4000] {
		if millis > previous {
			kio::clock::sleep(Duration::from_millis(millis - previous)).await;
		}
		previous = millis;
		for set in &sets {
			assert_eq!(
				set.verify(&token).ok().as_ref(),
				(1000..3000).contains(&millis).then_some(&claims)
			);
		}
	}
}
