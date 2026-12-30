//! Every track sums the same recorded events its own way, checked against sums taken from the
//! events themselves.

use super::*;

/// What one tier recorded at one path or label.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Recorded {
	bytes: u64,
	started: u64,
	ended: u64,
}

/// Keyed by tier label.
type Records = BTreeMap<(&'static str, Path), Recorded>;

/// Each tier's total over the rows whose path is at or under `prefix`.
fn sums(rows: &Records, prefix: &Path) -> BTreeMap<String, Recorded> {
	let mut sums = BTreeMap::<String, Recorded>::new();
	for ((tier, path), row) in rows {
		if path.strip_prefix(prefix).is_some() {
			let sum = sums.entry(tier.to_string()).or_default();
			sum.bytes += row.bytes;
			sum.started += row.started;
			sum.ended += row.ended;
		}
	}
	sums
}

fn traffic(usage: Usage) -> Recorded {
	Recorded {
		bytes: usage.publisher.bytes,
		started: usage.subscriber.announces_started,
		ended: usage.subscriber.announces_ended,
	}
}

fn sessions(presence: Presence) -> Recorded {
	Recorded {
		bytes: 0,
		started: presence.sessions_started,
		ended: presence.sessions_ended,
	}
}

/// Drop the tiers that recorded nothing, which a track may name or leave out.
fn moved(tiers: impl Iterator<Item = (String, Recorded)>) -> BTreeMap<String, Recorded> {
	tiers.filter(|(_, sum)| *sum != Recorded::default()).collect()
}

/// Paths and labels both draw from these. An escaped `/` belongs to its segment.
const PATHS: [&str; 7] = ["a", "a/x", "a/x/1", "a/y", r"a\/x/1", "b", "b/x"];
const TIERS: [&str; 2] = ["", "region/sjc"];
const HELD: [&str; 5] = ["", "a", "a/x", r"a\/x", "b"];

#[tokio::test(start_paused = true)]
async fn every_track_sums_what_was_recorded() {
	for seed in 0..6_u64 {
		let depth = (seed % 3) as usize;
		let origin = produce_origin();
		let producer = spawned(Producer::new(
			Config::new(origin.clone(), test_registry()).with_depth(depth),
		));
		let registry = producer.registry();
		let mut random = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
		let mut below = |limit: usize| {
			random ^= random << 13;
			random ^= random >> 7;
			random ^= random << 17;
			(random >> 32) as usize % limit
		};

		let tier = |label: &'static str| registry.tier(Tier::new(Path::from_static(label)));
		let info = |label: &'static str| moq_net::stats::SessionInfo::new(Path::from_static(label));
		let (mut paths, mut labels) = (Records::new(), Records::new());
		// Each tier's ingress is one session, which announces the paths.
		let ingress = TIERS.map(|label| {
			labels.entry((label, Path::from_static("b"))).or_default().started += 1;
			produce_origin().with_stats(tier(label).session(info("b")))
		});

		let (_, broadcast) = announced(&origin).await;
		let mut totals = reader::<TotalsFrame>(&broadcast, crate::TOTALS_TRACK).await;
		let mut total = TotalsFrame::new();
		let (mut prefixes, mut presence) = (Vec::new(), Vec::new());
		for held in HELD {
			prefixes.push((
				Path::from_static(held),
				hold_prefix(&broadcast, held).await,
				PrefixFrame::new(),
			));
			presence.push((
				Path::from_static(held),
				hold_presence(&broadcast, held).await,
				PresenceFrame::new(),
			));
		}

		let mut routes = BTreeMap::<(usize, &str), origin::Route>::new();
		let mut open = Vec::new();
		for _ in 0..40 {
			let (t, at) = (below(TIERS.len()), PATHS[below(PATHS.len())]);
			let key = (TIERS[t], Path::from_static(at));
			match below(5) {
				0 | 1 => {
					let bytes = below(100) as u64;
					paths.entry(key.clone()).or_default().bytes += bytes;
					moq_net::fuzz::bump_publisher_bytes(registry, key.1, &Tier::new(Path::from_static(key.0)), bytes);
				}
				2 => {
					if routes.remove(&(t, at)).is_some() {
						paths.get_mut(&key).unwrap().ended += 1;
					} else {
						paths.entry(key).or_default().started += 1;
						routes.insert((t, at), ingress[t].route(at, Default::default()).unwrap());
					}
				}
				3 => {
					labels.entry(key.clone()).or_default().started += 1;
					open.push((key.clone(), tier(key.0).session(info(at))));
				}
				_ => {
					if !open.is_empty() {
						let (key, _session) = open.swap_remove(below(open.len()));
						labels.get_mut(&key).unwrap().ended += 1;
					}
				}
			}
			drive_tick().await;

			let all = Path::empty();
			// An interval that changed nothing on a track writes nothing there.
			if let Some(next) = totals.try_last() {
				total = next;
			}
			let frame = &total;
			let read = |of: fn(&Totals) -> Recorded| moved(frame.iter().map(|(tier, total)| (tier.clone(), of(total))));
			let usage = |total: &Totals| {
				traffic(Usage {
					publisher: total.publisher,
					subscriber: total.subscriber,
					..Default::default()
				})
			};
			assert_eq!(read(usage), moved(sums(&paths, &all).into_iter()), "totals");
			assert_eq!(read(|total| sessions(total.sessions)), sums(&labels, &all), "totals");

			for (held, reader, frame) in &mut prefixes {
				if let Some(next) = reader.try_last() {
					*frame = next;
				}
				let read = frame.iter().map(|(tier, prefix)| {
					let rollup = Usage {
						publisher: prefix.publisher,
						subscriber: prefix.subscriber,
						..Default::default()
					};
					(tier.clone(), traffic(rollup))
				});
				assert_eq!(moved(read), moved(sums(&paths, held).into_iter()), "prefix {held}");
				for (tier, prefix) in &*frame {
					let own = paths.iter().find(|((of, path), _)| of == tier && path == held);
					assert_eq!(
						traffic(prefix.own.clone()),
						own.map(|(_, row)| *row).unwrap_or_default(),
						"{held}"
					);
				}
				// A child is listed while something beneath it is.
				for (t, at) in routes.keys() {
					let rest = Path::from_static(at).strip_prefix(held);
					if let Some(child) = rest
						.as_ref()
						.and_then(|rest| ancestors(rest.as_str()).next().unwrap().1)
					{
						let children = &frame[TIERS[*t]].children;
						assert!(children.contains_key(child), "{held}: {child} in {children:?}");
					}
				}
			}
			for (held, reader, frame) in &mut presence {
				if let Some(next) = reader.try_last() {
					*frame = next;
				}
				let own = labels.iter().filter(|((_, label), _)| label == held);
				let want = own.map(|((tier, _), row)| (tier.to_string(), *row));
				let read = frame.iter().map(|(tier, presence)| (tier.clone(), sessions(*presence)));
				assert_eq!(moved(read), want.collect(), "presence {held}");
			}
		}

		// Each bucket carries its own rows alone. None outlived the linger, so each is one run.
		let mut buckets = std::collections::BTreeSet::new();
		buckets.extend(
			paths
				.keys()
				.chain(labels.keys())
				.map(|(_, path)| bucket_key(path, depth)),
		);
		for bucket in buckets {
			let mine = |rows: &Records| -> Records {
				let mine = rows.iter().filter(|((_, path), _)| bucket_key(path, depth) == bucket);
				mine.map(|(key, row)| (key.clone(), *row)).collect()
			};
			let frame = read_bucket(&broadcast, bucket.as_str()).await;
			let read = |of: fn(&crate::Bucket) -> Recorded| {
				moved(frame.tiers.iter().map(|(tier, row)| (tier.clone(), of(row))))
			};
			let usage = |row: &crate::Bucket| {
				traffic(Usage {
					publisher: row.publisher,
					subscriber: row.subscriber,
					..Default::default()
				})
			};
			assert_eq!(
				read(usage),
				moved(sums(&mine(&paths), &Path::empty()).into_iter()),
				"bucket {bucket}"
			);
			assert_eq!(
				read(|row| sessions(row.sessions)),
				sums(&mine(&labels), &Path::empty()),
				"bucket {bucket}"
			);
			for row in frame.tiers.values() {
				for listed in row.paths.keys().chain(row.labels.keys()) {
					assert_eq!(bucket_key(&Path::new(listed).unwrap(), depth), bucket);
				}
			}
			for (t, at) in routes
				.keys()
				.filter(|(_, at)| bucket_key(&Path::from_static(at), depth) == bucket)
			{
				let row = &frame.tiers[TIERS[*t]].paths[*at];
				assert_eq!(
					row.subscriber.announces_started - row.subscriber.announces_ended,
					1,
					"{at}"
				);
			}
		}
	}
}

/// A path's row carries its egress, the name bytes its announce cost and when it was announced,
/// and nothing for the side or the tier that never moved.
#[tokio::test(start_paused = true)]
async fn a_path_row_carries_only_what_moved() {
	let (producer, origin) = test_producer(None);
	let before = unix_millis(kio::clock::wall());
	let _announced = feed(producer.registry(), Tier::default(), "foo/idle", false, 0, 0).await;
	let _read = feed(producer.registry(), Tier::default(), "foo/bar", true, 1, 42).await;
	let after = unix_millis(kio::clock::wall());
	let (_, broadcast) = announced(&origin).await;
	let mut first = None;
	for _ in 0..3 {
		drive_tick().await;
		let frame = read_bucket(&broadcast, "").await;
		assert_eq!(
			frame.tiers.keys().collect::<Vec<_>>(),
			[""],
			"an idle tier never surfaces"
		);
		let row = &frame.tiers[""].paths["foo/bar"];
		let sent = row.publisher;
		assert_eq!((sent.bytes, sent.frames, sent.groups), (42, 1, 1));
		assert_eq!((sent.broadcasts_started, sent.subscriptions_started), (1, 1));
		assert_eq!(row.subscriber, Traffic::default(), "the local source is untagged");

		let idle = &frame.tiers[""].paths["foo/idle"];
		assert_eq!(idle.publisher.announces_started, 1);
		assert_eq!(idle.publisher.announced_bytes, "foo/idle".len() as u64);
		assert_eq!(
			(idle.publisher.broadcasts_started, idle.publisher.subscriptions_started),
			(0, 0)
		);
		let at = idle.announced.publisher.expect("the egress announce is held");
		assert!((before..=after).contains(&at), "{at} outside {before}..={after}");
		assert_eq!(*first.get_or_insert(at), at, "the start holds across drains");
		assert_eq!(idle.announced.subscriber, None);
	}
	let totals = broadcast.track(crate::TOTALS_TRACK).unwrap().info().await.unwrap();
	assert_eq!(totals.compression, moq_net::track::Compression::Deflate);
}
