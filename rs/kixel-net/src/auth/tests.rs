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
	for at in 0..sets.len().pow(6) as u32 {
		let set = |verb: u32| sets[at as usize / sets.len().pow(verb) % sets.len()].clone();
		let grant = Grant::default()
			.with_publish(set(0))
			.with_subscribe(set(1))
			.with_dial(set(2))
			.with_accept(set(3))
			.with_push(set(4))
			.with_listen(set(5));
		grants.push(grant.clone());
		grants.push(grant.with_expires(Wall::UNIX_EPOCH + Duration::from_secs(9)));
	}
	grants
}

#[test]
fn presets_grant_their_verbs_everywhere() {
	let (all, none) = (Prefixes::all(), Prefixes::new());
	let verbs = |grant: Grant| {
		assert_eq!(grant.expires, None);
		[
			grant.publish,
			grant.subscribe,
			grant.dial,
			grant.accept,
			grant.push,
			grant.listen,
		]
	};
	assert_eq!(verbs(Grant::all()), [&all; 6].map(Clone::clone));
	assert_eq!(
		verbs(Grant::moq()),
		[&all, &all, &none, &none, &none, &none].map(Clone::clone)
	);
	assert_eq!(
		verbs(Grant::tunnel()),
		[&none, &none, &all, &all, &none, &none].map(Clone::clone)
	);
	let push = Grant::default().with_push(all.clone()).with_listen(all.clone());
	assert_eq!(Grant::union([&Grant::moq(), &Grant::tunnel(), &push]), Grant::all());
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
		.with_push(prefixes(&["u"]))
		.with_listen(prefixes(&["l"]))
		.with_expires(at);
	assert_eq!(grant.publish, prefixes(&["p"]));
	assert_eq!(grant.subscribe, prefixes(&["s"]));
	assert_eq!(grant.dial, prefixes(&["d"]));
	assert_eq!(grant.accept, prefixes(&["a"]));
	assert_eq!(grant.push, prefixes(&["u"]));
	assert_eq!(grant.listen, prefixes(&["l"]));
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
	for a in grants.iter().step_by(127) {
		for b in grants.iter().step_by(83) {
			let (both, either) = (a.intersect(b), Grant::union([a, b]));
			for verb in [
				(|grant| &grant.publish) as fn(&Grant) -> &Prefixes,
				|grant| &grant.subscribe,
				|grant| &grant.dial,
				|grant| &grant.accept,
				|grant| &grant.push,
				|grant| &grant.listen,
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
