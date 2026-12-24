//! The catalog's size and rendition limits, shared with `js/hang` and `moq-msf`.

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
pub(super) fn sized(bytes: usize) -> String {
	let empty = r#"{"com.example.pad":""}"#;
	format!(r#"{{"com.example.pad":"{}"}}"#, "x".repeat(bytes - empty.len()))
}

/// A catalog listing `count` renditions, a quarter of them in each section.
pub(super) fn renditions(count: usize) -> Catalog {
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
