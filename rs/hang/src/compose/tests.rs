use std::num::NonZeroU32;

use moq_net::frame::Frame;
use serde_json::Value;

use super::*;

#[derive(serde::Deserialize)]
struct ParityCase {
	name: String,
	base: String,
	compose: Value,
	#[serde(default)]
	refused: Option<String>,
	#[serde(default)]
	canonical: Option<Value>,
	#[serde(default)]
	sources: Vec<String>,
	#[serde(default)]
	layouts: usize,
}

#[derive(serde::Deserialize)]
struct SelectCase {
	name: String,
	canvases: Vec<[u32; 2]>,
	viewport: Option<[u32; 2]>,
	index: Option<usize>,
}

#[derive(serde::Deserialize)]
struct PatchCase {
	name: String,
	frames: Vec<Value>,
	states: Vec<Value>,
	#[serde(default)]
	refused: Option<String>,
}

fn size([width, height]: [u32; 2]) -> Size {
	Size::new(NonZeroU32::new(width).unwrap(), NonZeroU32::new(height).unwrap())
}

/// The refusal kind the shared fixtures name for `result`, or `None` if it was accepted.
fn refusal<T>(result: &crate::Result<T>) -> Option<&'static str> {
	match result {
		Ok(_) => None,
		Err(crate::Error::UnsupportedCompose(_)) => Some("version"),
		Err(crate::Error::EscapingBroadcast(_)) => Some("escaping"),
		Err(crate::Error::Json(_)) => Some("malformed"),
		Err(err) => panic!("unexpected error: {err}"),
	}
}

// The corpus js/hang also loads: both languages accept, normalize, and refuse the same states.
#[test]
fn shared_parity_fixtures() {
	let cases: Vec<ParityCase> = serde_json::from_str(include_str!("../../fixtures/compose-parity.json")).unwrap();
	for case in cases {
		let base = moq_net::Path::new(&case.base).unwrap();
		let decoded = Compose::from_value(case.compose.clone()).and_then(|compose| {
			consumer::check_resolvable(&base, &compose)?;
			Ok(compose)
		});
		assert_eq!(refusal(&decoded), case.refused.as_deref(), "{}", case.name);
		let Ok(compose) = decoded else { continue };
		assert_eq!(
			compose.sources.keys().cloned().collect::<Vec<_>>(),
			case.sources,
			"{}",
			case.name
		);
		assert_eq!(compose.layouts.len(), case.layouts, "{}", case.name);
		let canonical = case.canonical.unwrap_or(case.compose);
		assert_eq!(serde_json::to_value(&compose).unwrap(), canonical, "{}", case.name);
	}
}

#[test]
fn shared_selection_fixtures() {
	let cases: Vec<SelectCase> = serde_json::from_str(include_str!("../../fixtures/compose-select.json")).unwrap();
	for case in cases {
		let layouts: Vec<Layout> = case.canvases.into_iter().map(|c| Layout::new(size(c))).collect();
		assert_eq!(
			select_layout(&layouts, case.viewport.map(size)),
			case.index,
			"{}",
			case.name
		);
	}
}

// The near-tie fixtures only guard against float rounding if floats really misorder them.
#[test]
fn near_tie_fixtures_defeat_float_comparison() {
	let fit = |[w, h]: [u32; 2]| f64::from(w.min(h)) / f64::from(w.max(h));
	let max = u32::MAX;
	assert_eq!(fit([max, max - 1]), fit([max - 1, max - 2]));
	let layouts = [Layout::new(size([max - 1, max - 2])), Layout::new(size([max, max - 1]))];
	assert_eq!(select_layout(&layouts, Some(size([1, 1]))), Some(1));
}

#[test]
fn encoding_refuses_what_decoding_refuses() {
	let mut compose = Compose::new(moq_net::Timestamp::ZERO);
	let rect = Rect::new(0, 0, NonZeroU32::MIN, NonZeroU32::MIN);
	compose.layouts.push(Layout::new(size([16, 9])));
	compose.layouts[0].pictures.push(Picture::new("ghost", rect));
	assert!(matches!(compose.check(), Err(crate::Error::Json(_))));
	assert!(serde_json::to_value(&compose).is_err());

	compose
		.sources
		.insert("ghost".into(), Source::new(moq_net::path::Relative::empty()));
	compose.layouts[0].pictures[0].opacity = f64::NAN;
	assert!(serde_json::to_value(&compose).is_err());
	compose.layouts[0].pictures[0].opacity = 1.0;
	assert!(serde_json::to_value(&compose).is_ok());
}

// Direct serde goes through the same checks, and refuses a repeated member as moq-json does.
#[test]
fn serde_is_checked_and_strict() {
	let compose: Compose = serde_json::from_str(r#"{"version":1.0,"start":0}"#).unwrap();
	assert_eq!(compose, Compose::new(micros(0)));
	for input in [
		r#"{"version":2,"version":1,"start":0}"#,
		r#"{"version":1,"start":0,"sources":{"a":{"broadcast":"x","broadcast":"y"}}}"#,
		r#"{"version":2,"start":0}"#,
	] {
		assert!(serde_json::from_str::<Compose>(input).is_err(), "{input}");
	}

	let mut compose = Compose::new(micros(0));
	compose.layouts.push(Layout::new(size([16, 9])));
	compose.layouts[0]
		.pictures
		.push(Picture::new("ghost", Rect::new(0, 0, NonZeroU32::MIN, NonZeroU32::MIN)));
	assert!(serde_json::to_string(&compose).is_err());
}

#[test]
fn suffix_names_only_the_final_segment() {
	assert!(is_compose(&moq_net::Path::from_static("room/show.compose")));
	assert!(!is_compose(&moq_net::Path::from_static("room.compose/show")));
	assert!(!is_compose(&moq_net::Path::from_static("room/show.hang")));
}

fn broadcast() -> moq_net::broadcast::Producer {
	let mut info = moq_net::broadcast::Info::new();
	info.path = moq_net::Path::from_static("room/show.compose");
	info.produce()
}

fn micros(value: u64) -> moq_net::Timestamp {
	moq_net::Timestamp::from_micros(value).unwrap()
}

// Raw frames, written as any publisher might, read back through the typed consumer.
#[tokio::test]
async fn shared_patch_fixtures() {
	let cases: Vec<PatchCase> = serde_json::from_str(include_str!("../../fixtures/compose-patch.json")).unwrap();
	for case in cases {
		let broadcast = broadcast();
		let track = broadcast.create_track(TRACK, Compose::default_track_info()).unwrap();
		let mut consumer = Consumer::new(&broadcast.consume(), crate::container::MAX_AGE).unwrap();
		let mut frames = case.frames.iter().enumerate().map(|(index, frame)| {
			let at = micros(1_000_000 + index as u64 * 100_000);
			Frame::new(at, serde_json::to_vec(frame).unwrap())
		});
		let mut group = track.append_group(frames.next().unwrap()).unwrap();
		for frame in frames {
			group.write_frame(frame).unwrap();
		}
		group.finish().unwrap();
		let _track = track.finish().unwrap();

		for (index, expected) in case.states.iter().enumerate() {
			let state = consumer.next().await.unwrap().unwrap();
			assert_eq!(state.at, micros(1_000_000 + index as u64 * 100_000), "{}", case.name);
			assert_eq!(&serde_json::to_value(&state.value).unwrap(), expected, "{}", case.name);
		}
		match &case.refused {
			Some(kind) => assert_eq!(refusal(&consumer.next().await), Some(kind.as_str()), "{}", case.name),
			None => {
				assert_eq!(case.states.len(), case.frames.len(), "{}", case.name);
				assert!(consumer.next().await.unwrap().is_none(), "{}", case.name);
			}
		}
	}
}

#[tokio::test]
async fn producer_writes_what_the_consumer_reads() {
	let broadcast = broadcast();
	let track = broadcast.create_track(TRACK, Compose::default_track_info()).unwrap();
	let mut consumer = Consumer::new(&broadcast.consume(), crate::container::MAX_AGE).unwrap();
	let mut producer = Producer::new(track).unwrap();

	let mut compose = Compose::new(micros(0));
	let mut guest = Source::new(moq_net::path::Relative::new("guest.hang").unwrap());
	guest.sound = Some(Sound::new(0.5));
	compose.sources.insert("guest".into(), guest);
	producer.update(&compose, micros(10)).unwrap();
	compose.sources.get_mut("guest").unwrap().offset = -2_000;
	producer.update(&compose, micros(20)).unwrap();

	for at in [10, 20] {
		let state = consumer.next().await.unwrap().unwrap();
		assert_eq!(state.at, micros(at));
		assert_eq!(state.value.sources["guest"].offset, if at == 10 { 0 } else { -2_000 });
	}

	compose.layouts.push(Layout::new(size([16, 9])));
	compose.layouts[0]
		.pictures
		.push(Picture::new("ghost", Rect::new(0, 0, NonZeroU32::MIN, NonZeroU32::MIN)));
	assert!(matches!(
		producer.update(&compose, micros(30)),
		Err(crate::Error::Json(_))
	));

	// The refused state wrote nothing, and the next valid one still reads whole.
	compose.layouts[0].pictures[0].source = "guest".into();
	producer.update(&compose, micros(40)).unwrap();
	let state = consumer.next().await.unwrap().unwrap();
	assert_eq!(state.at, micros(40));
	assert_eq!(state.value, compose);
}

#[tokio::test]
async fn untimed_tracks_fail_loudly() {
	let broadcast = broadcast();
	let info = Compose::default_track_info().with_timescale(None);
	let track = broadcast.create_track(TRACK, info).unwrap();
	assert!(matches!(
		Producer::new(track.clone()),
		Err(crate::Error::UntimedCompose)
	));

	let mut consumer = Consumer::new(&broadcast.consume(), crate::container::MAX_AGE).unwrap();
	// Refused from the track's info, before any frame arrives.
	assert!(matches!(consumer.next().await, Err(crate::Error::UntimedCompose)));
}
