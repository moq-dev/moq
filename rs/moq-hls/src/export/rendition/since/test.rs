use super::*;
use crate::export::{Kind, driver::Spawner, renditions::Producer};
use hang::catalog::{AudioCodec, AudioConfig};
use moq_net::Timestamp;
use std::time::Duration;

fn seconds(at: u64) -> u128 {
	Duration::from_secs(at).as_nanos()
}

// Compare the shared fold to walking each rendition's own window backwards from
// its newest update, excluding omissions and other tracks.
proptest::proptest! {
	#[test]
	fn individual_window(updates in proptest::collection::vec(proptest::option::of(proptest::bool::ANY), 1..100), start in 0usize..100) {
		let mut search = Search { start: start as u128, ..Default::default() };
		for (i, other) in updates.iter().enumerate() {
			search.update(i as u128, *other);
		}
		let mut latest = None;
		for (i, other) in updates.iter().enumerate().skip(start.min(updates.len()-1)).rev() {
			match other {
				Some(true) => break,
				Some(false) => latest = Some(i),
				None => continue,
			}
		}
		let expected = match latest {
			None => Reached::Unknown,
			Some(i) if i > start && updates[start..i].contains(&Some(true)) => Reached::From(i as u128),
			Some(_) => Reached::Whole,
		};
		proptest::prop_assert_eq!(search.result(), expected);
	}
}

#[test]
fn missing_switch_or_excess_changes_is_unknown() {
	let mut search = Search::default();
	search.update(0, Some(true));
	search.update(1, None);
	assert_eq!(search.result(), Reached::Unknown);
	search.update(2, Some(false));
	assert_eq!(search.result(), Reached::From(2));
	for i in 0..MAX_CHANGES {
		search.update(3 + i as u128, Some(true));
	}
	search.update(3 + MAX_CHANGES as u128, Some(false));
	assert_eq!(search.result(), Reached::Unknown);
}

#[tokio::test(start_paused = true)]
async fn shared_scan_covers_the_longest_reach() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let (origin, _driver) = moq_net::origin::Producer::new(Default::default());
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let (spawner, driver) = Spawner::new();
	let set = Producer::lazy(Duration::from_secs(16), spawner, false);
	let fanout = set.fanout();
	fanout.format.set(catalog::CatalogFormat::Hang).unwrap();
	let track = broadcast
		.create_track(
			hang::Catalog::DEFAULT_NAME,
			hang::Catalog::default_track_info().with_max_age(None),
		)
		.unwrap();
	let mut publisher =
		moq_json::snapshot::Producer::new(track, moq_json::snapshot::Config::default().with_deltas(false));
	let mut current = BTreeMap::new();
	for at in [0, 10, 15, 20, 35, 50] {
		let mut catalog: hang::Catalog = Default::default();
		for (name, interval, transition) in [("short", 1, 20), ("long", 10, 20), ("later", 1, 35)] {
			let mut audio = AudioConfig::new(AudioCodec::Opus, 48_000, if at < transition { 1 } else { 2 });
			audio.bitrate = Some(100_000 + at);
			if at == 10 {
				continue;
			}
			if at == 15 {
				audio.track = Some("elsewhere".into());
			}
			if at == 50 {
				let rendition = Rendition::audio(
					name.into(),
					&audio,
					&source,
					Duration::from_secs(interval),
					None,
					fanout.clone(),
				)
				.unwrap();
				current.insert(rendition.key(), Arc::new(rendition));
			}
			catalog.audio.renditions.insert(name.into(), audio);
		}
		publisher.update(&catalog, Timestamp::from_secs(at).unwrap()).unwrap();
	}
	fanout.since.sync(&current, Some(seconds(50)));
	tokio::spawn(driver.run());
	crate::bench::HISTORY_READS.set(0);
	crate::bench::HISTORY_UPDATES.set(0);
	for (name, expected) in [
		("short", Reached::Whole),
		("long", Reached::From(seconds(20))),
		("later", Reached::From(seconds(35))),
	] {
		let rendition = &current[&(Kind::Audio, name.into())];
		assert_eq!(kio::wait(|waiter| fanout.since.poll(rendition, waiter)).await, expected);
	}
	assert_eq!(crate::bench::HISTORY_READS.get(), 1);
	assert_eq!(crate::bench::HISTORY_UPDATES.get(), 6);
}

#[test]
fn churn_only_holds_the_latest_listing_and_relists_at_its_boundary() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let (origin, _driver) = moq_net::origin::Producer::new(Default::default());
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let (spawner, _driver) = Spawner::new();
	let set = Producer::lazy(Duration::from_secs(16), spawner, false);
	let fanout = set.fanout();
	fanout.format.set(catalog::CatalogFormat::Hang).unwrap();
	for batch in [0, 1, 2, 3, 0] {
		let mut catalog = hang::Catalog::default();
		catalog.sync.interval = Some(Duration::from_secs(2));
		for i in 0..limit::RENDITIONS {
			catalog
				.audio
				.renditions
				.insert(format!("{batch}-{i}"), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
		}
		set.sync_at(&source, &catalog, Some(seconds(10 + batch)));
		let summary = fanout.since.0.lock().unwrap();
		assert_eq!(summary.entries.len(), limit::RENDITIONS);
		assert!(
			summary
				.entries
				.keys()
				.all(|(_, name)| catalog.audio.renditions.contains_key(name))
		);
	}
	let rendition = set.get(Kind::Audio, "0-1").unwrap();
	assert_eq!(
		fanout.since.poll(&rendition, &kio::Waiter::noop()),
		Poll::Ready(Reached::Unknown)
	);
}
