//! The `ingest` target: a group stream's bytes through the incremental ingest a session
//! runs, moq-lite's [`lite::FrameIngest`] or moq-transport's [`ietf::GroupIngest`].
//!
//! The ingest is a state machine resumed wherever a read runs short, so what it builds
//! must not depend on where the transport split the stream. Each input runs whole, then
//! a byte at a time, then in chunks the input picks, and all three must leave the same
//! frames and the same ending. Every byte a frame holds came off the stream, and on a
//! clean end every byte of the stream is accounted for by a frame or its header.

use bytes::Bytes;

use super::Chunks;
use crate::{
	Timescale, broadcast, cache,
	coding::{self, Decode},
	group, ietf, lite,
	model::object::{Fields, TrackProperties},
	track,
};

/// The longest varint either codec writes: nine bytes for leading-ones, eight for QUIC.
const MAX_VARINT: usize = 9;

/// One frame as a relay reads it back out of the group.
#[derive(Debug, PartialEq)]
struct Seen {
	timestamp: crate::Timestamp,
	payload: Bytes,
	/// The Object ID and property block the frame kept, if it was not plain.
	fields: Option<(u64, Option<Bytes>)>,
	inflated: Option<u64>,
}

/// What one run of the ingest left behind.
#[derive(Debug, PartialEq)]
struct Ingested {
	frames: Vec<Seen>,
	/// How the stream ended: cleanly with what it said, or refused with the error.
	end: Result<String, String>,
	/// Where a lite-07 GROUP_END the group took says it ends.
	fin: Option<u64>,
}

/// How a run reads the stream: the session's settings, decoded from the input's first
/// bytes, and the stream itself.
#[derive(Clone, Copy)]
enum Session {
	Lite {
		version: lite::Version,
		/// The session negotiated the `ietf` extension and the track has a Version, so
		/// each frame follows a record.
		records: bool,
		frame_start: u64,
	},
	Ietf {
		version: ietf::Version,
	},
}

/// The track a stream's group belongs to.
fn track_info(timed: bool, compress: bool, draft: Option<ietf::Version>) -> track::Info {
	let mut info = track::Info::default();
	if timed {
		info = info.with_timescale(Timescale::MILLI);
	}
	if compress {
		info.compression = crate::track::Compression::Deflate;
	}
	info.properties = draft.map(|version| {
		std::sync::Arc::new(TrackProperties {
			version,
			values: Vec::new(),
		})
	});
	info
}

/// Decode a group stream from arbitrary bytes.
///
/// Byte 0 picks the protocol and version, byte 1 the track's settings, byte 2 the chunk
/// size of the third run, and the rest is the stream. For moq-transport the stream opens
/// with the subgroup header, which is decoded first, as the session peeks it.
pub fn ingest(data: &[u8]) -> bool {
	let [selector, settings, chunk, rest @ ..] = data else {
		return false;
	};
	let timed = settings & 0x1 != 0;
	let compress = settings & 0x2 != 0;
	let chunk = (*chunk as usize).max(1);

	let (session, info, body) = match selector % 2 {
		0 => {
			let version = super::LITE_VERSIONS[(*selector as usize / 2) % super::LITE_VERSIONS.len()];
			// The track arrives timed exactly when the wire carries its media time: only on
			// lite-07. Lite05/06 stamp every frame, but a copy drops them and stays scale-less.
			let timed = timed && version.has_group_end();
			// Only the `ietf` extension carries a Version, and only on a track that has one.
			let draft = super::LEGACY_IETF_VERSIONS
				.get(((settings >> 2) & 0x3) as usize)
				.copied()
				.filter(|_| settings & 0x10 != 0 && version.has_ietf());
			let session = Session::Lite {
				version,
				records: draft.is_some(),
				frame_start: (settings >> 5) as u64,
			};
			// Only lite-07 can mark a track compressed.
			let compress = compress && version == lite::Version::Lite07;
			(session, track_info(timed, compress, draft), rest)
		}
		_ => {
			let version = super::ietf_version(*selector / 2);
			// A moq-transport track was always published over moq-transport.
			(
				Session::Ietf { version },
				track_info(timed, compress, Some(version)),
				rest,
			)
		}
	};

	let whole = run(session, &info, body, usize::MAX);
	let bytewise = run(session, &info, body, 1);
	assert_eq!(whole, bytewise, "a byte at a time ingests differently");
	if chunk != 1 {
		let chunked = run(session, &info, body, chunk);
		assert_eq!(whole, chunked, "{chunk}-byte chunks ingest differently");
	}

	let Some(whole) = whole else {
		return false;
	};
	check(session, &info, body, &whole);
	whole.end.is_ok()
}

/// Hold one run to what the stream could have said.
fn check(session: Session, info: &track::Info, body: &[u8], ingested: &Ingested) {
	let mut ids = None;
	let mut payload = 0;
	let mut latest = None;
	for (index, frame) in ingested.frames.iter().enumerate() {
		// Regression guards on what the group keeps, which `Timestamp` and the group also
		// enforce: a timed frame's time is below 2^61 and never below the one before.
		if let Some(timestamp) = frame.timestamp.timed() {
			assert!(timestamp.value() < 1 << 61, "frame {index} at {timestamp:?}");
			assert!(
				latest.is_none_or(|latest| timestamp.value() >= latest),
				"frame {index} at {timestamp:?} rewinds past {latest:?}"
			);
			latest = Some(timestamp.value());
		}
		assert_eq!(
			frame.timestamp.scale().is_some(),
			info.timescale.is_some(),
			"frame {index} does not match its track's timeline"
		);
		assert_eq!(
			frame.inflated.is_some(),
			info.compressed(),
			"frame {index} lost its inflated size"
		);
		let id = frame.fields.as_ref().map_or(index as u64, |(id, _)| *id);
		assert!(
			ids.is_none_or(|prior| id > prior),
			"Object ID {id} does not follow {ids:?}"
		);
		ids = Some(id);
		payload += frame.payload.len();
	}

	// A group ends no earlier than its last frame.
	if let (Some(fin), Some(latest)) = (ingested.fin, latest) {
		assert!(fin >= latest, "the group ends at {fin}, before its frame at {latest}");
	}

	// Each frame has at least a one-byte size ahead of its payload.
	let frames = ingested.frames.len();
	assert!(
		payload + frames <= body.len(),
		"{frames} frames hold {payload} bytes from a {}-byte stream",
		body.len()
	);

	// On a clean end nothing was skipped: every byte is a frame, a header field, or a
	// property block. A moq-transport extension block is decoded rather than kept, so its
	// length is unknown and the bound only applies to a subgroup without them.
	let Ok(_) = &ingested.end else { return };
	let (header, extensions) = subgroup_header(session, body);
	let fields = match session {
		Session::Lite { records, .. } => {
			// Timing, inflated size, and size; a record adds its code and block length.
			let fields = 3 + 2 * records as usize;
			// The Group State, and an END_OF_GROUP record with its block length; or a
			// GROUP_END's zero length and End.
			let trailer = 3 * MAX_VARINT;
			let blocks: usize = ingested
				.frames
				.iter()
				.filter_map(|frame| frame.fields.as_ref()?.1.as_ref())
				.map(Bytes::len)
				.sum();
			Some((fields, trailer, blocks))
		}
		// The ID delta and the size, then an empty object's status. A status object that
		// ends the group, or the track, repeats them.
		Session::Ietf { .. } => (!extensions).then_some((3, 3 * MAX_VARINT, 0)),
	};
	if let Some((fields, trailer, blocks)) = fields {
		let most = header + payload + blocks + frames * fields * MAX_VARINT + trailer;
		assert!(
			body.len() <= most,
			"{frames} frames of {payload} bytes account for at most {most} of a {}-byte stream",
			body.len()
		);
	}
}

/// The subgroup header's length, which a moq-transport run decodes before its objects,
/// and whether its objects carry extension blocks.
fn subgroup_header(session: Session, body: &[u8]) -> (usize, bool) {
	match session {
		Session::Lite { .. } => (0, false),
		Session::Ietf { version } => ietf::GroupHeader::decode_slice(body, version)
			.map_or((0, false), |(header, used)| (used, header.flags.has_extensions)),
	}
}

/// Run the ingest over `body`, delivered `chunk` bytes at a time, and read back the group.
///
/// `None` when the stream does not open a group at all.
fn run(session: Session, info: &track::Info, body: &[u8], chunk: usize) -> Option<Ingested> {
	let mut broadcast = broadcast::Info::new();
	// Unbounded, so eviction never aborts a group mid-frame.
	broadcast.pool = cache::Pool::unbounded();
	let broadcast = broadcast.produce();
	let track = broadcast.received_track("ingest", info.clone())?;

	let (end, fin, group): (_, Option<u64>, _) = match session {
		Session::Lite {
			version,
			records,
			frame_start,
		} => {
			let mut reader = reader(Bytes::copy_from_slice(body), chunk, version);
			let producer = track.append_next().ok()?;
			let clock = lite::Clock::new(version, producer.start, frame_start);
			let consumer = producer.consume();
			let mut viewer = stored(producer.consume(), info.compressed());
			let mut group = crate::recv::Group::new(producer);
			let framing = lite::Framing::new(info, version);
			let mut ingest = lite::FrameIngest::new(framing, records, frame_start, clock);
			let end = drive(body.len(), |waiter| {
				let res = ingest.poll(&mut reader, &mut group, waiter);
				keep_up(&mut viewer);
				res
			});
			let fin = end.as_ref().ok().copied().flatten();
			let end = end.map(|end| end.map_or_else(|| "fin".to_string(), |end| format!("end {end}")));
			(end, fin, (group, consumer))
		}
		Session::Ietf { version } => {
			let (header, used) = ietf::GroupHeader::decode_slice(body, version).ok()?;
			let mut reader = reader(Bytes::copy_from_slice(&body[used..]), chunk, version);
			let producer = track.create_empty(group::Info { start: header.group_id }).ok()?;
			producer
				.set_wire(group::Wire {
					sparse: false,
					first_object: header.flags.first_object,
					first_id: 0,
					extensions: header.flags.has_extensions,
					has_end: header.flags.has_end,
					hole: None,
					last: None,
				})
				.ok()?;
			let consumer = producer.consume();
			let mut viewer = stored(producer.consume(), info.compressed());
			let mut group = crate::recv::Group::new(producer);
			let mut ingest = ietf::GroupIngest::new(version, &header, info.timescale);
			let end = drive(body.len(), |waiter| {
				let res = ingest.poll(&mut reader, &mut group, waiter);
				keep_up(&mut viewer);
				res
			});
			(end.map(|ended| format!("{ended:?}")), None, (group, consumer))
		}
	};

	let (group, consumer) = group;
	// Settle the group as the session does, so the reader below never waits. A GROUP_END
	// the group refuses, such as one before a frame it holds, fails the stream there too.
	let end = match end {
		Ok(said) => group.end(fin).map(|()| said),
		Err(err) => {
			let _ = group.abort(err.clone());
			Err(err)
		}
	};

	let fin = fin.filter(|_| end.is_ok());
	Some(Ingested {
		frames: read(consumer, info.compressed()),
		end: end.map_err(|err| err.to_string()),
		fin,
	})
}

type Stream<V> = coding::Reader<crate::transport::poll::Buffered<Chunks>, V>;

fn reader<V: coding::StreamCodes>(payload: Bytes, chunk: usize, version: V) -> Stream<V> {
	let stream = Chunks {
		payload,
		chunk,
		ready: true,
	};
	coding::Reader::new(crate::transport::poll::Buffered::new(stream), version)
}

/// Poll the ingest until it settles.
///
/// The stream hands over a chunk every other poll and the ingest yields every few frames,
/// so a stream of `len` bytes settles within a few polls per byte, given a reader that
/// keeps up (see [`keep_up`]). One that does not is waiting on something other than the
/// stream, which a peer could hold forever.
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
fn drive<T>(
	len: usize,
	mut poll: impl FnMut(&kio::Waiter) -> std::task::Poll<Result<T, crate::Error>>,
) -> Result<T, crate::Error> {
	let waiter = &kio::Waiter::noop();
	for _ in 0..4 * len + 64 {
		if let std::task::Poll::Ready(res) = poll(waiter) {
			return res;
		}
	}
	panic!("the ingest stalled on a complete {len}-byte stream");
}

/// Read a group's frames in their stored form, compressed on a compressed track.
fn stored(consumer: group::Consumer, compress: bool) -> group::Consumer {
	match compress {
		true => consumer.compressed(),
		false => consumer,
	}
}

/// Take every frame that is ready, as a subscriber keeping up would, so the ingest's pace
/// gate opens instead of waiting on a reader that never comes.
///
/// It records nothing: frames it took before an abort stay taken, while a later reader
/// sees only the abort, so what it saw depends on where the stream split.
fn keep_up(viewer: &mut group::Consumer) {
	let waiter = &kio::Waiter::noop();
	while let std::task::Poll::Ready(Ok(Some(_))) = viewer.poll_read_object(waiter) {}
}

/// Read every frame the group holds, in its stored form.
fn read(consumer: group::Consumer, compress: bool) -> Vec<Seen> {
	let mut consumer = stored(consumer, compress);
	let waiter = &kio::Waiter::noop();
	let mut frames = Vec::new();
	while let std::task::Poll::Ready(Ok(Some(object))) = consumer.poll_read_object(waiter) {
		let fields = object.fields.as_deref().map(|Fields { id, properties }| {
			let block = properties.block.as_ref().map(|block| block.bytes.clone());
			(*id, block)
		});
		frames.push(Seen {
			timestamp: object.frame.timestamp,
			payload: object.frame.payload.contiguous(0),
			fields,
			inflated: object.inflated,
		});
	}
	frames
}

/// The streams the seeds open with: one group per protocol, built from our own framing.
pub(super) fn seeds() -> Vec<super::Seed> {
	let mut seeds = Vec::new();
	let mut push = |data: Vec<u8>| {
		seeds.push(super::Seed {
			target: "ingest",
			kind: 0,
			data,
		})
	};

	// moq-lite: three plain frames, at every version, timed and untimed. Before lite-07 the
	// timing prefix is a zigzag delta, so 0x02 steps the clock forward by one; lite-07's is
	// unsigned, and its frame 0, at the group's start, and an untimed frame carry none.
	// Lite-07 also ends the group whole with a GROUP_END.
	for (index, version) in super::LITE_VERSIONS.iter().enumerate() {
		for timed in [false, true] {
			let mut data = vec![(index * 2) as u8, timed as u8, 3];
			let framing = lite::Framing::new(&track_info(timed, false, None), *version);
			let timing = framing.stamped();
			// Lite-07 leads with the size plus one; earlier versions end the header with it.
			let length_first = version.has_length_first();
			for (n, payload) in [&b"abc"[..], b"", b"defgh"].into_iter().enumerate() {
				if length_first {
					data.push(payload.len() as u8 + 1);
				}
				match (timing, length_first, n) {
					(false, _, _) | (true, true, 0) => {}
					(true, true, _) => data.push(1),
					(true, false, 0) => data.push(0),
					(true, false, _) => data.push(if timed { 2 } else { 0 }),
				}
				if !length_first {
					data.push(payload.len() as u8);
				}
				data.extend_from_slice(payload);
			}
			if version.has_group_end() {
				// A zero length, then the End, one past the highest frame (or the start, untimed).
				let mut whole = data.clone();
				whole.extend_from_slice(&[0, 1]);
				push(whole);
			}
			push(data);
		}
	}

	// moq-lite-07 with the `ietf` extension, on a track a draft-18 publisher made: a plain
	// Group State, then records.
	let lite07 = super::LITE_VERSIONS.len() - 1;
	let mut data = vec![(lite07 * 2) as u8, 0x10, 2, 0];
	for payload in [&b"ab"[..], b"c"] {
		// Object 0 is the first record's absolute ID, then each next one is a zero delta,
		// and neither has a property block. The frame's size follows, plus one, and no
		// timestamp, since the track is untimed.
		data.extend_from_slice(&[0, 0, payload.len() as u8 + 1]);
		data.extend_from_slice(payload);
	}
	push(data);

	// moq-transport: a subgroup header, then objects, each ID delta, size, payload.
	for (selector, version) in super::ietf_versions() {
		let Some(encoded) = subgroup(version, false) else {
			continue;
		};
		let mut data = vec![selector * 2 + 1, 0, 3];
		data.extend_from_slice(&encoded);
		// Object 0, then a zero delta to object 1.
		for payload in [&b"abc"[..], b"de"] {
			data.extend_from_slice(&[0, payload.len() as u8]);
			data.extend_from_slice(payload);
		}
		// An empty object with status 0, a plain zero-length frame.
		data.extend_from_slice(&[0, 0, 0]);
		push(data);
	}

	seeds
}

/// Streams that declare a size at or one past a cap, ahead of far fewer bytes, so the
/// fuzzer starts beside each rejection path instead of searching for its bound: a
/// frame's size, a moq-lite record's property block, and a moq-transport object's
/// extension block.
pub(super) fn limit_seeds() -> Vec<super::Seed> {
	let mut seeds = Vec::new();
	let mut push = |data: Vec<u8>| {
		seeds.push(super::Seed {
			target: "ingest",
			kind: 0,
			data,
		})
	};

	for (selector, version) in super::ietf_versions() {
		let Some(encoded) = subgroup(version, false) else {
			continue;
		};
		let varint = |value: u64| {
			let mut out = Vec::new();
			coding::Encoder::new(&mut out, version.into()).varint(value).unwrap();
			out
		};
		for size in super::limits(&[crate::frame::MAX_FRAME_BYTES]) {
			let mut data = vec![selector * 2 + 1, 0, 3];
			data.extend_from_slice(&encoded);
			data.push(0);
			data.extend(varint(size));
			data.extend_from_slice(&[0; 4]);
			push(data);
		}
		let Some(encoded) = subgroup(version, true) else {
			continue;
		};
		for size in super::limits(&[ietf::MAX_OBJECT_EXTENSIONS as u64]) {
			let mut data = vec![selector * 2 + 1, 0, 3];
			data.extend_from_slice(&encoded);
			data.push(0);
			data.extend(varint(size));
			data.extend_from_slice(&[0; 4]);
			push(data);
		}
	}

	let lite07 = super::LITE_VERSIONS.len() - 1;
	// The caps on moq-lite-07: a frame's size, and a record's property block.
	let varint = |value: u64| {
		let mut out = Vec::new();
		coding::Encoder::new(&mut out, lite::Version::Lite07.into())
			.varint(value)
			.unwrap();
		out
	};
	for size in super::limits(&[crate::frame::MAX_FRAME_BYTES]) {
		let mut data = vec![(lite07 * 2) as u8, 0, 3];
		data.extend(varint(size + 1));
		data.extend_from_slice(&[0; 4]);
		push(data);
	}
	for size in super::limits(&[lite::ietf::MAX_PROPERTIES as u64]) {
		let mut data = vec![(lite07 * 2) as u8, 0x10, 3, 0, 0];
		data.extend(varint(size));
		data.extend_from_slice(&[0; 4]);
		push(data);
	}

	seeds
}

/// Group 0's subgroup header, with or without object extensions.
fn subgroup(version: ietf::Version, has_extensions: bool) -> Option<Vec<u8>> {
	let header = ietf::GroupHeader {
		track_alias: 1,
		group_id: 0,
		sub_group_id: 0,
		publisher_priority: 0,
		flags: ietf::GroupFlags {
			has_extensions,
			..Default::default()
		},
	};
	coding::Encode::encode_bytes(&header, version).ok().map(Vec::from)
}
