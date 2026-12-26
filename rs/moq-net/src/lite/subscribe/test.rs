use super::*;

/// Before lite-07 a range is an inclusive Group Start and Group End, refused reversed, and an
/// application error code follows, which is read and dropped.
#[test]
fn drop_ranges_before_lite07_are_inclusive() {
	for version in [Version::Lite05, Version::Lite06] {
		// Group Start 3, Group End 1.
		assert!(matches!(
			SubscribeDrop::decode_slice(&[3, 3, 1, 0], version),
			Err(DecodeError::InvalidValue)
		));
		// Group Start 3, Group End 2: empty, with code 7.
		let (decoded, _) = SubscribeDrop::decode_slice(&[3, 3, 2, 7], version).unwrap();
		assert_eq!(decoded.groups, 3..3);
		let max = (1 << 62) - 1;
		for groups in [2..2, 1..4, max..max + 1] {
			let msg = SubscribeDrop { groups: groups.clone() };
			let data = msg.encode_bytes(version).unwrap();
			assert_eq!(SubscribeDrop::decode_slice(&data, version).unwrap().0.groups, groups);
		}
	}
}

/// Lite-07 carries Group Start and an exclusive Group End, which reaches but never passes
/// the reserved group `u64::MAX`. A span names at least one key: an End not past the
/// Start is malformed, and so is encoding an empty span.
#[test]
fn spans_on_lite07_name_at_least_one_key() {
	for groups in [3..4, 0..u64::MAX, u64::MAX - 1..u64::MAX] {
		let msg = SubscribeDrop { groups: groups.clone() };
		let data = msg.encode_bytes(Version::Lite07).unwrap();
		assert_eq!(
			SubscribeDrop::decode_slice(&data, Version::Lite07).unwrap().0.groups,
			groups
		);
	}
	// Group Start 3, Group End 3 and 2: empty and reversed.
	for end in [3, 2] {
		assert!(matches!(
			SubscribeDrop::decode_slice(&[2, 3, end], Version::Lite07),
			Err(DecodeError::InvalidValue)
		));
	}
	assert!(SubscribeDrop { groups: 3..3 }.encode_bytes(Version::Lite07).is_err());
	for version in [Version::Lite06, Version::Lite07] {
		let reversed = SubscribeDrop {
			groups: std::ops::Range { start: 3, end: 1 },
		};
		assert!(reversed.encode_bytes(version).is_err());
	}
}

/// Lite-07 names a drop, a skip, and a stale verdict each under a type of its own, with no
/// error code; the stale one carries its `Max Age` in plain milliseconds.
#[test]
fn lite07_drop_skip_and_old_have_types_of_their_own() {
	let version = Version::Lite07;
	let encode = |resp: SubscribeResponse| {
		let mut buf = Vec::new();
		resp.encode(&mut Encoder::new(&mut buf, version.into()), version)
			.unwrap();
		buf
	};
	assert_eq!(
		encode(SubscribeResponse::Drop(SubscribeDrop { groups: 3..5 })),
		[2, 2, 3, 5]
	);
	assert_eq!(
		encode(SubscribeResponse::Skip(SubscribeSkip { groups: 3..5 })),
		[3, 2, 3, 5]
	);
	let old = SubscribeOld {
		groups: 3..5,
		max_age: std::time::Duration::from_millis(7),
	};
	assert_eq!(encode(SubscribeResponse::Old(old.clone())), [5, 3, 3, 5, 7]);
	match SubscribeResponse::decode_slice(&[5, 3, 3, 5, 0], version).unwrap().0 {
		SubscribeResponse::Old(decoded) => assert_eq!(decoded.max_age, std::time::Duration::ZERO),
		other => panic!("{other:?}"),
	}
	match SubscribeResponse::decode_slice(&[3, 2, 3, 5], version).unwrap().0 {
		SubscribeResponse::Skip(decoded) => assert_eq!(decoded.groups, 3..5),
		other => panic!("{other:?}"),
	}
	// A partial millisecond rounds down, so no wider reader settles on it.
	let rounded = SubscribeOld {
		max_age: std::time::Duration::from_micros(7_900),
		..old
	};
	assert_eq!(encode(SubscribeResponse::Old(rounded)), [5, 3, 3, 5, 7]);
	// Earlier versions have neither.
	for version in [Version::Lite05, Version::Lite06] {
		assert!(
			SubscribeResponse::Skip(SubscribeSkip { groups: 3..5 })
				.encode_bytes(version)
				.is_err()
		);
		assert!(SubscribeResponse::decode_slice(&[3, 2, 3, 5], version).is_err());
		assert!(SubscribeResponse::decode_slice(&[5, 3, 3, 5, 7], version).is_err());
	}
}

#[test]
fn subscribe_start_roundtrips_on_lite05() {
	let resp = SubscribeResponse::Start(SubscribeStart {
		id: 0,
		start: Some(42),
		largest: Edge::Unknown,
	});
	let mut buf = Vec::new();
	resp.encode(&mut Encoder::new(&mut buf, Version::Lite05.into()), Version::Lite05)
		.unwrap();
	let mut slice = buf.as_slice();
	match crate::coding::decode_buf(&mut slice, Version::Lite05, |r, v| SubscribeResponse::decode(r, v)).unwrap() {
		SubscribeResponse::Start(start) => assert_eq!(start.start, Some(42)),
		other => panic!("expected Start, got {other:?}"),
	}
	// The one start answers the one range, with nothing of the largest.
	for start in [
		SubscribeStart {
			id: 1,
			start: Some(42),
			largest: Edge::Unknown,
		},
		SubscribeStart {
			id: 0,
			start: None,
			largest: Edge::Unknown,
		},
		SubscribeStart {
			id: 0,
			start: Some(42),
			largest: Edge::Empty,
		},
	] {
		assert!(SubscribeResponse::Start(start).encode_bytes(Version::Lite06).is_err());
	}
}

/// Lite-07 answers one range per SUBSCRIBE_START, type 4, with a typed largest: type 0
/// is no message there.
#[test]
fn subscribe_start_answers_one_range_on_lite07() {
	let position = crate::track::Position { group: 3, frame: 2 };
	for (largest, tail) in [
		(Edge::Unknown, &[0][..]),
		(Edge::Empty, &[1][..]),
		(Edge::Largest(Largest { position, ended: false }), &[2, 3, 2, 0][..]),
		(Edge::Largest(Largest { position, ended: true }), &[2, 3, 2, 1][..]),
	] {
		for start in [None, Some(4)] {
			let msg = SubscribeStart { id: 5, start, largest };
			let buf = SubscribeResponse::Start(msg.clone())
				.encode_bytes(Version::Lite07)
				.unwrap();
			let head = [4, 2 + tail.len() as u8, 5, start.map_or(0, |start| start as u8 + 1)];
			assert_eq!(buf.as_ref(), [&head[..], tail].concat());
			match SubscribeResponse::decode_slice(&buf, Version::Lite07).unwrap().0 {
				SubscribeResponse::Start(decoded) => assert_eq!(decoded, msg),
				other => panic!("expected Start, got {other:?}"),
			}
		}
	}
	// Any other largest type, or ended, is malformed.
	for bad in [[4, 3, 5, 0, 3].to_vec(), [4, 6, 5, 0, 2, 3, 2, 2].to_vec()] {
		assert!(SubscribeResponse::decode_slice(&bad, Version::Lite07).is_err());
	}
	// Type 0, lite-06's start, is unknown on lite-07, and type 4 is unknown before it.
	assert!(SubscribeResponse::decode_slice(&[0, 1, 4], Version::Lite07).is_err());
	assert!(SubscribeResponse::decode_slice(&[4, 3, 5, 0, 0], Version::Lite06).is_err());
}

#[test]
fn subscribe_end_roundtrips_on_lite05() {
	let resp = SubscribeResponse::End(SubscribeEnd { group: 7 });
	let mut buf = Vec::new();
	resp.encode(&mut Encoder::new(&mut buf, Version::Lite05.into()), Version::Lite05)
		.unwrap();
	// Type, length, exclusive final group.
	assert_eq!(buf, [1, 1, 7]);
	let mut slice = buf.as_slice();
	match crate::coding::decode_buf(&mut slice, Version::Lite05, |r, v| SubscribeResponse::decode(r, v)).unwrap() {
		SubscribeResponse::End(end) => assert_eq!(end.group, 7),
		other => panic!("expected End, got {other:?}"),
	}
}

#[test]
fn subscribe_drop_is_type_2_on_lite05() {
	let resp = SubscribeResponse::Drop(SubscribeDrop { groups: 1..4 });
	let mut buf = Vec::new();
	resp.encode(&mut Encoder::new(&mut buf, Version::Lite05.into()), Version::Lite05)
		.unwrap();
	// Type discriminator is the first varint; on Lite05 DROP is 0x2.
	assert_eq!(buf[0], 2);

	let mut slice = buf.as_slice();
	match crate::coding::decode_buf(&mut slice, Version::Lite05, |r, v| SubscribeResponse::decode(r, v)).unwrap() {
		SubscribeResponse::Drop(drop) => assert_eq!(drop.groups, 1..4),
		other => panic!("expected Drop, got {other:?}"),
	}
}

#[test]
fn subscribe_drop_is_type_1_on_lite04() {
	let resp = SubscribeResponse::Drop(SubscribeDrop { groups: 1..4 });
	let mut buf = Vec::new();
	resp.encode(&mut Encoder::new(&mut buf, Version::Lite04.into()), Version::Lite04)
		.unwrap();
	assert_eq!(buf[0], 1);
}

use crate::track::Position;

fn absolute(group: u64, frame: u64) -> Option<Anchor> {
	Some(Anchor::Absolute(Position { group, frame }))
}

fn subscribe_sample() -> Subscribe<'static> {
	Subscribe {
		order: crate::track::Order::Descending,
		identity: None,
		node: None,
		id: 1,
		broadcast: Path::from_static("room"),
		track: Cow::Borrowed("video"),
		priority: 3,
		max_delay: Some(std::time::Duration::from_millis(250)),
		// Groups 7 through 9.
		ranges: vec![Range {
			start: absolute(7, 0),
			end: absolute(10, 0),
			..Range::OPEN
		}],
		meta: false,
		continues: None,
	}
}

/// The sample bounded partway through its groups, as only lite-06 carries.
fn framed_sample() -> Subscribe<'static> {
	Subscribe {
		// Group 7 from frame 4, through frame 2 of group 9.
		ranges: vec![Range {
			start: absolute(7, 4),
			end: absolute(9, 3),
			..Range::OPEN
		}],
		..subscribe_sample()
	}
}

fn roundtrip(msg: &Subscribe<'_>, version: Version) -> Subscribe<'static> {
	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	crate::coding::decode_from(&mut buf.as_slice(), version, Subscribe::decode_msg)
		.unwrap()
		.into_owned()
}

/// `ranges` as a wire before lite-07 decodes them: at `msg`'s one priority and order.
fn legacy(msg: &Subscribe<'_>, ranges: impl IntoIterator<Item = Range>) -> Vec<Range> {
	let policy = Policy {
		priority: msg.priority,
		order: msg.order,
	};
	ranges.into_iter().map(|range| range.with_policy(policy)).collect()
}

fn encode(msg: &Subscribe<'_>, version: Version) -> Result<Vec<u8>, EncodeError> {
	let mut buf = Vec::new();
	msg.encode_msg(&mut Encoder::new(&mut buf, version.into()), version)?;
	Ok(buf)
}

/// Only lite-07 names the origin node; older versions decode as letting the
/// publisher select.
#[test]
fn node_roundtrips_only_on_lite07() {
	let mut msg = subscribe_sample();
	msg.node = Some(crate::route::NodeName {
		relay: crate::NodeId::new(0x7a3f).unwrap(),
		marked: false,
	});
	assert_eq!(
		roundtrip(&msg, Version::Lite07).node,
		Some(crate::route::NodeName {
			relay: crate::NodeId::new(0x7a3f).unwrap(),
			marked: false,
		})
	);
	assert_eq!(roundtrip(&msg, Version::Lite06).node, None);
}

/// Lite-06 carries one range's frame bounds; an inclusive `Frame End` on the wire is the
/// exclusive position just past it here.
#[test]
fn subscribe_frame_bounds_roundtrip() {
	let msg = framed_sample();
	assert_eq!(
		roundtrip(&msg, Version::Lite06).ranges,
		legacy(&msg, msg.ranges.clone())
	);
}

/// The whole-group defaults are what a version without the fields decodes to, so
/// lite-05 stays byte-identical. Compared without a floor, since `Group Start` itself
/// encodes differently across the two (see `group_start_is_absolute_on_lite06`).
#[test]
fn subscribe_drops_the_retired_ordered_byte_on_lite06() {
	let mut msg = subscribe_sample();
	msg.ranges = vec![Range {
		start: None,
		end: absolute(10, 0),
		..Range::OPEN
	}];

	let lite05 = encode(&msg, Version::Lite05).unwrap();
	let lite06 = encode(&msg, Version::Lite06).unwrap();

	// The two layouts diverge in exactly one place: the retired byte lite-05 still
	// reserves. A deployed peer's field offsets depend on it being there and zero.
	let ordered_at = lite05
		.iter()
		.zip(&lite06)
		.position(|(a, b)| a != b)
		.expect("the layouts must diverge at the retired byte");
	assert_eq!(lite05[ordered_at], 0, "the retired byte is written as zero");

	// Remove it and lite-06 is the same message plus the two defaulted frame varints.
	let mut spliced = lite05.clone();
	spliced.remove(ordered_at);
	assert_eq!(&lite06[..spliced.len()], &spliced[..]);
	assert_eq!(&lite06[spliced.len()..], &[0, 0]);

	let got = crate::coding::decode_from(&mut lite05.as_slice(), Version::Lite05, |r, v| {
		Subscribe::decode_msg(r, v)
	})
	.unwrap();
	assert_eq!(got.ranges, legacy(&msg, msg.ranges.clone()));
}

/// Lite06 carries the raw floor; pre-06 wires encode the key + 1 with 0 meaning
/// the latest group. An explicit group 0 is that key, so it round-trips as group 0
/// rather than as the latest group.
#[test]
fn group_start_is_absolute_on_lite06() {
	let mut msg = subscribe_sample();
	msg.ranges = vec![Range {
		start: absolute(7, 0),
		end: None,
		..Range::OPEN
	}];

	let lite05 = encode(&msg, Version::Lite05).unwrap();
	let lite06 = encode(&msg, Version::Lite06).unwrap();
	assert_eq!(
		roundtrip(&msg, Version::Lite05).ranges,
		legacy(&msg, msg.ranges.clone())
	);
	assert_eq!(
		roundtrip(&msg, Version::Lite06).ranges,
		legacy(&msg, msg.ranges.clone())
	);
	// The raw byte differs: 7 on the wire, not 7 + 1.
	assert_ne!(lite05, lite06);

	// No floor and a floor of 0 are the same absence of a constraint on lite-06:
	// byte-identical on the wire, and decoded as no start.
	msg.ranges = vec![Range::OPEN];
	let absent = encode(&msg, Version::Lite06).unwrap();
	msg.ranges[0].start = absolute(0, 0);
	let zero = encode(&msg, Version::Lite06).unwrap();
	assert_eq!(absent, zero);
	let got = crate::coding::decode_from(&mut zero.as_slice(), Version::Lite06, |r, v| {
		Subscribe::decode_msg(r, v)
	})
	.unwrap();
	assert_eq!(got.ranges, legacy(&msg, [Range::OPEN]));

	// On the pre-06 wire an explicit group 0 is key + 1, distinct from an
	// absent start (the latest group).
	let explicit = encode(&msg, Version::Lite05).unwrap();
	assert_eq!(
		roundtrip(&msg, Version::Lite05).ranges,
		legacy(&msg, msg.ranges.clone())
	);
	msg.ranges = vec![Range::OPEN];
	let latest = encode(&msg, Version::Lite05).unwrap();
	assert_ne!(explicit, latest);
	assert_eq!(roundtrip(&msg, Version::Lite05).ranges, legacy(&msg, [Range::OPEN]));
	assert_eq!(encode(&msg, Version::Lite06).unwrap(), absent);
}

/// A subscription can resume partway through group 0 (a catalog never leaves it), so
/// a `Frame Start` qualifying the zero floor must survive the round trip.
#[test]
fn frame_start_may_qualify_group_zero_on_lite06() {
	let mut msg = framed_sample();
	msg.ranges[0].start = absolute(0, 4);
	assert_eq!(
		roundtrip(&msg, Version::Lite06).ranges,
		legacy(&msg, msg.ranges.clone())
	);
}

/// Silently widening to the whole group would deliver frames the caller excluded.
#[test]
fn subscribe_frame_bounds_rejected_before_lite06() {
	assert!(encode(&framed_sample(), Version::Lite05).is_err());
}

/// Frames are numbered per group, so a lite-06 `Frame End` without the `Group End` it
/// qualifies has nothing to count from.
#[test]
fn subscribe_frame_end_without_group_end_is_invalid() {
	let version = Version::Lite06;
	let mut buf = Vec::new();
	let mut w = Encoder::new(&mut buf, version.into());
	w.varint(1).unwrap();
	Path::from_static("room").encode(&mut w, version).unwrap();
	w.string("video").unwrap();
	w.u8(0);
	w.varint(0).unwrap(); // max delay
	w.varint(0).unwrap(); // group start
	w.varint(0).unwrap(); // group end: none
	w.varint(0).unwrap(); // frame start
	w.varint(8).unwrap(); // frame end: 7
	assert!(matches!(
		crate::coding::decode_from(&mut buf.as_slice(), version, Subscribe::decode_msg),
		Err(DecodeError::InvalidSubscribeLocation)
	));
}

/// Lite-07 carries every range, each end at a time or open.
#[test]
fn ranges_roundtrip_on_lite07() {
	let mut msg = subscribe_sample();
	msg.ranges = vec![
		Range::OPEN,
		Range {
			start: None,
			end: Some(Anchor::Time(2)),
			..Range::OPEN
		},
		Range {
			start: Some(Anchor::Time(1_500)),
			end: Some(Anchor::Time(3_500)),
			..Range::OPEN
		},
		Range {
			start: Some(Anchor::Time(0)),
			end: Some(Anchor::Time(u64::MAX)),
			..Range::OPEN
		},
	];
	assert_eq!(roundtrip(&msg, Version::Lite07).ranges, msg.ranges);

	// An update from the oldest group to the same ranges adds every one of them.
	let mut sent = LiveRanges::new(Version::Lite07, &[Range::OPEN]);
	let update = SubscribeUpdate {
		wanted_group: None,
		priority: 3,
		max_delay: Some(std::time::Duration::from_millis(250)),
		ranges: sent.edit(&msg.ranges).unwrap(),
		order: crate::track::Order::Ascending,
	};
	let buf = update.encode_bytes(Version::Lite07).unwrap();
	let got =
		crate::coding::decode_buf(&mut buf.as_ref(), Version::Lite07, |r, v| SubscribeUpdate::decode(r, v)).unwrap();
	let mut live = LiveRanges::new(Version::Lite07, &[Range::OPEN]);
	live.apply(got.ranges).unwrap();
	let resolved: Vec<_> = live.iter().map(|(_, range)| *range).collect();
	assert_eq!(resolved, msg.ranges);
}

/// Lite-07 carries `Anchor::Absolute` as Position (type 2), allowing frame 0 and exact
/// group 0 without underflow (separate from `Anchor::Time`, type 1).
#[test]
fn lite07_roundtrips_position_at_frame_zero() {
	let mut msg = subscribe_sample();
	msg.ranges = vec![Range {
		start: absolute(7, 0),
		end: absolute(10, 0),
		..Range::OPEN
	}];
	assert_eq!(roundtrip(&msg, Version::Lite07).ranges, msg.ranges);
	let wire = encode(&msg, Version::Lite07).unwrap();
	// The count, priority 0 and descending, then type 2, group 7, frame 0, then type 2,
	// group 10, frame 0, then a payload `Meta`.
	assert!(wire.ends_with(&[1, 0x80, 0, 2, 7, 0, 2, 10, 0, 0]), "{wire:?}");

	// Group 0 works cleanly without underflow: [Position(0, 0), Position(1, 0)) and
	// even an empty [None, Position(0, 0)).
	msg.ranges = vec![Range {
		start: absolute(0, 0),
		end: absolute(1, 0),
		..Range::OPEN
	}];
	assert_eq!(roundtrip(&msg, Version::Lite07).ranges, msg.ranges);
	msg.ranges = vec![Range {
		start: None,
		end: absolute(0, 0),
		..Range::OPEN
	}];
	assert_eq!(roundtrip(&msg, Version::Lite07).ranges, msg.ranges);
}

/// A lite-07 start or end may be a Position (type 2), at frame 0 or partway through a group.
#[test]
fn lite07_starts_and_ends_partway_through_a_group() {
	let mut msg = framed_sample();
	assert_eq!(roundtrip(&msg, Version::Lite07).ranges, msg.ranges);
	let framed = encode(&msg, Version::Lite07).unwrap();
	// The policy, then type 2, start 7, frame 4, then type 2, start 9, frame 3, which it
	// stops before, then a payload `Meta`.
	assert!(framed.ends_with(&[1, 0x80, 0, 2, 7, 4, 2, 9, 3, 0]), "{framed:?}");
	assert_eq!(range_size(&msg.ranges[0], Version::Lite07.into()), Some(8));
	msg.ranges = vec![Range {
		start: absolute(7, 4),
		end: None,
		..Range::OPEN
	}];
	assert_eq!(roundtrip(&msg, Version::Lite07).ranges, msg.ranges);
	let position = encode(&msg, Version::Lite07).unwrap();
	// The policy, then type 2, start 7, frame 4, then no end, then a payload `Meta`.
	assert!(position.ends_with(&[1, 0x80, 0, 2, 7, 4, 0, 0]), "{position:?}");
	assert_eq!(
		range_size(&msg.ranges[0], Version::Lite07.into()),
		Some(6),
		"the size a range takes counts both fields"
	);

	let decode = |tail: &[u8]| {
		let mut wire = position.clone();
		wire.truncate(position.len() - 8);
		wire.extend_from_slice(&[1, 0x80, 0]);
		wire.extend_from_slice(tail);
		wire.push(0);
		crate::coding::decode_from(&mut wire.as_slice(), Version::Lite07, Subscribe::decode_msg).map(|_| ())
	};
	assert!(decode(&[2, 7, 4, 0]).is_ok());
	assert!(decode(&[2, 7, 0, 0]).is_ok());
	assert!(decode(&[1, 7, 2, 9, 4]).is_ok());
	assert!(decode(&[1, 7, 2, 9, 0]).is_ok());
}

/// An update sends only the ranges that changed, and the publisher resolves the same list,
/// with the same Range IDs, as the subscriber holds.
#[test]
fn lite07_updates_edit_only_the_changed_ranges() {
	let version = Version::Lite07;
	let (a, b, c) = (
		Range {
			start: Some(Anchor::Time(1)),
			end: Some(Anchor::Time(4)),
			..Range::OPEN
		},
		Range {
			start: Some(Anchor::Time(3)),
			end: None,
			..Range::OPEN
		},
		Range {
			start: Some(Anchor::Time(9_000)),
			end: None,
			..Range::OPEN
		},
	);
	let mut sent = LiveRanges::new(version, &[a, b]);
	let mut live = LiveRanges::new(version, &[a, b]);
	let mut step = |ranges: &[Range], expected: RangeEdit| {
		let edit = sent.edit(ranges).unwrap();
		assert_eq!(edit, expected);
		let update = SubscribeUpdate {
			wanted_group: None,
			priority: 0,
			max_delay: Some(std::time::Duration::ZERO),
			ranges: edit,
			order: crate::track::Order::Descending,
		};
		let buf = update.encode_bytes(version).unwrap();
		let got = crate::coding::decode_buf(&mut buf.as_ref(), version, |r, v| SubscribeUpdate::decode(r, v)).unwrap();
		live.apply(got.ranges).unwrap();
		assert_eq!(live.numbered(), sent.numbered());
	};

	let edit = |remove: &[u64], add: &[Range]| RangeEdit::Edit {
		remove: remove.to_vec(),
		add: add.to_vec(),
		retune: Vec::new(),
	};
	step(&[b, a], edit(&[], &[]));
	step(&[a, c], edit(&[1], &[c]));
	step(&[c, c, a], edit(&[], &[c]));
	step(&[b], edit(&[0, 2, 3], &[b]));
	assert_eq!(live.numbered(), [(4, b)]);
}

/// An edit naming a Range ID never assigned or already retired, one leaving nothing
/// live, or one adding more than a SUBSCRIBE carries, is refused.
#[test]
fn lite07_refuses_edits_it_cannot_apply() {
	let version = Version::Lite07;
	let edit = |remove: Vec<u64>, add: Vec<Range>| RangeEdit::Edit {
		remove,
		add,
		retune: Vec::new(),
	};
	let fresh = || LiveRanges::new(version, &[Range::OPEN]);
	assert!(
		fresh().apply(edit(vec![1], vec![Range::OPEN])).is_err(),
		"never assigned"
	);
	assert!(
		fresh().apply(edit(vec![0, 0], vec![Range::OPEN])).is_err(),
		"retired twice"
	);
	assert!(fresh().apply(edit(vec![0], vec![])).is_err(), "nothing left");
	assert!(
		fresh().apply(RangeEdit::Replace(vec![Range::OPEN])).is_err(),
		"not on lite-07"
	);

	let mut live = fresh();
	let one = Range {
		start: absolute(1 << 40, 1 << 40),
		end: absolute(1 << 41, 1 << 40),
		..Range::OPEN
	};
	// Each update fits in a message, but together they would not fit in a SUBSCRIBE.
	let mut refused = false;
	for _ in 0..(super::super::message::MAX_MESSAGE_SIZE / 16) {
		if live.apply(edit(vec![], vec![one; 8])).is_err() {
			refused = true;
			break;
		}
	}
	assert!(refused, "the live ranges are held to one SUBSCRIBE");
}

/// An edit resolves to the Range IDs it names, and edits waiting to apply fold into one
/// that names what stayed retired or added.
#[test]
fn lite07_an_edit_names_its_range_ids() {
	let mut live = LiveRanges::new(Version::Lite07, &[Range::OPEN]);
	let range = |group| Range {
		start: absolute(group, 0),
		end: None,
		..Range::OPEN
	};
	let first = live
		.apply(RangeEdit::Edit {
			remove: vec![0],
			add: vec![range(4), range(5)],
			retune: Vec::new(),
		})
		.unwrap();
	assert_eq!(
		first,
		Applied::Edit {
			retired: vec![0],
			added: vec![(1, range(4)), (2, range(5))],
			retuned: Vec::new(),
		}
	);
	let second = live
		.apply(RangeEdit::Edit {
			remove: vec![1],
			add: vec![range(6)],
			retune: Vec::new(),
		})
		.unwrap();
	assert_eq!(
		first.then(second),
		Applied::Edit {
			retired: vec![0],
			added: vec![(2, range(5)), (3, range(6))],
			retuned: Vec::new(),
		}
	);
}

/// An edit to ranges too large for a SUBSCRIBE is refused before anything changes, so the
/// live ranges stay those last sent and the next edit is made against them.
#[test]
fn lite07_a_refused_edit_leaves_the_ranges_as_sent() {
	let mut live = LiveRanges::new(Version::Lite07, &[Range::OPEN]);
	let wide: Vec<Range> = (0..super::super::message::MAX_MESSAGE_SIZE as u64 / 4)
		.map(|group| Range {
			start: absolute(group << 20, 0),
			end: absolute((group << 20) + 1, 0),
			..Range::OPEN
		})
		.collect();
	assert!(matches!(live.edit(&wide), Err(EncodeError::TooLarge)));
	assert_eq!(live.numbered(), [(0, Range::OPEN)]);
	assert_eq!(live.next(), 1);
	assert_eq!(
		live.edit(&wide[..2]).unwrap(),
		RangeEdit::Edit {
			remove: vec![0],
			add: wide[..2].to_vec(),
			retune: Vec::new(),
		}
	);
}

/// A subscription asking for nothing is refused both ways, and an unknown anchor type
/// is malformed.
#[test]
fn lite07_refuses_an_empty_list_and_unknown_anchors() {
	let version = Version::Lite07;
	let mut msg = subscribe_sample();
	msg.ranges.clear();
	assert!(matches!(encode(&msg, version), Err(EncodeError::InvalidState)));

	msg.ranges = vec![Range::OPEN];
	let mut buf = encode(&msg, version).unwrap();
	// The list is last before `Meta`: a count of one, the policy, then two anchors of type 0.
	let at = buf.len() - 6;
	assert_eq!(&buf[at..], [1, 0x80, 0, 0, 0, 0]);
	buf[at] = 0;
	buf.truncate(at + 1);
	assert!(matches!(
		crate::coding::decode_from(&mut buf.as_slice(), version, Subscribe::decode_msg),
		Err(DecodeError::InvalidSubscribeLocation)
	));

	// Type 2 was a relative anchor before lite-07 dropped it, and is a Position now, a start
	// or an end; type 3 is Live and type 4 Joined, each a start only; type 5 is assigned to
	// nothing, as a start or an end. Each closes the session with a PROTOCOL_VIOLATION.
	// Each anchor's type counts back from the end, past the trailing `Meta`.
	let starts = [5].map(|kind| (3, kind));
	let ends = [3, 4, 5].map(|kind| (2, kind));
	for (back, kind) in starts.into_iter().chain(ends) {
		let mut buf = encode(&msg, version).unwrap();
		let at = buf.len() - back;
		buf[at] = kind;
		let err = crate::coding::decode_from(&mut buf.as_slice(), version, Subscribe::decode_msg).unwrap_err();
		assert!(matches!(err, DecodeError::InvalidValue), "{back} {kind}");
		let session = crate::SessionError::from(&crate::Error::Decode(err));
		assert!(matches!(session, crate::SessionError::ProtocolViolation));
	}
}

/// Lite-07's trailing `Meta` byte roundtrips, any value but 0 or 1 is a PROTOCOL_VIOLATION,
/// and an older wire, which has none, refuses to carry a metadata subscription.
#[test]
fn meta_is_lite07s_trailing_byte() {
	let mut msg = subscribe_sample();
	msg.meta = true;
	assert!(roundtrip(&msg, Version::Lite07).meta);
	let mut buf = encode(&msg, Version::Lite07).unwrap();
	assert_eq!(buf.last(), Some(&1));
	*buf.last_mut().unwrap() = 2;
	let err = crate::coding::decode_from(&mut buf.as_slice(), Version::Lite07, Subscribe::decode_msg).unwrap_err();
	assert!(matches!(err, DecodeError::InvalidValue));
	let session = crate::SessionError::from(&crate::Error::Decode(err));
	assert!(matches!(session, crate::SessionError::ProtocolViolation));
	for version in [Version::Lite05, Version::Lite06] {
		assert!(matches!(encode(&msg, version), Err(EncodeError::Version)), "{version}");
	}
}

/// An older wire carries one span with absolute ends, so anything else is refused for
/// the caller to narrow first.
#[test]
fn older_wires_refuse_what_one_span_cannot_carry() {
	let refused = [
		vec![Range::OPEN, Range::OPEN],
		vec![Range {
			start: Some(Anchor::Time(1_500)),
			end: None,
			..Range::OPEN
		}],
		vec![Range {
			start: None,
			end: Some(Anchor::Time(1)),
			..Range::OPEN
		}],
	];
	for version in [Version::Lite03, Version::Lite05, Version::Lite06] {
		for ranges in &refused {
			let mut msg = subscribe_sample();
			msg.ranges = ranges.clone();
			assert!(
				matches!(encode(&msg, version), Err(EncodeError::Version)),
				"{version}: {ranges:?}"
			);
		}
	}
}

#[test]
fn subscribe_ok_rejected_on_lite05() {
	let resp = SubscribeResponse::Ok(SubscribeOk {
		priority: 1,
		max_delay: std::time::Duration::ZERO,
		start_group: None,
		end_group: None,
	});
	let mut buf = Vec::new();
	assert!(
		resp.encode(&mut Encoder::new(&mut buf, Version::Lite05.into()), Version::Lite05)
			.is_err()
	);
}

/// Lite-07 carries `Wanted Group` on SUBSCRIBE_UPDATE; older versions drop it.
#[test]
fn wanted_group_roundtrips_only_on_lite07() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for wanted in [None, Some(0), Some(1), Some(u64::MAX - 1)] {
			let update = SubscribeUpdate {
				wanted_group: wanted,
				priority: 0,
				max_delay: Some(std::time::Duration::ZERO),
				ranges: LiveRanges::new(version, &[Range::OPEN]).unchanged(),
				order: crate::track::Order::Descending,
			};
			let buf = update.encode_bytes(version).unwrap();
			let got =
				crate::coding::decode_buf(&mut buf.as_ref(), version, |r, v| SubscribeUpdate::decode(r, v)).unwrap();
			assert_eq!(got.wanted_group, if version.has_refresh() { wanted } else { None });
		}
	}
}

/// `Subscriber Max Age` is bare milliseconds before lite-07, so no limit goes out as the
/// largest every peer reads and reads back as no limit. Lite01/02 carry none, and lite-07
/// none either, since each live start carries its own.
#[test]
fn max_delay_is_carried_only_before_lite07() {
	let ms = std::time::Duration::from_millis;
	let encoded = |version: Version, max_delay| {
		let mut buf = Vec::new();
		encode_max_delay(&mut Encoder::new(&mut buf, version.into()), version, max_delay).unwrap();
		let wire = (!buf.is_empty()).then(|| Decoder::new(&buf, version.into()).varint().unwrap());
		let got = decode_max_delay(&mut Decoder::new(&buf, version.into()), version).unwrap();
		(wire, got)
	};
	assert_eq!(encoded(Version::Lite07, Some(ms(250))), (None, None));
	assert_eq!(encoded(Version::Lite06, Some(ms(250))), (Some(250), Some(ms(250))));
	assert_eq!(encoded(Version::Lite06, Some(ms(0))), (Some(0), Some(ms(0))));
	assert_eq!(encoded(Version::Lite06, None), (Some(MAX_SAFE_DELAY_MS), None));
	assert_eq!(
		encoded(Version::Lite06, Some(ms(MAX_SAFE_DELAY_MS - 1))),
		(Some(MAX_SAFE_DELAY_MS - 1), Some(ms(MAX_SAFE_DELAY_MS - 1)))
	);

	let mut msg = subscribe_sample();
	msg.max_delay = Some(ms(250));
	for version in [Version::Lite01, Version::Lite02, Version::Lite07] {
		assert_eq!(roundtrip(&msg, version).max_delay, None, "{version}");
	}
	assert_eq!(roundtrip(&msg, Version::Lite03).max_delay, Some(ms(250)));
}

/// A live start's max age rides in milliseconds plus one, rounded up, 0 for no limit.
#[test]
fn a_live_starts_max_age_roundtrips_on_lite07() {
	let ms = std::time::Duration::from_millis;
	let live = |max| Range {
		start: Some(Anchor::live(max)),
		end: None,
		..Range::OPEN
	};
	for (max, wire) in [
		(None, None),
		(Some(ms(0)), Some(ms(0))),
		(Some(ms(250)), Some(ms(250))),
		(Some(std::time::Duration::from_micros(1500)), Some(ms(2))),
	] {
		let mut msg = subscribe_sample();
		msg.ranges = vec![live(max)];
		assert_eq!(roundtrip(&msg, Version::Lite07).ranges, vec![live(wire)], "{max:?}");
	}
}

/// A placed live join rides as type 4: its group, a frame that may be 0, then its max age
/// as a live start carries it. Only a start, and only lite-07: an older wire refuses it for
/// the caller to carry as a position first.
#[test]
fn a_joined_start_roundtrips_on_lite07() {
	let ms = std::time::Duration::from_millis;
	let joined = |group, frame, max| Range {
		start: Some(Anchor::Joined {
			at: Position { group, frame },
			max,
		}),
		end: Some(Anchor::Time(9_000)),
		..Range::OPEN
	};
	for (range, wire) in [
		(joined(1_500, 0, None), joined(1_500, 0, None)),
		(joined(1_500, 3, Some(ms(0))), joined(1_500, 3, Some(ms(0)))),
		(joined(0, 7, Some(ms(250))), joined(0, 7, Some(ms(250)))),
		(
			joined(9, 1, Some(std::time::Duration::from_micros(1500))),
			joined(9, 1, Some(ms(2))),
		),
	] {
		let mut msg = subscribe_sample();
		msg.ranges = vec![range];
		assert_eq!(roundtrip(&msg, Version::Lite07).ranges, vec![wire], "{range:?}");
	}

	// The count, the policy, the type, group, frame, and max age plus one, then the end's
	// type and time, 251 and 9000 each in two bytes, then a payload `Meta`.
	let mut msg = subscribe_sample();
	msg.ranges = vec![joined(5, 0, Some(ms(250)))];
	let buf = encode(&msg, Version::Lite07).unwrap();
	let tail = [1, 0x80, 0, 4, 5, 0, 0x80, 251, 1, 0xa3, 0x28, 0];
	assert_eq!(&buf[buf.len() - tail.len()..], tail);

	// An end can't be a join, placed or not.
	msg.ranges = vec![Range {
		start: None,
		end: joined(5, 0, None).start,
		..Range::OPEN
	}];
	assert!(matches!(encode(&msg, Version::Lite07), Err(EncodeError::InvalidState)));

	msg.ranges = vec![Range {
		start: joined(5, 1, None).start,
		end: None,
		..Range::OPEN
	}];
	for version in [Version::Lite03, Version::Lite05, Version::Lite06] {
		assert!(matches!(encode(&msg, version), Err(EncodeError::Version)), "{version}");
	}
}

/// A placed join retunes its max age in place like a live one, kept where it was placed;
/// one placed elsewhere is another range.
#[test]
fn lite07_retunes_a_placed_join_in_place() {
	let ms = std::time::Duration::from_millis;
	let version = Version::Lite07;
	let joined = |group, max| Range {
		start: Some(Anchor::Joined {
			at: Position { group, frame: 2 },
			max,
		}),
		end: None,
		..Range::OPEN
	};
	let mut sent = LiveRanges::new(version, &[joined(5, Some(ms(500)))]);
	let mut live_side = LiveRanges::new(version, &[joined(5, Some(ms(500)))]);
	let edit = sent.edit(&[joined(5, None)]).unwrap();
	assert_eq!(
		edit,
		RangeEdit::Edit {
			remove: vec![],
			add: vec![],
			retune: vec![(0, Retune::max(None))],
		}
	);
	live_side.apply(edit).unwrap();
	assert_eq!(live_side.numbered(), vec![(0, joined(5, None))]);

	let edit = sent.edit(&[joined(6, None)]).unwrap();
	assert_eq!(
		edit,
		RangeEdit::Edit {
			remove: vec![0],
			add: vec![joined(6, None)],
			retune: vec![],
		}
	);
}

/// An update retunes a live join wanted under another max age alone in place, keeping its
/// Range ID and so where it was placed; anything else about it changing replaces it, as does
/// widening one that joined at the latest group alone. The publisher refuses a retune naming no
/// live join, or one twice.
#[test]
fn lite07_retunes_a_live_join_in_place() {
	let ms = std::time::Duration::from_millis;
	let version = Version::Lite07;
	let live = |max| Range {
		start: Some(Anchor::live(Some(ms(max)))),
		end: None,
		..Range::OPEN
	};
	let time = Range {
		start: Some(Anchor::Time(5)),
		end: None,
		..Range::OPEN
	};
	let mut sent = LiveRanges::new(version, &[live(500), time]);
	let mut live_side = LiveRanges::new(version, &[live(500), time]);

	let edit = sent.edit(&[live(2000), time]).unwrap();
	assert_eq!(
		edit,
		RangeEdit::Edit {
			remove: vec![],
			add: vec![],
			retune: vec![(0, Retune::max(Some(ms(2000))))],
		}
	);
	let update = SubscribeUpdate {
		wanted_group: None,
		priority: 0,
		max_delay: None,
		ranges: edit,
		order: crate::track::Order::Descending,
	};
	let buf = update.encode_bytes(version).unwrap();
	let got = crate::coding::decode_buf(&mut buf.as_ref(), version, |r, v| SubscribeUpdate::decode(r, v)).unwrap();
	assert_eq!(
		live_side.apply(got.ranges).unwrap(),
		Applied::Edit {
			retired: vec![],
			added: vec![],
			retuned: vec![(0, live(2000))],
		}
	);
	assert_eq!(live_side.numbered(), sent.numbered());

	// Another end is another join, placed afresh.
	let ended = Range {
		end: Some(Anchor::Time(9)),
		..live(2000)
	};
	let edit = sent.edit(&[ended, time]).unwrap();
	assert_eq!(
		edit,
		RangeEdit::Edit {
			remove: vec![0],
			add: vec![ended],
			retune: vec![],
		}
	);
	live_side.apply(edit).unwrap();

	let retune = |retune| RangeEdit::Edit {
		remove: vec![],
		add: vec![],
		retune,
	};
	let max = |max| Retune::max(max);
	assert!(
		live_side.clone().apply(retune(vec![(1, max(Some(ms(5))))])).is_err(),
		"a time start has no max age"
	);
	assert!(
		live_side.clone().apply(retune(vec![(1, max(None))])).is_ok(),
		"but takes a new policy"
	);
	assert!(
		live_side.clone().apply(retune(vec![(0, max(None))])).is_err(),
		"retired"
	);
	assert!(
		live_side
			.clone()
			.apply(retune(vec![(2, max(None)), (2, max(None))]))
			.is_err(),
		"twice"
	);
	assert!(live_side.apply(retune(vec![(2, max(None))])).is_ok());
}

/// A live join that asked for the latest group alone is replaced once it widens, since a
/// deployed 0.22 publisher keeps it at the group it joined at, with no `Min Age` this time. One
/// narrowed to that group alone is retuned, and widens in place again, as its start never moved.
#[test]
fn lite07_replaces_a_latest_join_that_widens() {
	let ms = |millis| Some(std::time::Duration::from_millis(millis));
	let live = |max| Range {
		start: Some(Anchor::live(max)),
		..Range::OPEN
	};
	let mut sent = LiveRanges::new(Version::Lite07, &[live(ms(0))]);
	let edit = sent.edit(&[live(ms(5000))]).unwrap();
	assert_eq!(
		edit,
		RangeEdit::Edit {
			remove: vec![0],
			add: vec![live(ms(5000))],
			retune: vec![],
		}
	);

	for max in [ms(0), ms(5000)] {
		let edit = sent.edit(&[live(max)]).unwrap();
		assert_eq!(
			edit,
			RangeEdit::Edit {
				remove: vec![],
				add: vec![],
				retune: vec![(1, Retune::max(max))],
			}
		);
		assert_eq!(sent.edit(&[live(max)]).unwrap(), sent.unchanged(), "asked already");
	}
}

/// Lite-07 still carries a live join's deprecated `Min Age` beside its `Max Age`, on SUBSCRIBE
/// and SUBSCRIBE_UPDATE alike: 0 ms beside a `Max Age` of 0 ms alone, and absent otherwise. Any
/// other one received is ignored. An end refuses a live join, and an older wire carries it as no
/// start.
#[test]
fn a_live_start_roundtrips_only_on_lite07() {
	let ms = |millis| Some(std::time::Duration::from_millis(millis));
	let live = |max| Range {
		start: Some(Anchor::live(max)),
		end: Some(Anchor::Time(9)),
		..Range::OPEN
	};
	for (max, min_age, max_age) in [(None, 0, 0), (ms(0), 1, 1), (ms(250), 0, 251)] {
		let wire = wire_anchor(Some(Anchor::live(max)), false).unwrap();
		assert_eq!(wire, (3, [Some(min_age), Some(max_age), None]), "{max:?}");

		let mut msg = subscribe_sample();
		msg.ranges = vec![live(max)];
		assert_eq!(roundtrip(&msg, Version::Lite07).ranges, msg.ranges);

		let update = SubscribeUpdate {
			wanted_group: None,
			priority: 0,
			max_delay: Some(std::time::Duration::ZERO),
			ranges: LiveRanges::new(Version::Lite07, &[]).edit(&[live(max)]).unwrap(),
			order: crate::track::Order::Descending,
		};
		let buf = update.encode_bytes(Version::Lite07).unwrap();
		let got = crate::coding::decode_buf(&mut buf.as_ref(), Version::Lite07, |r, v| SubscribeUpdate::decode(r, v))
			.unwrap();
		assert!(matches!(got.ranges, RangeEdit::Edit { add, .. } if add == [live(max)]));
	}

	// What a deployed 0.22 peer may send: only a `Min Age` of 0 ms says anything.
	for (min_age, latest) in [(0, false), (1, true), (2, false), (251, false)] {
		let mut buf = Vec::new();
		let mut w = Encoder::new(&mut buf, Version::Lite07.into());
		for value in [3, min_age, 501] {
			w.varint(value).unwrap();
		}
		let got = decode_anchor(&mut Decoder::new(&buf, Version::Lite07.into()), false).unwrap();
		assert_eq!(got, Some(Anchor::Live { latest, max: ms(500) }), "{min_age}");
	}

	// No start on a wire without the Anchor.
	let mut msg = subscribe_sample();
	msg.ranges = vec![Range {
		start: Some(Anchor::live(None)),
		end: None,
		..Range::OPEN
	}];
	assert_eq!(roundtrip(&msg, Version::Lite06).ranges, legacy(&msg, [Range::OPEN]));

	// A live end is refused both ways.
	msg.ranges = vec![Range {
		start: None,
		end: Some(Anchor::live(None)),
		..Range::OPEN
	}];
	assert!(msg.encode_bytes(Version::Lite07).is_err());
	let mut buf = Vec::new();
	let mut w = Encoder::new(&mut buf, Version::Lite07.into());
	w.varint(1).unwrap();
	w.u8(0x80);
	w.u8(0);
	for value in [0, 3, 250] {
		w.varint(value).unwrap();
	}
	assert!(matches!(
		decode_range_list(&mut Decoder::new(&buf, Version::Lite07.into())),
		Err(DecodeError::InvalidValue)
	));
}

/// Lite-07 carries each range's `Priority` then `Group Order`, on a SUBSCRIBE's ranges and
/// a SUBSCRIBE_UPDATE's retunes alike, and refuses an order it does not define.
#[test]
fn range_policy_roundtrips_on_lite07() {
	use crate::track::Order;

	let version = Version::Lite07;
	for order in [Order::Ascending, Order::Descending] {
		let policy = Policy { priority: -3, order };
		let mut msg = subscribe_sample();
		msg.ranges = vec![Range::OPEN.with_policy(policy)];
		let got = roundtrip(&msg, version);
		assert_eq!(got.ranges[0].policy(), policy);
		// The subscription as a whole runs at its one range's policy.
		assert_eq!((got.priority, got.order), (policy.priority, policy.order));

		let update = SubscribeUpdate {
			wanted_group: None,
			priority: 0,
			max_delay: None,
			ranges: RangeEdit::Edit {
				remove: Vec::new(),
				add: Vec::new(),
				retune: vec![(0, Retune { policy, max: None })],
			},
			order: Order::Descending,
		};
		let mut buf = Vec::new();
		update
			.encode_msg(&mut Encoder::new(&mut buf, version.into()), version)
			.unwrap();
		// The retune ends the edit: its Range ID, priority, order, then no max age, then no
		// wanted group.
		let at = buf.len() - 5;
		assert_eq!(
			&buf[at..],
			[
				0,
				super::super::priority::to_wire(-3),
				u8::from(order == Order::Ascending),
				0,
				0
			]
		);
		let got =
			crate::coding::decode_buf(&mut buf.as_slice(), version, |r, v| SubscribeUpdate::decode_msg(r, v)).unwrap();
		assert_eq!(got.ranges, update.ranges);

		buf[at + 2] = 2;
		assert!(matches!(
			crate::coding::decode_buf(&mut buf.as_slice(), version, |r, v| SubscribeUpdate::decode_msg(r, v)),
			Err(DecodeError::InvalidValue)
		));
	}

	// Ranges at different policies: the subscription runs at the highest priority, newest
	// first if any range there asks so.
	let mut msg = subscribe_sample();
	msg.ranges = vec![
		Range::OPEN.with_policy(Policy {
			priority: 1,
			order: Order::Ascending,
		}),
		Range {
			start: absolute(7, 0),
			end: absolute(10, 0),
			..Range::OPEN
		}
		.with_policy(Policy {
			priority: 5,
			order: Order::Ascending,
		}),
	];
	let got = roundtrip(&msg, version);
	assert_eq!((got.priority, got.order), (5, Order::Ascending));
}

/// No earlier wire has `Group Order`, so an ascending subscription falls back to
/// descending, byte-identical to one that never asked.
#[test]
fn group_order_falls_back_before_lite07() {
	use crate::track::Order;

	for version in [Version::Lite03, Version::Lite05, Version::Lite06] {
		let mut msg = subscribe_sample();
		msg.ranges = vec![Range {
			start: absolute(7, 0),
			end: absolute(10, 0),
			..Range::OPEN
		}];
		let descending = encode(&msg, version).unwrap();
		msg.order = Order::Ascending;
		let ascending = encode(&msg, version).unwrap();
		assert_eq!(ascending, descending, "{version}");

		let got = crate::coding::decode_from(&mut ascending.as_slice(), version, Subscribe::decode_msg).unwrap();
		assert_eq!(got.order, Order::Descending, "{version}");
	}
}

#[cfg(feature = "async")]
#[test]
fn live_max_age_boundaries() {
	use crate::{ledger, track};
	use std::time::Duration;

	let ages: Vec<Option<u64>> = serde_json::from_str(include_str!("../../../fixtures/live-max-age.json")).unwrap();
	let version = Version::Lite07;
	let mut sent = LiveRanges::new(version, &[]);
	let mut received = LiveRanges::new(version, &[]);
	for millis in ages {
		let max = millis.map(Duration::from_millis);
		let budget = track::budget(max);
		assert_eq!(track::max_of(budget), max);
		assert_eq!(
			ledger::grace(budget),
			max.filter(|d| !d.is_zero()).unwrap_or(ledger::GRACE)
		);
		let verdict = SubscribeResponse::given_up(1..2, &track::Hole::stale(budget), Some(Duration::ZERO), version);
		match verdict {
			SubscribeResponse::Old(old) => assert_eq!(Some(old.max_age), max),
			SubscribeResponse::Drop(_) => assert_eq!(max, None),
			other => panic!("unexpected verdict {other:?}"),
		}
		// Expired by the publisher's max age alone: no live join asked for one.
		let verdict = SubscribeResponse::given_up(1..2, &track::Hole::stale(budget), None, version);
		assert!(matches!(verdict, SubscribeResponse::Drop(_)), "{verdict:?}");

		let mut msg = subscribe_sample();
		msg.max_delay = max;
		for legacy in [Version::Lite03, Version::Lite04, Version::Lite05, Version::Lite06] {
			assert_eq!(
				roundtrip(&msg, legacy).max_delay,
				max.filter(|_| millis != Some(MAX_SAFE_DELAY_MS))
			);
		}
		msg.ranges = [
			Anchor::live(max),
			Anchor::Joined {
				at: Position::group(5),
				max,
			},
		]
		.map(|start| Range {
			start: Some(start),
			..Range::OPEN
		})
		.into();
		let got = roundtrip(&msg, version);
		assert_eq!(got.ranges, msg.ranges);
		let update = SubscribeUpdate {
			wanted_group: None,
			priority: 0,
			max_delay: None,
			ranges: sent.edit(&got.ranges).unwrap(),
			order: track::Order::Descending,
		};
		let buf = update.encode_bytes(version).unwrap();
		let got = crate::coding::decode_buf(&mut buf.as_ref(), version, |r, v| SubscribeUpdate::decode(r, v)).unwrap();
		received.apply(got.ranges).unwrap();
		assert_eq!(received.numbered(), sent.numbered());
		assert!((received.numbered().iter()).all(|(_, range)| range.max() == Some(max)));
	}
}
