//! Representative messages the codec benches encode and decode.

use super::*;

/// A fixed mix of control and data-stream messages, for the codec benchmark.
///
/// Encoding appends every message to a buffer; decoding reads them back in the same
/// order. The mix leans on the messages every subscription pays for.
pub struct Messages {
	lite_subscribe: lite::Subscribe<'static>,
	lite_update: lite::SubscribeUpdate,
	lite_start: lite::SubscribeResponse,
	lite_info: lite::TrackInfo,
	lite_group: lite::Group,
	ietf_subscribe: ietf::Subscribe<'static>,
	ietf_ok: ietf::SubscribeOk,
	ietf_group: ietf::GroupHeader,
}

impl Default for Messages {
	fn default() -> Self {
		use std::time::Duration;

		Self {
			lite_subscribe: lite::Subscribe {
				order: crate::track::Order::Descending,
				identity: None,
				node: None,
				id: 7,
				broadcast: Path::from_static("room/alice"),
				track: "video".into(),
				priority: 3,
				max_delay: Some(Duration::from_millis(500)),
				ranges: vec![lite::Range {
					start: Some(lite::Anchor::Absolute(crate::track::Position::group(1_000))),
					end: None,
					..lite::Range::OPEN
				}],
				meta: false,
				continues: None,
			},
			lite_update: lite::SubscribeUpdate {
				wanted_group: None,
				order: crate::track::Order::Descending,
				priority: 4,
				max_delay: Some(Duration::from_millis(500)),
				// Lite-06, the bench's version, restates the ranges.
				ranges: lite::RangeEdit::Replace(vec![lite::Range {
					start: Some(lite::Anchor::Absolute(crate::track::Position::group(1_000))),
					end: Some(lite::Anchor::Absolute(crate::track::Position::group(2_001))),
					..lite::Range::OPEN
				}]),
			},
			lite_start: lite::SubscribeResponse::Start(lite::SubscribeStart {
				id: 0,
				start: Some(1_234),
				largest: lite::Edge::Unknown,
			}),
			lite_info: lite::TrackInfo {
				refresh: crate::track::Refresh::default(),
				priority: 1,
				max_age: Some(Duration::from_secs(10)),
				timescale: Some(crate::Timescale::MICRO),
				compression: crate::track::Compression::None,
			},
			lite_group: lite::Group {
				subscribe: 7,
				key: 123_456,
				frame_start: 0,
			},
			ietf_subscribe: ietf::Subscribe {
				new_group: None,
				request_id: ietf::RequestId(2),
				track_namespace: Path::from_static("room/alice"),
				track_name: "video".into(),
				subscriber_priority: 128,
				group_order: ietf::GroupOrder::Descending,
				filter: ietf::Filter::NextObject,
				fill: None,
				properties_wanted: false,
				forward: true,
				rendezvous: false,
				range_filters: false,
				authorization_token: None,
			},
			ietf_ok: ietf::SubscribeOk {
				track_alias: 5,
				largest: Some(ietf::Location {
					group: 1_000,
					object: 3,
				}),
				properties: Default::default(),
			},
			ietf_group: ietf::GroupHeader {
				track_alias: 5,
				group_id: 1_000,
				sub_group_id: 0,
				publisher_priority: 128,
				flags: Default::default(),
			},
		}
	}
}

/// The moq-lite version the [`Messages`] mix is encoded at.
const BENCH_LITE: lite::Version = lite::Version::Lite06;

impl Messages {
	/// Append the moq-lite messages to `out`.
	pub fn encode_lite(&self, out: &mut Vec<u8>) {
		let v = BENCH_LITE;
		let w = &mut Encoder::new(out, v.into());
		self.lite_subscribe.encode(w, v).unwrap();
		self.lite_update.encode(w, v).unwrap();
		self.lite_start.encode(w, v).unwrap();
		self.lite_info.encode(w, v).unwrap();
		self.lite_group.encode(w, v).unwrap();
	}

	/// Decode what [`Self::encode_lite`] wrote.
	pub fn decode_lite(&self, data: &[u8]) {
		let v = BENCH_LITE;
		let r = &mut Decoder::new(data, v.into());
		lite::Subscribe::decode(r, v).unwrap();
		lite::SubscribeUpdate::decode(r, v).unwrap();
		lite::SubscribeResponse::decode(r, v).unwrap();
		lite::TrackInfo::decode(r, v).unwrap();
		lite::Group::decode(r, v).unwrap();
		assert!(r.is_empty());
	}

	/// Append the moq-transport messages to `out`.
	pub fn encode_ietf(&self, out: &mut Vec<u8>) {
		let v = BENCH_IETF;
		let w = &mut Encoder::new(out, v.into());
		self.ietf_subscribe.encode(w, v).unwrap();
		self.ietf_ok.encode(w, v).unwrap();
		self.ietf_group.encode(w, v).unwrap();
	}

	/// Decode what [`Self::encode_ietf`] wrote.
	pub fn decode_ietf(&self, data: &[u8]) {
		let v = BENCH_IETF;
		let r = &mut Decoder::new(data, v.into());
		ietf::Subscribe::decode(r, v).unwrap();
		ietf::SubscribeOk::decode(r, v).unwrap();
		ietf::GroupHeader::decode(r, v).unwrap();
		assert!(r.is_empty());
	}
}

/// The varint form of moq-lite (`ietf == false`) or of a leading-ones moq-transport draft.
fn bench_form(ietf: bool) -> Form {
	match ietf {
		false => BENCH_LITE.into(),
		true => BENCH_IETF.into(),
	}
}

/// Append `values` as varints in the wire form of moq-lite (`ietf == false`) or of a
/// leading-ones moq-transport draft.
pub fn encode_varints(values: &[u64], ietf: bool, out: &mut Vec<u8>) {
	let mut w = Encoder::new(out, bench_form(ietf));
	for value in values {
		w.varint(*value).unwrap();
	}
}

/// Sum the varints [`encode_varints`] wrote.
pub fn decode_varints(data: &[u8], ietf: bool) -> u64 {
	let mut r = Decoder::new(data, bench_form(ietf));
	let mut sum = 0u64;
	while !r.is_empty() {
		sum = sum.wrapping_add(r.varint().unwrap());
	}
	sum
}

/// Decode one broadcast path as moq-lite carries it (`ietf == false`), a string, or as
/// a moq-transport namespace tuple.
pub fn decode_path(data: &[u8], ietf: bool) -> Path {
	let r = &mut Decoder::new(data, bench_form(ietf));
	let path = match ietf {
		false => Path::decode(r, BENCH_LITE).unwrap(),
		true => ietf::namespace::decode_namespace(r).unwrap(),
	};
	assert!(r.is_empty());
	path
}

/// Append `path` as moq-lite carries it (`ietf == false`), a string, or as a
/// moq-transport namespace tuple.
pub fn encode_path(path: &Path, ietf: bool, out: &mut Vec<u8>) {
	let w = &mut Encoder::new(out, bench_form(ietf));
	match ietf {
		false => path.encode(w, BENCH_LITE).unwrap(),
		true => ietf::namespace::encode_namespace(w, path).unwrap(),
	}
}

/// Append a SUBSCRIBE for `track` in `broadcast`, as moq-lite (`ietf == false`) or
/// moq-transport carries it.
pub fn encode_subscribe(broadcast: &Path, track: &str, ietf: bool, out: &mut Vec<u8>) {
	let w = &mut Encoder::new(out, bench_form(ietf));
	match ietf {
		false => lite::Subscribe {
			id: 0,
			broadcast: broadcast.clone(),
			identity: None,
			node: None,
			track: track.into(),
			priority: 0,
			max_delay: Some(std::time::Duration::ZERO),
			ranges: vec![lite::Range::OPEN],
			order: track::Order::Descending,
			meta: false,
			continues: None,
		}
		.encode(w, BENCH_LITE)
		.unwrap(),
		true => ietf::Subscribe {
			request_id: ietf::RequestId(0),
			track_namespace: broadcast.clone(),
			track_name: track.into(),
			subscriber_priority: 128,
			group_order: ietf::GroupOrder::Descending,
			filter: ietf::Filter::NextObject,
			fill: None,
			properties_wanted: true,
			forward: true,
			rendezvous: false,
			range_filters: false,
			authorization_token: None,
			new_group: None,
		}
		.encode(w, BENCH_IETF)
		.unwrap(),
	}
}

/// Decode the SUBSCRIBE [`encode_subscribe`] wrote, as a lookup would: its broadcast,
/// and the length of its track name.
pub fn decode_subscribe(data: &[u8], ietf: bool) -> (Path, usize) {
	let r = &mut Decoder::new(data, bench_form(ietf));
	let decoded = match ietf {
		false => {
			let msg = lite::Subscribe::decode(r, BENCH_LITE).unwrap();
			(msg.broadcast, msg.track.len())
		}
		true => {
			let msg = ietf::Subscribe::decode(r, BENCH_IETF).unwrap();
			(msg.track_namespace, msg.track_name.len())
		}
	};
	assert!(r.is_empty());
	decoded
}

/// A source-selection watch for the private request-lifetime benchmark.
pub struct RequestValidity {
	watch: crate::model::broadcast::RequestValidity,
	/// Every period [`Self::start`] captured. A pending request holds its route and
	/// answering leases until it ends, so a replacement closes both without freeing
	/// either, and the benchmark must not charge it for freeing them.
	periods: Vec<crate::model::broadcast::RequestValidity>,
}

impl RequestValidity {
	/// Watch which identity this route's peer selects for a path.
	pub fn new(route: &crate::origin::Claim, path: &crate::Path) -> Self {
		Self {
			watch: crate::model::broadcast::RequestValidity::for_source(route, path),
			periods: Vec::new(),
		}
	}

	/// Capture the lifetime of one pending request, retaining its leases until this drops.
	pub fn start(&mut self) -> kio::Consumer<()> {
		let period = self.watch.start();
		let crate::model::broadcast::RequestValidity::Period(route, ..) = &period else {
			unreachable!("a source watch always captures a route lease");
		};
		let route = route.clone();
		self.periods.push(period);
		route
	}
}
