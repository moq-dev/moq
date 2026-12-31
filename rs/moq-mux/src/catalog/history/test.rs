use super::*;
pub(crate) use crate::test_support::history::*;

#[tokio::test(start_paused = true)]
async fn an_unparsable_update_is_skipped() {
	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(format.track(), hang::Catalog::default_track_info())
			.unwrap();
		let valid = match format {
			CatalogFormat::Hang => serde_json::to_string(&hang::Catalog::<()>::default()).unwrap(),
			CatalogFormat::Msf => r#"{"version":1,"tracks":[]}"#.to_string(),
		};
		for (at, payload) in [(0, valid.clone()), (1_000, "{".to_string()), (2_000, valid)] {
			let group = track.append_group(moq_net::frame::Frame::new(ms(at), payload)).unwrap();
			drop(group.finish_at(at + 1).unwrap());
		}
		assert_eq!(read(&broadcast, format, None..None).await, [0, 2_000], "{format:?}");
	}
}

/// When the update in force at the span's start can't be read, the one before it answers, however
/// far back.
#[tokio::test(start_paused = true)]
async fn a_span_starts_before_an_unreadable_update() {
	for finished in [false, true] {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let format = CatalogFormat::Hang;
		let track = broadcast
			.create_track(format.track(), hang::Catalog::default_track_info().with_max_age(None))
			.unwrap();
		let valid = serde_json::to_string(&hang::Catalog::<()>::default()).unwrap();
		for (at, payload) in [
			(5_000, valid.clone()),
			(100_000, "{".to_string()),
			(130_000, valid),
			(150_000, "{".to_string()),
		] {
			let group = track.append_group(moq_net::frame::Frame::new(ms(at), payload)).unwrap();
			drop(group.finish().unwrap());
		}
		let _finished = finished.then(|| track.clone().finish().unwrap());
		assert_eq!(read(&broadcast, format, Some(120_000)..None).await, [5_000, 130_000]);
		assert_eq!(read(&broadcast, format, Some(120_000)..Some(125_000)).await, [5_000]);
		assert_eq!(read(&broadcast, format, Some(160_000)..None).await, [130_000]);
		// Nothing was in force yet.
		assert_eq!(read(&broadcast, format, Some(1_000)..Some(6_000)).await, [5_000]);
	}
}

const FORMATS: [CatalogFormat; 2] = [CatalogFormat::Hang, CatalogFormat::Msf];

/// A track without a timescale, keeping its older snapshots long enough to leave gaps between them.
fn scaleless() -> track::Info {
	track::Info::default().with_max_age(std::time::Duration::from_secs(30))
}

/// A catalog listing one audio rendition called `name`.
fn listing(format: CatalogFormat, name: &str) -> String {
	match format {
		CatalogFormat::Hang => {
			let mut catalog = hang::Catalog::<()>::default();
			let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
			catalog.audio.renditions.insert(name.to_string(), config);
			catalog.to_json().unwrap()
		}
		CatalogFormat::Msf => format!(
			r#"{{"version":1,"tracks":[{{"name":"{name}","packaging":"loc","role":"audio","codec":"opus","samplerate":48000,"channelConfig":"2","isLive":true}}]}}"#
		),
	}
}

fn write(requests: &track::Requests, at: Timestamp, payload: String) {
	let group = requests.create_group(moq_net::frame::Frame::new(at, payload)).unwrap();
	drop(group.finish().unwrap());
}

/// The next update, which must be ready without waiting on anything.
fn now(history: &mut History) -> crate::Result<Option<moq_json::Timed<Catalog>>> {
	match history.poll_next(&kio::Waiter::noop()) {
		Poll::Ready(next) => next,
		Poll::Pending => panic!("the history stalled"),
	}
}

/// A scale-less track with sparse keys, whose gaps nothing proves, reads as its newest snapshot
/// whatever the span, then ends without waiting for a later one.
#[tokio::test(start_paused = true)]
async fn scaleless_reads_only_the_newest_across_unproven_gaps() {
	for format in FORMATS {
		for finished in [false, true] {
			for span in [None..None, Some(ms(1))..Some(ms(2))] {
				let broadcast = moq_net::broadcast::Info::new().produce();
				let track = broadcast.create_track(format.track(), scaleless()).unwrap();
				let requests = track.requests();
				for key in [0, 1, 750, 751] {
					let payload = listing(format, &key.to_string());
					write(&requests, Timestamp::unscaled(key), payload);
				}
				let _finished = finished.then(|| track.clone().finish().unwrap());

				let mut history = History::<()>::new(&broadcast.consume(), format, span);
				let update = now(&mut history).unwrap().unwrap();
				assert_eq!(update.at, Timestamp::unscaled(751), "{format:?} finished={finished}");
				assert!(update.value.audio.renditions.contains_key("751"));
				assert!(now(&mut history).unwrap().is_none(), "{format:?} finished={finished}");

				if !finished {
					write(&requests, Timestamp::unscaled(1_500), listing(format, "1500"));
				}
				assert!(now(&mut history).unwrap().is_none(), "ended for good");
			}
		}
	}
}

/// A newest snapshot that can't be read ends the history rather than waiting for another.
#[tokio::test(start_paused = true)]
async fn scaleless_ends_past_an_unreadable_newest() {
	for format in FORMATS {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track(format.track(), scaleless()).unwrap();
		let requests = track.requests();
		write(&requests, Timestamp::unscaled(0), listing(format, "0"));
		write(&requests, Timestamp::unscaled(750), "{".to_string());
		let mut history = History::<()>::new(&broadcast.consume(), format, None..None);
		assert!(now(&mut history).unwrap().is_none(), "{format:?}");
	}
}

/// A track that aborts right after its newest finished snapshot still hands that over, whether
/// the abort lands before or after it is read, then fails.
#[tokio::test(start_paused = true)]
async fn scaleless_yields_the_newest_before_an_abort() {
	for format in FORMATS {
		for read_first in [false, true] {
			let broadcast = moq_net::broadcast::Info::new().produce();
			let track = broadcast.create_track(format.track(), scaleless()).unwrap();
			let mut history = History::<()>::new(&broadcast.consume(), format, None..None);
			// Subscribed, with nothing to read yet.
			assert!(history.poll_next(&kio::Waiter::noop()).is_pending());
			let group = track
				.append_group(moq_net::frame::Frame::new(Timestamp::unscaled(1), listing(format, "1")))
				.unwrap();
			drop(group.finish().unwrap());

			let mut track = Some(track);
			if !read_first {
				track.take();
			}
			let update = now(&mut history).unwrap().unwrap();
			assert_eq!(update.at, Timestamp::unscaled(1), "{format:?}");
			track.take();
			assert!(
				matches!(now(&mut history), Err(crate::Error::Moq(moq_net::Error::Dropped))),
				"{format:?} read_first={read_first}"
			);
		}
	}
}

/// The same sparse keys on a timed track still read as every update in the span, oldest first.
#[tokio::test(start_paused = true)]
async fn timed_reads_every_update_across_unproven_gaps() {
	for format in FORMATS {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let info = hang::Catalog::default_track_info().with_max_age(None);
		let track = broadcast.create_track(format.track(), info).unwrap();
		let requests = track.requests();
		for at in [0, 1, 750, 751] {
			write(&requests, ms(at), listing(format, &at.to_string()));
		}
		drop(requests);
		let _finished = track.finish().unwrap();
		assert_eq!(
			read(&broadcast, format, None..None).await,
			[0, 1, 750, 751],
			"{format:?}"
		);
		assert_eq!(
			read(&broadcast, format, Some(100)..Some(750)).await,
			[1, 750],
			"{format:?}"
		);
	}
}
