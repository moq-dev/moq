//! The catalog's size and rendition limits, shared with `js/hang` and `moq-msf`.

use std::task::Poll;

use moq_net::frame::Frame;

use crate::Error;
use crate::catalog::{
	AudioCodec, AudioConfig, Catalog, Include, TextConfig, TextFormat, ThumbnailConfig, VideoCodec, VideoConfig,
};

#[derive(serde::Deserialize)]
struct Limits {
	bytes: usize,
	renditions: usize,
	includes: usize,
}

fn limits() -> Limits {
	serde_json::from_str(include_str!("../../fixtures/catalog-limits.json")).unwrap()
}

/// A catalog of exactly `bytes` bytes of JSON.
fn sized(bytes: usize) -> String {
	let empty = r#"{"com.example.pad":""}"#;
	format!(r#"{{"com.example.pad":"{}"}}"#, "x".repeat(bytes - empty.len()))
}

/// A catalog listing `count` renditions, a quarter of them in each section.
fn renditions(count: usize) -> Catalog {
	let mut catalog = Catalog::default();
	for index in 0..count {
		let id = format!("r{index}");
		match index % 4 {
			0 => _ = catalog.video.renditions.insert(id, VideoConfig::new(VideoCodec::VP8)),
			1 => {
				let config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
				catalog.audio.renditions.insert(id, config);
			}
			2 => _ = catalog.text.renditions.insert(id, TextConfig::new(TextFormat::Vtt)),
			_ => {
				let config = ThumbnailConfig::new("image/jpeg", 320, 180);
				catalog.thumbnail.renditions.insert(id, config);
			}
		}
	}
	catalog
}

#[test]
fn a_catalog_reads_up_to_the_size_limit() {
	let Limits { bytes, .. } = limits();
	let fits = sized(bytes);
	assert_eq!(fits.len(), bytes);
	Catalog::<()>::from_slice(fits.as_bytes()).unwrap();
	Catalog::<()>::from_reader(fits.as_bytes()).unwrap();
	let over = sized(bytes + 1);
	for read in [
		Catalog::<()>::from_slice(over.as_bytes()),
		Catalog::<()>::from_reader(over.as_bytes()),
	] {
		assert!(matches!(read, Err(Error::TooLarge(limit)) if limit == bytes));
	}
}

#[test]
fn a_catalog_writes_up_to_the_size_limit() {
	#[derive(serde::Serialize, serde::Deserialize, Default)]
	struct Ext {
		#[serde(rename = "com.example.pad")]
		pad: String,
	}
	let Limits { bytes, .. } = limits();
	let mut catalog: Catalog<Ext> = Catalog::from_slice(sized(bytes).as_bytes()).unwrap();
	assert_eq!(catalog.to_json().unwrap().len(), bytes);
	assert_eq!(catalog.to_vec().unwrap().len(), bytes);
	catalog.ext.pad.push('x');
	for write in [
		catalog.to_json().map(drop),
		catalog.to_vec().map(drop),
		catalog.to_writer(std::io::sink()),
	] {
		assert!(matches!(write, Err(Error::TooLarge(limit)) if limit == bytes));
	}
}

#[test]
fn a_catalog_lists_up_to_the_rendition_limit() {
	let limit = limits().renditions;
	let mut catalog = renditions(limit);
	// Includes list renditions in catalogs of their own, so they have a count of their own.
	include(&mut catalog, limits().includes);
	let json = catalog.to_json().unwrap();
	assert_eq!(Catalog::<()>::from_slice(json.as_bytes()).unwrap(), catalog);

	let over = renditions(limit + 1);
	assert!(matches!(over.to_json(), Err(Error::TooManyRenditions(max)) if max == limit));
	assert!(matches!(over.check_renditions(), Err(Error::TooManyRenditions(max)) if max == limit));
	let json = serde_json::to_vec(&over).unwrap();
	assert!(matches!(Catalog::<()>::from_slice(&json), Err(Error::TooManyRenditions(max)) if max == limit));
}

fn include(catalog: &mut Catalog, count: usize) {
	for index in 0..count {
		let broadcast = moq_net::path::Relative::new(&format!("./{index}")).unwrap();
		catalog.include.insert(index.to_string(), Include::new(broadcast));
	}
}

#[test]
fn a_catalog_lists_up_to_the_include_limit() {
	let limit = limits().includes;
	let mut catalog = Catalog::default();
	include(&mut catalog, limit);
	let json = catalog.to_json().unwrap();
	assert_eq!(Catalog::<()>::from_slice(json.as_bytes()).unwrap(), catalog);

	include(&mut catalog, limit + 1);
	assert!(matches!(catalog.to_json(), Err(Error::TooManyIncludes(max)) if max == limit));
	assert!(matches!(catalog.check_renditions(), Err(Error::TooManyIncludes(max)) if max == limit));
	let json = serde_json::to_vec(&catalog).unwrap();
	assert!(matches!(Catalog::<()>::from_slice(&json), Err(Error::TooManyIncludes(max)) if max == limit));
}

/// A rendition skipped for its version reads as absent, so it doesn't count.
#[test]
fn skipped_renditions_do_not_count() {
	let limit = limits().renditions;
	let mut value = serde_json::to_value(renditions(limit)).unwrap();
	value["video"]["renditions"]["newer"] = serde_json::json!({ "version": 1_000 });
	let catalog = Catalog::<()>::from_slice(value.to_string().as_bytes()).unwrap();
	assert_eq!(catalog.skipped.video.len(), 1);
}

/// A hang catalog track, and a reader of it.
fn track() -> (moq_net::track::Producer, super::Consumer) {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
		.unwrap();
	let consumer = broadcast.consume().track(Catalog::DEFAULT_NAME).unwrap();
	(track, super::Consumer::new(consumer, std::time::Duration::ZERO))
}

fn frame(ms: u64, json: impl moq_net::IntoBytes) -> Frame {
	Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), json)
}

/// The timestamp of the catalog `consumer` reads now, if there is one.
fn read(consumer: &mut super::Consumer) -> Option<u128> {
	match consumer.poll_next(&kio::Waiter::noop()) {
		Poll::Ready(read) => Some(read.unwrap().unwrap().at.as_millis().unwrap()),
		Poll::Pending => None,
	}
}

fn too_large(consumer: &mut super::Consumer) -> bool {
	matches!(consumer.poll_next(&kio::Waiter::noop()), Poll::Ready(Err(Error::TooLarge(limit))) if limit == limits().bytes)
}

#[test]
fn an_oversized_snapshot_fails_the_reader() {
	let (track, mut consumer) = track();
	let limit = limits().bytes;
	track.append_group(frame(0, sized(limit))).unwrap().finish().unwrap();
	assert_eq!(read(&mut consumer), Some(0));
	track
		.append_group(frame(1, sized(limit + 1)))
		.unwrap()
		.finish()
		.unwrap();
	assert!(too_large(&mut consumer));
}

/// Each delta is small, and only what they add up to is over the limit, whether they are read one
/// by one or together.
#[test]
fn deltas_never_grow_a_catalog_past_the_limit() {
	let delta = r#"{"com.example.a":1}"#;
	// Each delta adds its own member, in place of its braces a comma.
	let added = delta.len() - 1;
	for each in [true, false] {
		let (track, mut consumer) = track();
		let snapshot = sized(limits().bytes - 2 * added);
		let mut group = track.append_group(frame(0, snapshot)).unwrap();
		assert_eq!(read(&mut consumer), Some(0));
		group.write_frame(frame(1, delta)).unwrap();
		if each {
			assert_eq!(read(&mut consumer), Some(1));
		}
		group.write_frame(frame(2, delta.replace(".a", ".b"))).unwrap();
		assert_eq!(read(&mut consumer), Some(2), "exactly at the limit");
		if !each {
			group.write_frame(frame(3, "{}")).unwrap();
		}
		group.write_frame(frame(4, r#"{"com.example.b":10}"#)).unwrap();
		assert!(too_large(&mut consumer), "one byte over");
	}
}

/// Patches apply to the catalog of an earlier read, and a new group starts over.
#[test]
fn deltas_apply_across_reads_and_groups() {
	for delay in [0, 10_000] {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
			.unwrap();
		let consumer = broadcast.consume().track(Catalog::DEFAULT_NAME).unwrap();
		let mut consumer = super::Consumer::<()>::new(consumer, std::time::Duration::from_millis(delay));
		// Each read's interval in seconds, and whether the root has a version.
		let mut next = || match consumer.poll_next(&kio::Waiter::noop()) {
			Poll::Ready(read) => {
				let catalog = read.unwrap().unwrap().value;
				Some((
					catalog.sync.interval.map(|interval| interval.as_secs()),
					catalog.echo.is_some(),
				))
			}
			Poll::Pending => None,
		};
		let mut group = track.append_group(frame(0, r#"{"sync":{"interval":1000}}"#)).unwrap();
		assert_eq!(next(), Some((Some(1), false)));
		group.write_frame(frame(1, r#"{"echo":{"path":"viewers"}}"#)).unwrap();
		assert_eq!(next(), Some((Some(1), true)));
		// Read together by a reader that doesn't hold them.
		group.write_frame(frame(2, r#"{"sync":{"interval":2000}}"#)).unwrap();
		group.write_frame(frame(3, r#"{"echo":null}"#)).unwrap();
		if delay > 0 {
			assert_eq!(next(), Some((Some(2), true)));
		}
		assert_eq!(next(), Some((Some(2), false)));
		// An invalid patch loses the rest of its group.
		group.write_frame(frame(4, "{")).unwrap();
		group.write_frame(frame(5, r#"{"sync":{"interval":5000}}"#)).unwrap();
		assert_eq!(next(), None);
		let _next = track.append_group(frame(6, r#"{"echo":{"path":"viewers"}}"#)).unwrap();
		assert_eq!(next(), Some((None, true)));
		assert_eq!(next(), None);
	}
}

/// A read measures the catalog it yields, not each patch on the way.
#[test]
fn a_backlog_is_measured_once() {
	let (track, mut consumer) = track();
	let mut group = track.append_group(frame(0, sized(limits().bytes))).unwrap();
	group.write_frame(frame(1, r#"{"com.example.a":1}"#)).unwrap();
	group.write_frame(frame(2, r#"{"com.example.a":null}"#)).unwrap();
	assert_eq!(read(&mut consumer), Some(2));
}

/// Large patches are measured on the way too.
#[test]
fn a_backlog_never_grows_past_the_limit_on_the_way() {
	let (track, mut consumer) = track();
	let pad = "x".repeat(limits().bytes * 3 / 5);
	let mut group = track.append_group(frame(0, "{}")).unwrap();
	group
		.write_frame(frame(1, format!(r#"{{"com.example.a":"{pad}"}}"#)))
		.unwrap();
	group
		.write_frame(frame(2, format!(r#"{{"com.example.b":"{pad}"}}"#)))
		.unwrap();
	// The catalog this read would yield is small again.
	group
		.write_frame(frame(3, r#"{"com.example.a":null,"com.example.b":null}"#))
		.unwrap();
	assert!(too_large(&mut consumer));
}

#[test]
fn a_delta_never_lists_too_many_renditions() {
	let limit = limits().renditions;
	let (track, mut consumer) = track();
	let mut group = track
		.append_group(frame(0, renditions(limit).to_json().unwrap()))
		.unwrap();
	assert_eq!(read(&mut consumer), Some(0));
	let delta = r#"{"audio":{"renditions":{"over":{"codec":"opus","sampleRate":48000,"numberOfChannels":2,"container":{"kind":"legacy"}}}}}"#;
	group.write_frame(frame(1, delta)).unwrap();
	assert!(matches!(
		consumer.poll_next(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::TooManyRenditions(max))) if max == limit
	));
}
