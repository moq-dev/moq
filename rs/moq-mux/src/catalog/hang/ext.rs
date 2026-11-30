//! Round trips of hang catalog extensions through the catalog producer.

use std::task::Poll;

use hang::Catalog;
use serde::{Deserialize, Serialize};

use super::{CatalogExt, Extra};

#[derive(Serialize, Deserialize, Clone, Default, PartialEq, Debug)]
struct Scte35Ext {
	#[serde(skip_serializing_if = "Option::is_none")]
	scte35: Option<Scte35>,
}

#[derive(Serialize, Deserialize, Clone, Default, PartialEq, Debug)]
struct Scte35 {
	splice_id: u32,
}

impl CatalogExt for Scte35Ext {}

#[test]
fn extension_roundtrip() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let config = crate::catalog::Config::default().with_catalog(Catalog::<Scte35Ext>::default());
	let mut producer = crate::catalog::Producer::new(&mut broadcast, config).unwrap();
	let mut consumer = producer.consume().unwrap();

	// The media pipeline sets a base section (flat field); the app adds its own extension.
	// Sequential locks compose because each starts from the producer's retained catalog.
	producer
		.modify(producer.next_timestamp())
		.unwrap()
		.audio
		.renditions
		.insert(
			"audio0".to_string(),
			hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
		);
	producer.modify(producer.next_timestamp()).unwrap().ext.scte35 = Some(Scte35 { splice_id: 42 });

	let waiter = kio::Waiter::noop();
	let mut latest = None;
	while let Poll::Ready(Ok(Some(catalog))) = consumer.poll_next(&waiter) {
		latest = Some(catalog.value);
	}

	let catalog = latest.expect("catalog published");
	assert!(catalog.audio.renditions.contains_key("audio0"));
	assert_eq!(catalog.ext.scte35, Some(Scte35 { splice_id: 42 }));
}

#[test]
fn untyped_extra_roundtrip() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let config = crate::catalog::Config::default().with_catalog(Catalog::<Extra>::default());
	let mut producer = crate::catalog::Producer::<Extra>::new(&mut broadcast, config).unwrap();
	let mut consumer = producer.consume().unwrap();

	// A media section (flat field) coexists with an arbitrary untyped application section.
	producer
		.modify(producer.next_timestamp())
		.unwrap()
		.audio
		.renditions
		.insert(
			"audio0".to_string(),
			hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
		);
	producer
		.modify(producer.next_timestamp())
		.unwrap()
		.set_section("transcript", serde_json::json!({ "track": "transcript.json" }))
		.unwrap();

	// Reserved media keys can't be smuggled in as application sections.
	assert!(matches!(
		producer
			.modify(producer.next_timestamp())
			.unwrap()
			.set_section("video", serde_json::json!({})),
		Err(crate::Error::Hang(hang::Error::ReservedSection(_)))
	));
	assert!(matches!(
		producer
			.modify(producer.next_timestamp())
			.unwrap()
			.set_section("timeline", serde_json::json!({})),
		Err(crate::Error::Hang(hang::Error::ReservedSection(_)))
	));
	for name in ["sync", "media", "clock", "stats", "echo", "include"] {
		assert!(
			matches!(
				producer
					.modify(producer.next_timestamp())
					.unwrap()
					.set_section(name, serde_json::json!({})),
				Err(crate::Error::Hang(hang::Error::ReservedSection(_)))
			),
			"{name} must be refused",
		);
	}

	// Nor can a member MSF defines: the same sections ride the MSF track, where a
	// collision would serialize as a duplicate JSON key rather than an error.
	for name in ["version", "generatedAt", "isComplete", "tracks", "initDataList"] {
		assert!(
			matches!(
				producer
					.modify(producer.next_timestamp())
					.unwrap()
					.set_section(name, serde_json::json!("nope")),
				Err(crate::Error::Hang(hang::Error::ReservedSection(_)))
			),
			"{name} must be refused",
		);
	}

	let waiter = kio::Waiter::noop();
	let mut latest = None;
	while let Poll::Ready(Ok(Some(catalog))) = consumer.poll_next(&waiter) {
		latest = Some(catalog.value);
	}

	let catalog = latest.expect("catalog published");
	assert!(catalog.audio.renditions.contains_key("audio0"));
	assert_eq!(
		catalog.ext.get("transcript"),
		Some(&serde_json::json!({ "track": "transcript.json" }))
	);
	assert_eq!(catalog.ext.iter().count(), 1);
}
