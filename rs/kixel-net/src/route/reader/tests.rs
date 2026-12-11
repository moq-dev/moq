use super::*;

fn p(path: &str) -> Path {
	Path::new(path).expect("a path")
}

fn shown(presented: bool) -> Option<Shown<u64>> {
	Some(Shown {
		item: 0,
		available: true,
		presented,
	})
}

fn kinds(reader: &mut Reader<u64, u64>) -> Vec<(String, Kind)> {
	(reader.events().into_iter())
		.map(|event| (event.claim.to_string(), event.kind))
		.collect()
}

/// A claim presented at a narrower region that goes while the claim it stood for is
/// still shown moved up to it, so it went offline there, never ended, even when its
/// origin withdrew it. One its origin announced there ends, whatever is above it.
#[test]
fn a_presented_claim_that_moved_up_goes_offline() {
	let mut reader = Reader::<u64, u64>::default();
	let now = BTreeMap::from([
		(p("a"), shown(false)),
		(p("a/b"), shown(true)),
		(p("a/c"), shown(false)),
	]);
	reader.apply(1, |_| true, now, |_| false);
	reader.events();
	reader.apply(1, |_| true, BTreeMap::from([(p("a/b"), None)]), |_| true);
	assert_eq!(kinds(&mut reader), [("a/b".to_string(), Kind::Offline)]);
	reader.apply(1, |_| true, BTreeMap::from([(p("a/c"), None)]), |_| true);
	assert_eq!(kinds(&mut reader), [("a/c".to_string(), Kind::End)]);
}
