//! Helpers shared by the `import` tests here and the private ones in `src/container/fmp4/import_test.rs`.

use futures_util::FutureExt;
use mp4_atom::{Decode, Encode};

/// A drift budget no test timeline comes close to, so every group is read.
///
/// The media track's full max age, so a reader started after publishing can
/// still read every fresh group. These tests write every group up front, which the
/// default [`std::time::Duration::ZERO`](std::time::Duration::ZERO) budget collapses to the live
/// edge: completeness has to be asked for.
pub(crate) const RECORDING_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(30);

/// A replay window with that budget, for a test asserting every group is delivered.
pub(crate) fn replay() -> moq_net::track::Subscription {
	super::media::within(RECORDING_MAX_DELAY)
}

/// A group `start` on a track counting in `timescale`, in microseconds.
pub(crate) fn micros(start: u64, timescale: Option<moq_net::Timescale>) -> u64 {
	let timescale = timescale.expect("a timed track");
	moq_net::Timestamp::new(start, timescale).unwrap().as_micros().unwrap() as u64
}

pub(crate) fn run_fmp4(data: &[u8]) -> moq_mux::catalog::hang::Catalog {
	run_fmp4_with(data, false)
}

pub(crate) fn run_fmp4_with(data: &[u8], passthrough: bool) -> moq_mux::catalog::hang::Catalog {
	let _clock = super::mock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

	let mut fmp4 = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(passthrough);

	let buf = bytes::BytesMut::from(data);
	// Ignore errors from incomplete/malformed trailing fragments in test files.
	let _ = fmp4.decode(&buf);

	catalog.snapshot()
}

pub(crate) fn decode_init(init: &[u8]) -> (mp4_atom::Ftyp, mp4_atom::Moov) {
	let mut cursor = std::io::Cursor::new(init);
	let ftyp = mp4_atom::Ftyp::decode(&mut cursor).expect("invalid ftyp");
	let moov = mp4_atom::Moov::decode(&mut cursor).expect("invalid moov");
	(ftyp, moov)
}

pub(crate) fn video_config(codec: mp4_atom::Codec) -> ::hang::catalog::VideoConfig {
	video_config_result(codec).unwrap()
}

pub(crate) fn video_config_result(codec: mp4_atom::Codec) -> moq_mux::Result<::hang::catalog::VideoConfig> {
	let _clock = super::mock();
	let (ftyp, mut moov) = decode_init(include_bytes!("../../src/container/fmp4/test_data/bbb.mp4"));
	let trak = moov
		.trak
		.iter_mut()
		.find(|trak| matches!(trak.mdia.minf.stbl.stsd.codecs.first(), Some(mp4_atom::Codec::Avc1(_))))
		.unwrap();
	trak.mdia.minf.stbl.stsd.codecs = vec![codec];
	let mut init = Vec::new();
	ftyp.encode(&mut init).unwrap();
	moov.encode(&mut init).unwrap();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut import = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve());
	import.decode(&init)?;
	let _finished = import.finish()?;
	Ok(catalog.snapshot().video.renditions.values().next().unwrap().clone())
}

/// The init and complete fragments before a moof with no matching mdat.
pub(crate) const BBB_COMPLETE: &[u8] = include_bytes!("../../src/container/fmp4/test_data/bbb.mp4")
	.split_at(2035)
	.0;

/// Every sample the broadcast published, per role (video, audio), as a consumer reads it back.
pub(crate) async fn published(
	consumer: &moq_net::broadcast::Consumer,
	catalog: &moq_mux::catalog::Producer,
) -> [Vec<(u128, bool, bytes::Bytes)>; 2] {
	let snapshot = catalog.snapshot();
	let video = snapshot.video.renditions.iter().next().unwrap();
	let audio = snapshot.audio.renditions.iter().next().unwrap();
	let containers = [
		(video.0, moq_mux::catalog::hang::Wire::try_from(video.1).unwrap()),
		(audio.0, moq_mux::catalog::hang::Wire::try_from(audio.1).unwrap()),
	];

	let mut out = [Vec::new(), Vec::new()];
	for ((name, container), samples) in containers.into_iter().zip(&mut out) {
		let track = consumer.track(name).unwrap().subscribe(replay()).await.unwrap();
		let mut reader = moq_mux::container::Consumer::new(track, container);
		while let Some(frame) = super::ReadFrame::read_frame(&mut reader).await.unwrap() {
			samples.push((frame.timestamp.as_micros().unwrap(), frame.keyframe, frame.payload));
		}
	}
	out
}

pub(crate) fn bbb_init_with_edits(track_id: u32, entries: Vec<mp4_atom::ElstEntry>) -> Vec<u8> {
	let (init, _, _) = bbb_init();
	let (ftyp, mut moov) = decode_init(&init);
	let trak = moov
		.trak
		.iter_mut()
		.find(|trak| trak.tkhd.track_id == track_id)
		.unwrap();
	trak.edts = Some(mp4_atom::Edts {
		elst: Some(mp4_atom::Elst { entries }),
	});
	let mut data = Vec::new();
	ftyp.encode(&mut data).unwrap();
	moov.encode(&mut data).unwrap();
	data
}

/// An edit starting the media at `media_time`.
pub(crate) fn media_edit(media_time: u64) -> mp4_atom::ElstEntry {
	mp4_atom::ElstEntry {
		segment_duration: 0,
		media_time: Some(media_time),
		media_rate: mp4_atom::FixedPoint::from(1),
	}
}

/// One video fragment decoding from `dts`, a sample per `(cts, flags, byte)` lasting `tick`.
pub(crate) fn video_fragment(track_id: u32, dts: u64, tick: u64, entries: &[(u64, u32, u8)]) -> Vec<u8> {
	track_moof(track_id, tick, &[(dts, entries)])
}

/// A run decoding from its `dts`, a sample per `(cts, flags, byte)`.
pub(crate) type TrackRun<'a> = (u64, &'a [(u64, u32, u8)]);

/// One moof of a traf per run on `track_id`, each sample lasting `tick`, and their samples back to
/// back in one mdat.
pub(crate) fn track_moof(track_id: u32, tick: u64, trafs: &[TrackRun]) -> Vec<u8> {
	let mut moof = mp4_atom::Moof {
		mfhd: mp4_atom::Mfhd { sequence_number: 1 },
		traf: trafs
			.iter()
			.map(|&(dts, entries)| mp4_atom::Traf {
				tfhd: mp4_atom::Tfhd {
					track_id,
					..Default::default()
				},
				tfdt: Some(mp4_atom::Tfdt {
					base_media_decode_time: dts,
				}),
				trun: vec![mp4_atom::Trun {
					data_offset: None,
					samples: entries
						.iter()
						.map(|&(cts, flags, _)| mp4_atom::TrunEntry {
							duration: Some(tick as u32),
							size: Some(2),
							flags: Some(flags),
							cts: Some(cts as i64),
						})
						.collect::<Vec<_>>()
						.into(),
				}],
				..Default::default()
			})
			.collect(),
	};
	// A traf after the first starts at its own offset, counted from the moof's first byte.
	if trafs.len() > 1 {
		for traf in &mut moof.traf {
			traf.trun[0].data_offset = Some(0);
		}
		let mut measured = Vec::new();
		moof.encode(&mut measured).unwrap();
		// The mdat's header is 8 bytes, and every sample 2.
		let mut offset = measured.len() + 8;
		for (traf, (_, entries)) in moof.traf.iter_mut().zip(trafs) {
			traf.trun[0].data_offset = Some(offset as i32);
			offset += 2 * entries.len();
		}
	}
	let mut fragment = Vec::new();
	moof.encode(&mut fragment).unwrap();
	mp4_atom::Mdat {
		data: trafs
			.iter()
			.flat_map(|(_, entries)| entries.iter().flat_map(|&(_, _, byte)| [byte; 2]))
			.collect(),
	}
	.encode(&mut fragment)
	.unwrap();
	fragment
}

/// The start of every group a finished track published, in microseconds.
pub(crate) async fn starts(consumer: &moq_net::broadcast::Consumer, track: &str) -> Vec<u64> {
	let replay = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
		moq_net::track::Start::Live {
			min: None,
			max: Some(std::time::Duration::from_secs(3600)),
		},
	)]);
	let mut track = consumer
		.track(track)
		.unwrap()
		.subscribe(replay)
		.await
		.unwrap()
		.ordered();
	let timescale = track.info().timescale;
	let mut starts = Vec::new();
	while let Some(group) = track.next_group().await.unwrap() {
		starts.push(micros(group.start, timescale));
	}
	starts
}

// ---- Sample-duration handling in decode() ----

pub(crate) fn scale() -> moq_net::Timescale {
	moq_net::Timescale::new(1_000_000).unwrap()
}

pub(crate) fn sample(timestamp_us: u64, keyframe: bool, duration_us: Option<u64>) -> moq_mux::container::Frame {
	{
		let mut value = moq_mux::container::Frame::new(
			moq_net::Timestamp::from_micros(timestamp_us).unwrap(),
			bytes::Bytes::from_static(&[0xDE, 0xAD]),
		);
		value.keyframe = keyframe;
		value.duration = duration_us.map(|d| moq_net::Timestamp::from_micros(d).unwrap());
		value
	}
}

/// An init segment (ftyp + moov) holding a single audio trak with track ID 1.
pub(crate) fn audio_init(trak: mp4_atom::Trak) -> Vec<u8> {
	let moov = mp4_atom::Moov {
		mvhd: mp4_atom::Mvhd {
			timescale: 1000,
			..Default::default()
		},
		trak: vec![trak],
		mvex: Some(mp4_atom::Mvex {
			mehd: None,
			trex: vec![mp4_atom::Trex {
				track_id: 1,
				default_sample_description_index: 1,
				..Default::default()
			}],
		}),
		..Default::default()
	};
	let ftyp = mp4_atom::Ftyp {
		major_brand: b"isom".into(),
		minor_version: 0x200,
		compatible_brands: vec![b"isom".into(), b"iso6".into()],
	};

	let mut data = Vec::new();
	ftyp.encode(&mut data).unwrap();
	moov.encode(&mut data).unwrap();
	data
}

// ---- Segment-driven grouping ----

/// bbb.mp4's init (ftyp + moov), plus the (track_id, timescale) of its video and audio traks.
/// Reused to synthesize a segmented source against a real, valid moov.
pub(crate) fn bbb_init() -> (bytes::BytesMut, (u32, moq_net::Timescale), (u32, moq_net::Timescale)) {
	let data = include_bytes!("../../src/container/fmp4/test_data/bbb.mp4");
	let mut cursor = std::io::Cursor::new(&data[..]);
	mp4_atom::Ftyp::decode(&mut cursor).unwrap();
	let moov = mp4_atom::Moov::decode(&mut cursor).unwrap();
	let init = bytes::BytesMut::from(&data[..cursor.position() as usize]);

	let mut video = None;
	let mut audio = None;
	for trak in &moov.trak {
		let id = trak.tkhd.track_id;
		let scale = moq_net::Timescale::new(trak.mdia.mdhd.timescale as u64).unwrap();
		match trak.mdia.hdlr.handler.as_ref() {
			b"vide" => video = Some((id, scale)),
			b"soun" => audio = Some((id, scale)),
			_ => {}
		}
	}
	(init, video.expect("video trak"), audio.expect("audio trak"))
}

/// A `styp`, marking the start of a CMAF segment on disk.
pub(crate) fn styp() -> Vec<u8> {
	let mut buf = Vec::new();
	mp4_atom::Styp {
		major_brand: mp4_atom::FourCC::new(b"msdh"),
		minor_version: 0,
		compatible_brands: vec![mp4_atom::FourCC::new(b"msdh")],
	}
	.encode(&mut buf)
	.unwrap();
	buf
}

/// Drain a track, returning how many frames each group carried.
pub(crate) fn drain_group_frames(consumer: &mut moq_net::track::Subscriber) -> Vec<usize> {
	let mut groups = Vec::new();
	while let Some(mut group) = consumer.recv_group().now_or_never().and_then(|r| r.ok().flatten()) {
		let mut frames = 0;
		while group
			.next_frame()
			.now_or_never()
			.and_then(|r| r.ok().flatten())
			.is_some()
		{
			frames += 1;
		}
		groups.push(frames);
	}
	groups
}

/// One audio fragment for bbb's track 2, carrying a single sample at the track's 44100 timescale.
///
/// `trun.data_offset` is left unset so the samples start at the front of the mdat, which is all
/// the importer needs to slice them back out.
pub(crate) fn audio_fragment(base_media_decode_time: u64, duration: u32, size: u32) -> Vec<u8> {
	let moof = mp4_atom::Moof {
		mfhd: mp4_atom::Mfhd { sequence_number: 0 },
		traf: vec![mp4_atom::Traf {
			tfhd: mp4_atom::Tfhd {
				track_id: 2,
				default_sample_duration: Some(duration),
				default_sample_size: Some(size),
				..Default::default()
			},
			tfdt: Some(mp4_atom::Tfdt { base_media_decode_time }),
			trun: vec![mp4_atom::Trun {
				data_offset: None,
				samples: vec![mp4_atom::TrunEntry::default()].into(),
			}],
			..Default::default()
		}],
	};

	let mut buf = Vec::new();
	moof.encode(&mut buf).unwrap();
	mp4_atom::Mdat {
		data: vec![0xAA; size as usize],
	}
	.encode(&mut buf)
	.unwrap();
	buf
}

pub(crate) fn webvtt_init(header: &str) -> Vec<u8> {
	let (_, moov) = decode_init(include_bytes!("../../src/container/fmp4/test_data/bbb.mp4"));
	let mut trak = moov.trak[0].clone();
	trak.tkhd.track_id = 1;
	trak.mdia.mdhd.timescale = 1000;
	trak.mdia.mdhd.language = "eng".into();
	trak.mdia.hdlr.handler = b"text".into();
	trak.mdia.hdlr.name = "English captions".into();
	trak.mdia.minf.stbl.stsd.codecs = vec![mp4_atom::Codec::Wvtt(mp4_atom::Wvtt {
		plaintext: mp4_atom::PlainText {
			data_reference_index: 1,
		},
		config: mp4_atom::VttC { config: header.into() },
		label: Some(mp4_atom::Vlab {
			source_label: "urn:example:source".into(),
		}),
		btrt: None,
	})];
	audio_init(trak)
}

/// One fragment carrying `samples` back to back, each lasting `duration` ms from `decode_time`.
pub(crate) fn webvtt_fragment(decode_time: u64, samples: &[Vec<u8>], duration: u32) -> Vec<u8> {
	let moof = mp4_atom::Moof {
		mfhd: mp4_atom::Mfhd { sequence_number: 1 },
		traf: vec![mp4_atom::Traf {
			tfhd: mp4_atom::Tfhd {
				track_id: 1,
				default_sample_duration: Some(duration),
				..Default::default()
			},
			tfdt: Some(mp4_atom::Tfdt {
				base_media_decode_time: decode_time,
			}),
			trun: vec![mp4_atom::Trun {
				data_offset: None,
				samples: samples
					.iter()
					.map(|sample| mp4_atom::TrunEntry {
						size: Some(sample.len() as u32),
						..Default::default()
					})
					.collect::<Vec<_>>()
					.into(),
			}],
			..Default::default()
		}],
	};
	let mut output = Vec::new();
	moof.encode(&mut output).unwrap();
	mp4_atom::Mdat { data: samples.concat() }.encode(&mut output).unwrap();
	output
}

pub(crate) fn subtitle_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
	let mut bytes = Vec::new();
	bytes.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
	bytes.extend_from_slice(kind);
	bytes.extend_from_slice(payload);
	bytes
}

/// An `stpp` init segment. mp4-atom cannot encode an `stpp` entry, so encode a `metx` entry, whose
/// strings line up with `stpp`'s namespace, schema location and auxiliary MIME types, and rename it.
pub(crate) fn ttml_init(namespace: &str, mime: &str, timescale: u32) -> Vec<u8> {
	let (_, moov) = decode_init(&webvtt_init("WEBVTT"));
	let mut trak = moov.trak[0].clone();
	trak.mdia.hdlr.handler = b"subt".into();
	trak.mdia.mdhd.timescale = timescale;
	trak.mdia.minf.stbl.stsd.codecs = vec![mp4_atom::Codec::Metx(mp4_atom::Metx {
		metadata: mp4_atom::MetaData {
			data_reference_index: 1,
		},
		content_encoding: namespace.into(),
		namespace: String::new(),
		schema_location: mime.into(),
		btrt: None,
	})];
	let mut init = audio_init(trak);
	let at = init.windows(4).position(|kind| kind == b"metx").unwrap();
	init[at..at + 4].copy_from_slice(b"stpp");
	init
}

pub(crate) const TTML: &str = r#"<tt xmlns="http://www.w3.org/ns/ttml" xml:lang="en"><body><div begin="00:01:41"><p begin="0.5s" end="2s">Hello</p></div></body></tt>"#;

/// ffmpeg's document for a fragment that passes no subtitle time, plus an empty timed `div`.
pub(crate) fn empty() -> Vec<u8> {
	br#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div>
	</div><div begin="0s" end="1s"/></body></tt>"#
		.to_vec()
}
