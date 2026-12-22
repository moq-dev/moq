use super::*;
use crate::Prefix;
use kio::clock::Wall;
use std::time::Duration;

fn prefixes(texts: &[&str]) -> Prefixes {
	texts.iter().map(|text| text.parse::<Prefix>().unwrap()).collect()
}

/// Every grant whose verbs each hold one of a few sets, with and without an expiry.
fn grants() -> Vec<Grant> {
	let sets = [&[][..], &["a"], &["a/b", "c"], &[""]].map(prefixes);
	let mut grants = Vec::new();
	for publish in &sets {
		for subscribe in &sets {
			for dial in &sets {
				for accept in &sets {
					let grant = Grant::default()
						.with_publish(publish.clone())
						.with_subscribe(subscribe.clone())
						.with_dial(dial.clone())
						.with_accept(accept.clone());
					grants.push(grant.clone());
					grants.push(grant.with_expires(Wall::UNIX_EPOCH + Duration::from_secs(9)));
				}
			}
		}
	}
	grants
}

#[test]
fn presets_grant_their_verbs_everywhere() {
	let (all, none) = (Prefixes::all(), Prefixes::new());
	let verbs = |grant: Grant| {
		assert_eq!(grant.expires, None);
		[grant.publish, grant.subscribe, grant.dial, grant.accept]
	};
	assert_eq!(verbs(Grant::all()), [&all, &all, &all, &all].map(Clone::clone));
	assert_eq!(verbs(Grant::moq()), [&all, &all, &none, &none].map(Clone::clone));
	assert_eq!(verbs(Grant::tunnel()), [&none, &none, &all, &all].map(Clone::clone));
	assert_eq!(Grant::union([&Grant::moq(), &Grant::tunnel()]), Grant::all());
	assert_eq!(Grant::moq().intersect(&Grant::tunnel()), Grant::default());
}

/// Each builder replaces only its own field, and an expiry can be lifted again.
#[test]
fn builders_replace_one_field() {
	let at = Wall::UNIX_EPOCH + Duration::from_secs(9);
	let grant = Grant::all()
		.with_publish(prefixes(&["p"]))
		.with_subscribe(prefixes(&["s"]))
		.with_dial("d".parse::<Prefix>().unwrap())
		.with_accept(prefixes(&["a"]))
		.with_expires(at);
	assert_eq!(grant.publish, prefixes(&["p"]));
	assert_eq!(grant.subscribe, prefixes(&["s"]));
	assert_eq!(grant.dial, prefixes(&["d"]));
	assert_eq!(grant.accept, prefixes(&["a"]));
	assert_eq!(grant.expires, Some(at));
	assert_eq!(grant.with_expires(None).expires, None);
}

/// `all` is the identity of `intersect` and `default` that of `union`, and both combine
/// each verb from that verb alone.
#[test]
fn union_and_intersect_keep_verbs_apart() {
	let grants = grants();
	for a in &grants {
		assert_eq!(&Grant::all().intersect(a), a);
		assert_eq!(&a.intersect(&Grant::all()), a);
		assert_eq!(&Grant::union([a, &Grant::default()]), a);
	}
	// A sample of pairs: every verb set meets every other.
	for a in grants.iter().step_by(7) {
		for b in grants.iter().step_by(5) {
			let (both, either) = (a.intersect(b), Grant::union([a, b]));
			for verb in [
				(|grant| &grant.publish) as fn(&Grant) -> &Prefixes,
				|grant| &grant.subscribe,
				|grant| &grant.dial,
				|grant| &grant.accept,
			] {
				assert_eq!(verb(&both), &verb(a).intersect(verb(b)));
				assert_eq!(
					verb(&either),
					&verb(a).iter().chain(verb(b).iter()).cloned().collect::<Prefixes>()
				);
			}
			assert_eq!(both.expires, a.expires.or(b.expires));
			assert_eq!(either.expires, both.expires);
		}
	}
}
