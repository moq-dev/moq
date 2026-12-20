use std::time::Duration;

use super::*;
use crate::Timescale;

fn roundtrip(event: &TracksEvent<'_>) -> TracksEvent<'static> {
	let buf = event.encode_bytes(Version::Lite07).unwrap();
	match TracksEvent::decode_slice(&buf, Version::Lite07).unwrap().0 {
		TracksEvent::Added { name, info } => TracksEvent::Added {
			name: name.into_owned().into(),
			info,
		},
		TracksEvent::Removed { kind, name } => TracksEvent::Removed {
			kind,
			name: name.into_owned().into(),
		},
		TracksEvent::Finished { kind, name } => TracksEvent::Finished {
			kind,
			name: name.into_owned().into(),
		},
		TracksEvent::Synced => TracksEvent::Synced,
		TracksEvent::Incomplete => TracksEvent::Incomplete,
	}
}

#[test]
fn events_roundtrip() {
	let info = TrackInfo {
		refresh: crate::track::Refresh::default().with_ratio(4),
		priority: 3,
		max_age: Some(Duration::from_secs(2)),
		timescale: Some(Timescale::MICRO),
		compression: crate::track::Compression::Deflate,
	};
	let TracksEvent::Added {
		name,
		info: Listed::Track(got),
	} = roundtrip(&TracksEvent::Added {
		name: "video".into(),
		info: Listed::Track(info),
	})
	else {
		panic!("expected an add");
	};
	assert_eq!(name, "video");
	assert_eq!(got.refresh, crate::track::Refresh::default().with_ratio(4));
	assert_eq!(got.priority, 3);
	assert_eq!(got.max_age, Some(Duration::from_secs(2)));
	assert_eq!(got.timescale, Some(Timescale::MICRO));
	assert_eq!(got.compression, crate::track::Compression::Deflate);

	let datagrams = DatagramsInfo {
		priority: -2,
		timescale: Some(Timescale::MILLI),
	};
	let TracksEvent::Added {
		name,
		info: Listed::Datagrams(got),
	} = roundtrip(&TracksEvent::Added {
		name: "video".into(),
		info: Listed::Datagrams(datagrams),
	})
	else {
		panic!("expected a datagram track");
	};
	assert_eq!(name, "video");
	assert_eq!(got, datagrams);

	for kind in [Kind::Track, Kind::Datagrams] {
		let TracksEvent::Finished { kind: got, name } = roundtrip(&TracksEvent::Finished {
			kind,
			name: "audio".into(),
		}) else {
			panic!("expected TRACKS_FINISH");
		};
		assert_eq!((got, &*name), (kind, "audio"));
		let TracksEvent::Removed { kind: got, name } = roundtrip(&TracksEvent::Removed {
			kind,
			name: "video".into(),
		}) else {
			panic!("expected a removal");
		};
		assert_eq!((got, &*name), (kind, "video"));
	}
	assert!(matches!(roundtrip(&TracksEvent::Synced), TracksEvent::Synced));
}

/// Each event names its kind ahead of the track's name: TRACKS_ADD of a datagram track
/// is the kind, the name, then a DATAGRAMS_INFO with its own length.
#[test]
fn the_kind_leads_each_listed_track() {
	let added = TracksEvent::Added {
		name: "a".into(),
		info: Listed::Datagrams(DatagramsInfo {
			priority: 0,
			timescale: None,
		}),
	};
	// Type, length, kind 1, name "a", then DATAGRAMS_INFO: length 2, priority 0x80, no timescale.
	assert_eq!(
		added.encode_bytes(Version::Lite07).unwrap(),
		&[0x00u8, 0x06, 0x01, 0x01, b'a', 0x02, 0x80, 0x00][..]
	);
	let removed = TracksEvent::Removed {
		kind: Kind::Datagrams,
		name: "a".into(),
	};
	assert_eq!(
		removed.encode_bytes(Version::Lite07).unwrap(),
		&[0x01u8, 0x03, 0x01, 0x01, b'a'][..]
	);
}

/// A kind other than a track or a datagram track is malformed.
#[test]
fn an_unknown_kind_is_refused() {
	for typ in [0x00u8, 0x01, 0x02] {
		assert!(matches!(
			TracksEvent::decode_slice(&[typ, 0x03, 0x02, 0x01, b'a'], Version::Lite07),
			Err(DecodeError::InvalidValue)
		));
	}
}

#[test]
fn synced_is_an_empty_type_four() {
	assert_eq!(
		TracksEvent::Synced.encode_bytes(Version::Lite07).unwrap(),
		&[0x04u8, 0x00][..]
	);
}

#[test]
fn an_unknown_event_is_refused() {
	assert!(matches!(
		TracksEvent::decode_slice(&[0x03, 0x00], Version::Lite07),
		Err(DecodeError::InvalidValue)
	));
}

#[test]
fn a_trailing_byte_is_refused() {
	assert!(matches!(
		TracksEvent::decode_slice(&[0x04, 0x01, 0x00], Version::Lite07),
		Err(DecodeError::Long)
	));
}

#[test]
fn the_request_roundtrips() {
	let identity: crate::Identity = "alice".parse().unwrap();
	let msg = Tracks {
		broadcast: Path::from_static("room/alice"),
		identity: Some(identity.clone()),
		node: Some(crate::route::NodeName {
			relay: crate::NodeId::new(0x7a3f).unwrap(),
			marked: false,
		}),
	};
	let buf = msg.encode_bytes(Version::Lite07).unwrap();
	let (got, _) = Tracks::decode_slice(&buf, Version::Lite07).unwrap();
	assert_eq!(got.broadcast, Path::from_static("room/alice"));
	assert_eq!(got.identity, Some(identity));
	assert_eq!(
		got.node,
		Some(crate::route::NodeName {
			relay: crate::NodeId::new(0x7a3f).unwrap(),
			marked: false,
		})
	);
}

#[test]
fn older_versions_have_no_tracks_stream() {
	let msg = Tracks {
		broadcast: Path::from_static("room"),
		identity: None,
		node: None,
	};
	assert!(msg.encode_bytes(Version::Lite06).is_err());
	assert!(TracksEvent::Synced.encode_bytes(Version::Lite06).is_err());
}
