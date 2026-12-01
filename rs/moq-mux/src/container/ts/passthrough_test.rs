//! Tests for [`Passthrough`](super::Passthrough).
//!
//! The Kyrion captures are a hardware encoder's broadcast output: a dedicated PCR PID (33) beside
//! the PMT (32) and video (256), so they exercise clock discovery on real bytes. Everything the
//! captures don't carry (scrambling, several programs, a wrap, a flagged jump, oversized groups)
//! is built by [`Mux`].

use std::time::Duration;

use bytes::Bytes;

use super::fixture::{ACCESS, Flags, MS, Mux, WRAP, paced, program};
use super::passthrough::{GROUP_BYTES_MAX, GROUP_OBJECTS_MAX, Passthrough};
use super::{Ext, PassthroughTrack};

/// A delay budget no test timeline comes close to, so the reader sees every group.
const RECORDING_MAX_DELAY: Duration = Duration::from_secs(30);

const KYRION: &[u8] = include_bytes!("test_data/kyrion_mpeg2av_ac3.ts");
const KYRION_H264: &[u8] = include_bytes!("test_data/scte35/kyrion_dirtystart.ts");

/// One object as a subscriber reads it.
#[derive(Clone, Debug, PartialEq)]
struct Object {
	group: u64,
	micros: u64,
	payload: Bytes,
}

struct Imported {
	catalog: hang::catalog::Catalog<Ext>,
	objects: Vec<Object>,
	/// The start of each break marker: a group of one object with no bytes.
	markers: Vec<u64>,
	/// The runs between consecutive groups that the publisher did not declare skipped, where a
	/// reader can't tell that no group lies.
	holes: Vec<std::ops::Range<u64>>,
}

impl Imported {
	/// Every object's packets, concatenated in order.
	fn bytes(&self) -> Vec<u8> {
		let mut bytes = Vec::new();
		for object in &self.objects {
			bytes.extend_from_slice(&object.payload);
		}
		bytes
	}

	fn section(&self) -> &PassthroughTrack {
		self.catalog
			.ext
			.mpegts
			.passthrough
			.as_ref()
			.expect("a passthrough track")
	}

	/// Each group's objects.
	fn groups(&self) -> Vec<Vec<&Object>> {
		let mut groups: Vec<Vec<&Object>> = Vec::new();
		for object in &self.objects {
			match groups.last_mut() {
				Some(group) if group[0].group == object.group => group.push(object),
				_ => groups.push(vec![object]),
			}
		}
		groups
	}
}

/// A catalog carrying the `mpegts` section a passthrough lists its track in.
fn config() -> crate::catalog::Config<Ext> {
	crate::catalog::Config::default().with_catalog(hang::catalog::Catalog::<Ext>::default())
}

/// Import `data` in chunks of `chunk` bytes and read back every object.
async fn import(data: &[u8], chunk: usize, pcr_pid: Option<u16>) -> crate::Result<Imported> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, config())?;
	import_onto(broadcast, catalog, data, chunk, pcr_pid).await
}

/// [`import`] onto an existing `catalog` of `broadcast`.
async fn import_onto(
	broadcast: moq_net::broadcast::Producer,
	catalog: crate::catalog::Producer<Ext>,
	data: &[u8],
	chunk: usize,
	pcr_pid: Option<u16>,
) -> crate::Result<Imported> {
	let consumer = broadcast.consume();
	let mut passthrough = Passthrough::new(broadcast.clone(), catalog.reserve())?;
	if let Some(pid) = pcr_pid {
		passthrough = passthrough.with_pcr_pid(pid);
	}
	let name = passthrough.track().to_string();
	for chunk in data.chunks(chunk) {
		passthrough.decode(chunk)?;
	}
	let _finished = passthrough.finish()?;

	let mut track = consumer
		.track(&name)?
		.subscribe(
			moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: Some(RECORDING_MAX_DELAY),
					max: Some(RECORDING_MAX_DELAY),
				},
			)]),
		)
		.await?
		.ordered();
	let mut objects = Vec::new();
	let mut markers = Vec::new();
	let mut starts = Vec::new();
	while let Some(mut group) = kio::clock::timeout(Duration::from_secs(1), track.next_group())
		.await
		.expect("the track stalled")?
	{
		starts.push(group.start);
		while let Some(frame) = group.read_frame().await? {
			if frame.payload.is_empty() {
				markers.push(group.start);
				continue;
			}
			let frame = hang::container::Frame::decode(frame.payload)?;
			objects.push(Object {
				group: group.start,
				micros: frame.timestamp.as_micros().unwrap() as u64,
				payload: frame.payload,
			});
		}
	}
	starts.sort_unstable();
	let holes = starts
		.windows(2)
		.map(|pair| pair[0] + 1..pair[1])
		.filter(|run| !track.is_skipped(run.clone()))
		.collect();
	Ok(Imported {
		catalog: catalog.snapshot(),
		objects,
		markers,
		holes,
	})
}

/// What a packet's header and adaptation field say.
#[derive(Debug, Default)]
struct Header {
	pid: u16,
	pcr: Option<u64>,
	random_access: bool,
	discontinuity: bool,
}

fn header(pkt: &[u8]) -> Header {
	let pid = u16::from_be_bytes([pkt[1] & 0x1f, pkt[2]]);
	let mut header = Header {
		pid,
		..Default::default()
	};
	if pkt[3] & 0x20 != 0 && pkt[4] > 0 {
		let flags = pkt[5];
		header.discontinuity = flags & 0x80 != 0;
		header.random_access = flags & 0x40 != 0;
		if flags & 0x10 != 0 && pkt[4] >= 7 {
			let base = (u64::from(pkt[6]) << 25)
				| (u64::from(pkt[7]) << 17)
				| (u64::from(pkt[8]) << 9)
				| (u64::from(pkt[9]) << 1)
				| (u64::from(pkt[10]) >> 7);
			header.pcr = Some(base * 300 + ((u64::from(pkt[10] & 1) << 8) | u64::from(pkt[11])));
		}
	}
	header
}

/// Where in `data` the packet starting the first object sits, checking every packet from there on
/// arrived verbatim.
fn assert_suffix(data: &[u8], imported: &Imported) -> usize {
	let bytes = imported.bytes();
	assert!(!bytes.is_empty(), "nothing was published");
	assert_eq!(bytes.len() % 188, 0, "objects are whole packets");
	let start = data.len() - bytes.len();
	assert_eq!(start % 188, 0, "the first object starts on the packet grid");
	assert!(
		data[start..] == bytes[..],
		"the output is the input from the first group on"
	);
	start
}

#[tokio::test(start_paused = true)]
async fn a_broadcast_capture_is_byte_identical_from_the_first_group() {
	for data in [KYRION, KYRION_H264] {
		let imported = import(data, data.len(), None).await.unwrap();
		let start = assert_suffix(data, &imported);

		// Groups start at the video PID's random access points, not on the dedicated clock PID.
		let groups = imported.groups();
		assert!(groups.len() >= 2, "{} groups", groups.len());
		let mut at = start;
		for group in &groups {
			let first = header(&group[0].payload);
			assert_eq!(first.pid, 256, "a group starts on the video PID");
			assert!(first.random_access, "a group starts at a random access point");
			for object in &group[1..] {
				let first = header(&object.payload);
				assert_eq!(first.pid, 33, "an object inside a group starts at a PCR packet");
				assert!(first.pcr.is_some());
			}
			at += group.iter().map(|object| object.payload.len()).sum::<usize>();
		}
		assert_eq!(at, data.len());
		assert!(
			imported.section().random_access,
			"every group starts at a random access point"
		);
		assert!(imported.section().track.ends_with(".m2ts"));
		assert!(imported.catalog.video.renditions.is_empty(), "nothing is demultiplexed");

		// The bytes before the first group are the ones dropped, and the first group is the first
		// random access point once a PCR has been seen and a PMT has followed a PAT. Both captures
		// open on a PMT the importer cannot place yet, so it waits for the next.
		let packets: Vec<(usize, Header, bool)> = (0..data.len() / 188)
			.map(|i| (i, header(&data[i * 188..]), data[i * 188 + 1] & 0x40 != 0))
			.collect();
		let pat = packets.iter().find(|(_, h, pusi)| h.pid == 0 && *pusi).unwrap().0;
		let pmt = packets[pat..]
			.iter()
			.find(|(_, h, pusi)| h.pid == 32 && *pusi)
			.unwrap()
			.0;
		let pcr = packets
			.iter()
			.find(|(_, h, _)| h.pid == 33 && h.pcr.is_some())
			.unwrap()
			.0;
		let first_rai = packets[pmt.max(pcr)..]
			.iter()
			.find(|(_, h, _)| h.pid == 256 && h.random_access)
			.unwrap()
			.0;
		assert_eq!(start, first_rai * 188);
	}
}

#[tokio::test(start_paused = true)]
async fn an_object_at_a_pcr_is_stamped_just_before_it() {
	let imported = import(KYRION, KYRION.len(), None).await.unwrap();
	let mut previous = 0;
	for object in &imported.objects {
		assert!(object.micros >= previous, "timestamps rise through one timebase");
		previous = object.micros;
		if let Some(pcr) = header(&object.payload).pcr {
			let pcr = pcr / 27;
			// Ten bytes before the PCR's own byte: microseconds at broadcast rates.
			assert!(
				object.micros <= pcr && pcr - object.micros < 100,
				"{} vs {pcr}",
				object.micros
			);
		}
	}
}

#[tokio::test(start_paused = true)]
async fn objects_do_not_depend_on_how_the_input_is_chunked() {
	let whole = import(KYRION_H264, KYRION_H264.len(), None).await.unwrap();
	for chunk in [7, 188, 1316, 65_536] {
		let chunked = import(KYRION_H264, chunk, None).await.unwrap();
		assert_eq!(chunked.objects, whole.objects, "chunks of {chunk}");
		assert_eq!(chunked.catalog.ext, whole.catalog.ext, "chunks of {chunk}");
	}
}

/// Junk as long as a 204-byte packet, a lone sync byte in it, then a clean stream: the grid is
/// found behind it whether the input arrives at once or in pieces.
#[tokio::test(start_paused = true)]
async fn leading_junk_does_not_hide_the_grid() {
	let mut data: Vec<u8> = (0..204).map(|i| if i == 60 { 0x47 } else { 0 }).collect();
	data.extend_from_slice(KYRION_H264);
	let clean = import(KYRION_H264, KYRION_H264.len(), None).await.unwrap();
	for chunk in [7, 188, 1316, 65_536, data.len()] {
		let imported = import(&data, chunk, None).await.unwrap();
		assert_eq!(imported.objects, clean.objects, "chunks of {chunk}");
		assert_eq!(imported.catalog.ext, clean.catalog.ext, "chunks of {chunk}");
	}
}

/// Three packets, too few for a full run of sync bytes, still settle the grid at the end of the
/// input and publish.
#[tokio::test(start_paused = true)]
async fn a_stream_shorter_than_a_sync_run_still_publishes() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	mux.packet(0x100, Flags::pcr(0).random_access());
	let data = mux.bytes();
	for chunk in [7, data.len()] {
		let imported = import(&data, chunk, None).await.unwrap();
		assert_eq!(assert_suffix(&data, &imported), 2 * 188, "chunks of {chunk}");
	}
}

/// TS scrambling leaves the header and adaptation field in clear, which is all grouping reads.
#[tokio::test(start_paused = true)]
async fn a_scrambled_twin_groups_and_paces_the_same() {
	let mut scrambled = KYRION.to_vec();
	for pkt in scrambled.chunks_mut(188) {
		let pid = u16::from_be_bytes([pkt[1] & 0x1f, pkt[2]]);
		if ![256, 257, 258].contains(&pid) || pkt[3] & 0x10 == 0 {
			continue;
		}
		pkt[3] |= 0x80;
		let start = if pkt[3] & 0x20 != 0 { 5 + usize::from(pkt[4]) } else { 4 };
		for byte in &mut pkt[start.min(188)..] {
			*byte ^= 0x5a;
		}
	}
	let clear = import(KYRION, KYRION.len(), None).await.unwrap();
	let twin = import(&scrambled, scrambled.len(), None).await.unwrap();
	assert_suffix(&scrambled, &twin);

	let shape = |imported: &Imported| {
		imported
			.objects
			.iter()
			.map(|object| (object.group, object.micros, object.payload.len()))
			.collect::<Vec<_>>()
	};
	assert_eq!(shape(&twin), shape(&clear));
	assert_eq!(twin.catalog.ext, clear.catalog.ext);
}

#[tokio::test(start_paused = true)]
async fn two_programs_on_one_clock_publish_no_random_access() {
	let mut mux = Mux::default();
	mux.pat(&[(1, 0x20), (2, 0x30)])
		.pmt(0x20, 1, 0x100, &[(0x1b, 0x100)], 0)
		.pmt(0x30, 2, 0x100, &[(0x1b, 0x200)], 0);
	for i in 0..100 {
		mux.packet(0x100, Flags::pcr(i * 40 * MS));
		// Staggered GOPs: program 2's random access points fall between program 1's.
		if i % 10 == 0 {
			mux.packet(0x100, ACCESS);
		}
		if i % 10 == 5 {
			mux.packet(0x200, ACCESS);
		}
		mux.fill(0x200, 3);
	}
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	assert!(!imported.section().random_access);
	for group in imported.groups() {
		let first = header(&group[0].payload);
		assert_eq!(
			(first.pid, first.random_access),
			(0x100, true),
			"groups follow program 1's video"
		);
	}
}

/// Groups started while a second program was on air stay cached, so dropping back to one program
/// does not win random access back.
#[tokio::test(start_paused = true)]
async fn random_access_lost_to_a_second_program_stays_lost() {
	let mut mux = Mux::default();
	mux.pat(&[(1, 0x20), (2, 0x30)])
		.pmt(0x20, 1, 0x100, &[(0x1b, 0x100)], 0)
		.pmt(0x30, 2, 0x100, &[(0x1b, 0x200)], 0);
	paced(&mut mux, 0x100, 0, 30, 10, 4);
	program(&mut mux, 0x100);
	paced(&mut mux, 0x100, 1_200 * MS, 30, 10, 4);
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	assert!(imported.groups().len() >= 6);
	assert!(!imported.section().random_access);
}

#[tokio::test(start_paused = true)]
async fn two_video_streams_in_one_program_publish_no_random_access() {
	let mut mux = Mux::default();
	mux.pat(&[(1, 0x20)])
		.pmt(0x20, 1, 0x100, &[(0x1b, 0x100), (0x24, 0x102)], 0);
	for i in 0..100 {
		mux.packet(0x100, Flags::pcr(i * 40 * MS));
		if i % 10 == 0 {
			mux.packet(0x100, ACCESS);
		}
		if i % 10 == 5 {
			mux.packet(0x102, ACCESS);
		}
		mux.fill(0x102, 3);
	}
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	assert!(!imported.section().random_access);
	assert_eq!(imported.groups().len(), 10);
}

#[tokio::test(start_paused = true)]
async fn a_clock_on_the_audio_pid_still_groups_at_video_random_access() {
	let mut mux = Mux::default();
	program(&mut mux, 0x101);
	for i in 0..100 {
		// Audio marks every frame random access; only video's mark starts a group.
		mux.packet(0x101, Flags::pcr(i * 40 * MS).random_access());
		if i % 12 == 0 {
			mux.packet(0x100, ACCESS);
		}
		mux.fill(0x100, 4);
	}
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	assert!(imported.section().random_access);
	let groups = imported.groups();
	assert_eq!(groups.len(), 9);
	for group in &groups {
		let first = header(&group[0].payload);
		assert_eq!((first.pid, first.random_access), (0x100, true));
		for object in &group[1..] {
			assert_eq!(header(&object.payload).pid, 0x101, "objects start at the clock's PCRs");
		}
	}
}

#[tokio::test(start_paused = true)]
async fn the_clock_is_found_behind_a_pmt_split_across_packets() {
	let mut mux = Mux::default();
	mux.pat(&[(1, 0x20)])
		.pmt(0x20, 1, 0x1ff, &[(0x02, 0x100), (0x81, 0x101)], 400);
	assert!(mux.out.len() >= 188 * 4, "the PMT spans packets");
	paced(&mut mux, 0x1ff, 0, 50, 10, 6);
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	assert!(imported.section().random_access);
	assert_eq!(imported.groups().len(), 5);
	assert_eq!(header(&imported.objects[1].payload).pid, 0x1ff);
}

#[tokio::test(start_paused = true)]
async fn a_source_without_random_access_groups_every_second() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	paced(&mut mux, 0x100, 0, 200, 0, 4);
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	assert!(!imported.section().random_access);
	let groups = imported.groups();
	// The first group waits a second for a random access point that never comes.
	assert_eq!(groups[0][0].micros, 1_000_000 - micros_before_pcr(&data, 1_000_000));
	for group in &groups {
		assert_eq!(group.len(), 25, "a second of 40 ms objects");
	}
}

/// How far before its PCR an object starting at that PCR's packet is stamped, in microseconds.
fn micros_before_pcr(data: &[u8], pcr_micros: u64) -> u64 {
	let at = (0..data.len() / 188)
		.find(|i| header(&data[i * 188..]).pcr == Some(pcr_micros * 27))
		.unwrap();
	let prev = (0..at).rev().find(|i| header(&data[i * 188..]).pcr.is_some()).unwrap();
	// Ten bytes at the rate of the 40 ms interval ending at this PCR.
	let span = ((at - prev) * 188) as u64;
	(10 * 40 * MS).div_ceil(span).div_ceil(27)
}

#[tokio::test(start_paused = true)]
async fn a_random_access_point_between_pcrs_is_interpolated() {
	let mut mux = Mux::default();
	program(&mut mux, 0x101);
	// One microsecond per byte: 1,880 bytes between PCRs, 1,880 * 27 ticks apart.
	let step = 1_880 * 27;
	for i in 0..4 {
		mux.packet(0x101, Flags::pcr(1_000 * 27 + i * step));
		mux.fill(0x100, 4);
		if i == 1 {
			mux.packet(0x100, ACCESS);
			mux.fill(0x100, 4);
		} else {
			mux.fill(0x100, 5);
		}
	}
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	let first = &imported.objects[0];
	assert!(header(&first.payload).random_access);
	// The random access point is five packets after the second PCR's packet, which is ten bytes
	// before that PCR.
	assert_eq!(first.micros, 1_000 + 1_880 + 5 * 188 - 10);
}

/// Objects after the last PCR are timed at the rate of the interval before it.
#[tokio::test(start_paused = true)]
async fn objects_after_the_last_pcr_extrapolate_its_rate() {
	let mut mux = Mux::default();
	program(&mut mux, 0x101);
	// One microsecond per byte, and no PCR after the random access point to bound it.
	let step = 1_880 * 27;
	for i in 0..4 {
		mux.packet(0x101, Flags::pcr(1_000 * 27 + i * step));
		if i == 3 {
			mux.fill(0x100, 4);
			mux.packet(0x100, ACCESS);
			mux.fill(0x100, 4);
		} else {
			mux.fill(0x100, 9);
		}
	}
	let data = mux.bytes();
	for chunk in [7, 188, data.len()] {
		let imported = import(&data, chunk, None).await.unwrap();
		assert_eq!(
			assert_suffix(&data, &imported),
			data.len() - 5 * 188,
			"chunks of {chunk}"
		);
		assert_eq!(imported.objects.len(), 1, "chunks of {chunk}");
		assert_eq!(
			imported.objects[0].micros,
			1_000 + 3 * 1_880 + 5 * 188 - 10,
			"chunks of {chunk}"
		);
	}
}

/// A catalog without the `mpegts` section has nowhere to list the track.
#[test]
fn a_catalog_without_the_section_is_refused() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	assert!(
		Passthrough::new(broadcast, catalog.reserve()).is_err(),
		"a catalog without the mpegts section must be refused"
	);
}

/// The section describes the track for as long as the importer lives, however the track ends.
#[tokio::test(start_paused = true)]
async fn the_section_goes_with_the_importer() {
	for abort in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, config()).unwrap();
		let mut passthrough = Passthrough::new(broadcast.clone(), catalog.reserve()).unwrap();
		passthrough.decode(KYRION_H264).unwrap();
		assert!(catalog.snapshot().ext.mpegts.passthrough.is_some(), "abort {abort}");
		if abort {
			passthrough.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
		} else {
			let passthrough = passthrough.finish().unwrap();
			assert!(
				catalog.snapshot().ext.mpegts.passthrough.is_some(),
				"a finished track is still described"
			);
			drop(passthrough);
		}
		assert!(catalog.snapshot().ext.mpegts.passthrough.is_none(), "abort {abort}");
	}
}

#[tokio::test(start_paused = true)]
async fn the_pcr_wrap_continues_the_timeline() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	let start = WRAP - 2_000 * MS;
	for i in 0..100 {
		mux.packet(0x100, Flags::pcr((start + i * 40 * MS) % WRAP));
		if i % 10 == 0 {
			mux.packet(0x100, ACCESS);
		}
		mux.fill(0x101, 3);
	}
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	let micros: Vec<u64> = imported.objects.iter().map(|object| object.micros).collect();
	assert!(micros.windows(2).all(|pair| pair[0] < pair[1]), "{micros:?}");
	let last = *micros.last().unwrap();
	assert!(last > WRAP / 27, "unwrapped past 2^33 * 300 ticks: {last}");
	assert!(imported.section().random_access, "a wrap is not a discontinuity");
}

/// A flagged jump forward starts a group behind a break marker, and the count carries on by the
/// jump, so the timeline never steps back. The break is marked whether or not the splice is also a
/// random access point, and only a group started by the break alone gives up random access.
#[tokio::test(start_paused = true)]
async fn a_flagged_jump_forward_starts_a_group_behind_a_break() {
	for random_access in [false, true] {
		let mut mux = Mux::default();
		program(&mut mux, 0x100);
		paced(&mut mux, 0x100, 10_000 * MS, 50, 10, 4);
		// A splice forward to thirty seconds, flagged.
		let mut splice = Flags::pcr(30_000 * MS).discontinuity();
		splice.random_access = random_access;
		mux.packet(0x100, splice);
		mux.fill(0x101, 4);
		paced(&mut mux, 0x100, 30_040 * MS, 50, 10, 4);
		let data = mux.bytes();
		let imported = import(&data, data.len(), None).await.unwrap();
		assert_suffix(&data, &imported);

		let micros: Vec<u64> = imported.objects.iter().map(|object| object.micros).collect();
		assert!(micros.windows(2).all(|pair| pair[0] <= pair[1]), "{micros:?}");
		let groups = imported.groups();
		let jump = groups
			.iter()
			.position(|group| header(&group[0].payload).discontinuity)
			.expect("the break starts a group");
		assert!(jump > 0);
		let before = groups[jump - 1].last().unwrap().micros;
		let after = groups[jump][0].micros;
		assert!((11_959_000..11_960_000).contains(&before), "{before}");
		assert!((29_999_000..30_000_000).contains(&after), "{after}");
		// Starts are micros, like the objects' timestamps. The marker lies between the two groups,
		// not below the last object it ends, and the publisher declared every other start between
		// them skipped.
		let [marker] = imported.markers[..] else {
			panic!("one marker, random access {random_access}: {:?}", imported.markers);
		};
		assert!(
			groups[jump - 1][0].group < marker && marker < groups[jump][0].group,
			"a marker group between them declares the break, random access {random_access}"
		);
		assert!(
			marker >= before,
			"the marker ends the content before it: {marker} {before}"
		);
		assert_eq!(imported.holes, [], "random access {random_access}");
		assert_eq!(imported.section().random_access, random_access);
	}
}

/// A capture that took the catalog's clock first keeps it: the import shifts every object by one
/// offset that lands the first at now, so the timeline still never steps back and a flagged jump
/// still adds its step.
#[tokio::test(start_paused = true)]
async fn an_import_shifts_onto_a_clock_already_in_use() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	paced(&mut mux, 0x100, 3_600_000 * MS, 50, 10, 4);
	mux.packet(0x100, Flags::pcr(3_620_000 * MS).discontinuity());
	mux.fill(0x101, 4);
	paced(&mut mux, 0x100, 3_620_040 * MS, 50, 10, 4);
	let data = mux.bytes();
	let verbatim = import(&data, data.len(), None).await.unwrap();

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, config()).unwrap();
	let clock = catalog.clock();
	let fixed = catalog.snapshot().sync.clock;
	tokio::time::advance(Duration::from_secs(5)).await;
	let before = clock.now().as_micros().unwrap() as u64;
	let shifted = import_onto(broadcast, catalog.clone(), &data, data.len(), None)
		.await
		.unwrap();
	let after = clock.now().as_micros().unwrap() as u64;

	assert_eq!(catalog.snapshot().sync.clock, fixed, "the import never moves the clock");
	let first = shifted.objects[0].micros;
	assert!(
		(before..=after).contains(&first),
		"lands at now: {before} {first} {after}"
	);
	let offset = first as i64 - verbatim.objects[0].micros as i64;
	assert!(offset < 0, "an hour in shifts back onto the capture's five seconds");
	assert_eq!(shifted.objects.len(), verbatim.objects.len());
	// A group starts at its first object, in micros, so the offset moves the starts too.
	for (shifted, verbatim) in shifted.objects.iter().zip(&verbatim.objects) {
		assert_eq!(&shifted.payload, &verbatim.payload);
		assert_eq!(
			(
				shifted.micros as i64 - verbatim.micros as i64,
				shifted.group as i64 - verbatim.group as i64
			),
			(offset, offset),
			"one offset for every object and its group"
		);
	}
	let markers: Vec<i64> = shifted
		.markers
		.iter()
		.zip(&verbatim.markers)
		.map(|(shifted, verbatim)| *shifted as i64 - *verbatim as i64)
		.collect();
	assert_eq!(markers, [offset], "the break moves with the timeline");
}

/// The clock steps that are not elapsed time: back with or without the flag, and forward more
/// than ten seconds without it.
const SPLICES: [(&str, u64, bool); 3] = [
	("unflagged back", 2_000 * MS, false),
	("flagged back", 2_000 * MS, true),
	("unflagged leap", 60_000 * MS, false),
];

/// A step that is not elapsed time, as a switch between two unlocked encoders makes, is spliced:
/// the import carries on, the count resumes where the rate before the step puts it, and the next
/// group starts behind a break marker, whether the step lands on a random access point or not.
#[tokio::test(start_paused = true)]
async fn a_step_that_is_not_elapsed_time_is_spliced() {
	for (name, to, flagged) in SPLICES {
		for mid_gop in [false, true] {
			let mut mux = Mux::default();
			program(&mut mux, 0x100);
			paced(&mut mux, 0x100, 10_000 * MS, if mid_gop { 25 } else { 30 }, 10, 2);
			let mut step = Flags::pcr(to);
			step.random_access = !mid_gop;
			if flagged {
				step = step.discontinuity();
			}
			mux.packet(0x100, step);
			mux.fill(0x101, 2);
			paced(&mut mux, 0x100, to + 40 * MS, 30, 10, 2);
			let data = mux.bytes();
			let case = format!("{name}, mid-GOP {mid_gop}");

			let imported = import(&data, 188 * 7, None).await.expect(&case);
			assert_suffix(&data, &imported);
			let micros: Vec<u64> = imported.objects.iter().map(|object| object.micros).collect();
			assert!(micros.windows(2).all(|pair| pair[0] <= pair[1]), "{case}: {micros:?}");

			let groups = imported.groups();
			let jump = groups
				.iter()
				.position(|group| header(&group[0].payload).pcr == Some(to))
				.unwrap_or_else(|| panic!("{case}: the step starts a group"));
			let before = groups[jump - 1].last().unwrap().micros;
			let after = groups[jump][0].micros;
			assert!(
				(before..before + 50_000).contains(&after),
				"{case}: the count carries on past the step: {before} {after}"
			);
			// Everything after carries on at the source's pace from there.
			let last = imported.objects.last().unwrap().micros;
			assert!(
				(after + 1_150_000..after + 1_250_000).contains(&last),
				"{case}: {after} {last}"
			);
			let [marker] = imported.markers[..] else {
				panic!("{case}: one marker: {:?}", imported.markers);
			};
			assert!(
				groups[jump - 1][0].group < marker && marker < groups[jump][0].group,
				"{case}: a marker group between them declares the break"
			);
			assert_eq!(imported.holes, [], "{case}");
			assert_eq!(imported.section().random_access, !mid_gop, "{case}");
		}
	}
}

/// An unflagged step forward of up to ten seconds is elapsed time, such as a stall at the source:
/// the count takes the step and no break is declared.
#[tokio::test(start_paused = true)]
async fn an_unflagged_step_within_ten_seconds_is_elapsed_time() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	paced(&mut mux, 0x100, 10_000 * MS, 30, 10, 2);
	paced(&mut mux, 0x100, 20_000 * MS, 30, 10, 2);
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	assert_suffix(&data, &imported);
	assert_eq!(imported.markers, Vec::<u64>::new());
	let last = imported.objects.last().unwrap().micros;
	assert!((21_150_000..21_200_000).contains(&last), "{last}");
}

/// One corrupt PCR costs two splices, out to its value and back from it, rather than the import.
#[tokio::test(start_paused = true)]
async fn a_lone_corrupt_pcr_splices_twice() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	paced(&mut mux, 0x100, 10_000 * MS, 30, 10, 2);
	mux.packet(0x100, Flags::pcr(40_000_000 * MS));
	mux.fill(0x101, 2);
	paced(&mut mux, 0x100, 11_240 * MS, 30, 10, 2);
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	assert_suffix(&data, &imported);
	assert_eq!(imported.markers.len(), 2, "{:?}", imported.markers);
	let micros: Vec<u64> = imported.objects.iter().map(|object| object.micros).collect();
	assert!(micros.windows(2).all(|pair| pair[0] <= pair[1]), "{micros:?}");
	let last = *micros.last().unwrap();
	assert!((12_300_000..12_450_000).contains(&last), "{last}");
}

/// A repeated PCR gives the interval before a step no rate, so the splice resumes on the last
/// object's microsecond, where the marker sits: the group behind it still starts past it.
#[tokio::test(start_paused = true)]
async fn a_splice_after_a_repeated_pcr_starts_past_the_marker() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	paced(&mut mux, 0x100, 10_000 * MS, 30, 10, 2);
	mux.packet(0x100, Flags::pcr(11_160 * MS));
	mux.fill(0x101, 2);
	mux.packet(0x100, Flags::pcr(2_000 * MS));
	mux.fill(0x101, 2);
	paced(&mut mux, 0x100, 2_040 * MS, 30, 10, 2);
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	assert_suffix(&data, &imported);
	let [marker] = imported.markers[..] else {
		panic!("one marker: {:?}", imported.markers);
	};
	let groups = imported.groups();
	let jump = groups
		.iter()
		.position(|group| header(&group[0].payload).pcr == Some(2_000 * MS))
		.expect("the step starts a group");
	let before = groups[jump - 1].last().unwrap().micros;
	let after = groups[jump][0].micros;
	assert!(groups[jump - 1][0].group < marker && marker < groups[jump][0].group);
	assert!(before < after && after < before + 50_000, "{before} {after}");
}

/// A break before any group has started is no group start, so the first group still waits for a
/// random access point.
#[tokio::test(start_paused = true)]
async fn a_break_before_the_first_group_does_not_start_it() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	paced(&mut mux, 0x100, 0, 5, 0, 2);
	mux.packet(0x100, Flags::pcr(5_000 * MS).discontinuity());
	mux.fill(0x101, 2);
	paced(&mut mux, 0x100, 5_040 * MS, 30, 10, 2);
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	assert!(header(&imported.objects[0].payload).random_access);
	assert!(imported.section().random_access);
}

#[tokio::test(start_paused = true)]
async fn a_retransmitted_break_declares_one_jump() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	paced(&mut mux, 0x100, 10_000 * MS, 30, 10, 2);
	let flagged = Flags::pcr(30_000 * MS).discontinuity();
	mux.packet(0x100, flagged);
	mux.out.extend_from_within(mux.out.len() - 188..);
	paced(&mut mux, 0x100, 30_040 * MS, 30, 10, 2);
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	let breaks = imported
		.groups()
		.iter()
		.filter(|group| header(&group[0].payload).discontinuity)
		.count();
	assert_eq!(breaks, 1);
	assert_eq!(imported.markers.len(), 1, "one marker for the one jump");
	assert_suffix(&data, &imported);
}

#[tokio::test(start_paused = true)]
async fn a_long_gop_splits_at_the_byte_ceiling_between_objects() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	mux.packet(0x100, Flags::pcr(0));
	mux.packet(0x100, ACCESS);
	// 100 packets per PCR, a microsecond apart: far past the ceiling in well under a second.
	let objects = GROUP_BYTES_MAX as usize * 5 / 2 / (100 * 188);
	for i in 1..=objects as u64 {
		mux.packet(0x100, Flags::pcr(i * 27));
		mux.fill(0x101, 99);
	}
	let data = mux.bytes();
	let imported = import(&data, 1 << 20, None).await.unwrap();
	assert_suffix(&data, &imported);
	let groups = imported.groups();
	assert_eq!(groups.len(), 3);
	for group in &groups {
		let bytes: usize = group.iter().map(|object| object.payload.len()).sum();
		assert!(bytes as u64 <= GROUP_BYTES_MAX, "{bytes}");
	}
	for group in &groups[1..] {
		assert!(header(&group[0].payload).pcr.is_some(), "the split falls on an object");
	}
	assert!(!imported.section().random_access);
}

#[tokio::test(start_paused = true)]
async fn a_clock_in_every_packet_splits_at_the_object_ceiling() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	mux.packet(0x100, Flags::pcr(0).random_access());
	for i in 1..(GROUP_OBJECTS_MAX as u64 * 2 + 10) {
		mux.packet(0x100, Flags::pcr(i * 27));
	}
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	let sizes: Vec<usize> = imported.groups().iter().map(Vec::len).collect();
	assert_eq!(sizes[..2], [GROUP_OBJECTS_MAX, GROUP_OBJECTS_MAX]);
	assert!(!imported.section().random_access);
}

#[tokio::test(start_paused = true)]
async fn a_clock_that_stops_is_refused_once_a_group_would_overflow() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	mux.packet(0x100, Flags::pcr(0));
	mux.packet(0x100, ACCESS);
	mux.fill(0x101, GROUP_BYTES_MAX as usize / 188 + 1);
	let data = mux.bytes();
	let err = match import(&data, 1 << 20, None).await {
		Ok(_) => panic!("an untimed run was accepted"),
		Err(err) => err,
	};
	assert!(matches!(err, crate::Error::PcrGap { pid: 0x100, .. }), "{err:?}");
}

#[tokio::test(start_paused = true)]
async fn nothing_is_published_before_the_pmt_and_a_pcr() {
	let mut mux = Mux::default();
	// A random access point before any PSI, then one before any PCR.
	mux.packet(0x100, ACCESS);
	program(&mut mux, 0x100);
	mux.packet(0x100, ACCESS);
	mux.fill(0x101, 3);
	paced(&mut mux, 0x100, 0, 30, 10, 3);
	let data = mux.bytes();
	let imported = import(&data, data.len(), None).await.unwrap();
	let start = assert_suffix(&data, &imported);
	let first_pcr = (0..data.len() / 188)
		.find(|i| header(&data[i * 188..]).pcr.is_some())
		.unwrap();
	assert!(start > first_pcr * 188);
}

#[tokio::test(start_paused = true)]
async fn a_192_or_204_byte_source_is_refused() {
	for size in [192, 204] {
		let data: Vec<u8> = KYRION[..188 * 40]
			.chunks(188)
			.flat_map(|pkt| {
				let mut wide = if size == 192 { vec![0, 1, 2, 3] } else { Vec::new() };
				wide.extend_from_slice(pkt);
				wide.resize(size, 0);
				wide
			})
			.collect();
		let err = match import(&data, data.len(), None).await {
			Ok(_) => panic!("{size}-byte packets were accepted"),
			Err(err) => err,
		};
		assert!(matches!(err, crate::Error::TsPacketSize(got) if got == size), "{err:?}");
	}
}

#[tokio::test(start_paused = true)]
async fn a_cbr_source_records_its_mux_rate() {
	let data = include_bytes!("test_data/bbb_cbr.ts");
	let imported = import(data, data.len(), None).await.unwrap();
	let rate = imported
		.catalog
		.ext
		.mpegts
		.mux_rate
		.expect("a CBR source records its mux rate");
	assert!(rate.abs_diff(400_000) * 1000 <= 400_000, "{rate}");
	assert_suffix(data, &imported);
}

/// The demultiplexing lane of the same source may record the rate first; a passthrough that has
/// measured none keeps it.
#[tokio::test(start_paused = true)]
async fn a_passthrough_without_a_rate_keeps_the_recorded_one() {
	let mut mux = Mux::default();
	program(&mut mux, 0x100);
	paced(&mut mux, 0x100, 0, 50, 10, 4);
	let data = mux.bytes();
	let alone = import(&data, data.len(), None).await.unwrap();
	assert_eq!(alone.catalog.ext.mpegts.mux_rate, None, "too short to measure");
	assert!(!alone.objects.is_empty());

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, config()).unwrap();
	catalog
		.mutate(
			|catalog| catalog.ext.mpegts.mux_rate = Some(400_000),
			catalog.next_timestamp(),
		)
		.unwrap();
	let imported = import_onto(broadcast, catalog, &data, data.len(), None).await.unwrap();
	assert!(imported.catalog.ext.mpegts.passthrough.is_some());
	assert_eq!(imported.catalog.ext.mpegts.mux_rate, Some(400_000));
}

/// A rate recorded before the passthrough started is one it measures again, and a variable-rate
/// multiplex clears it.
#[tokio::test(start_paused = true)]
async fn a_vbr_passthrough_clears_a_recorded_rate() {
	let data = include_bytes!("test_data/scte35/bbb5s.ts");
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, config()).unwrap();
	catalog
		.mutate(
			|catalog| catalog.ext.mpegts.mux_rate = Some(400_000),
			catalog.next_timestamp(),
		)
		.unwrap();
	let imported = import_onto(broadcast, catalog, data, data.len(), None).await.unwrap();
	assert_eq!(imported.catalog.ext.mpegts.mux_rate, None);
	assert_suffix(data, &imported);
}

#[tokio::test(start_paused = true)]
async fn an_overriding_clock_paces_on_its_own_pcrs() {
	let mut mux = Mux::default();
	// The PMT names the audio PID's clock; the override paces on a PID no PMT names.
	program(&mut mux, 0x101);
	for i in 0..60 {
		mux.packet(0x101, Flags::pcr(i * 40 * MS));
		mux.fill(0x100, 2);
		mux.packet(0x1ee, Flags::pcr(i * 40 * MS + 20 * MS));
		if i % 10 == 0 {
			mux.packet(0x1ee, ACCESS);
		}
		mux.fill(0x100, 2);
	}
	let data = mux.bytes();
	let imported = import(&data, data.len(), Some(0x1ee)).await.unwrap();
	for group in imported.groups() {
		assert_eq!(header(&group[0].payload).pid, 0x1ee, "its own random access points");
		for object in &group[1..] {
			assert_eq!(header(&object.payload).pid, 0x1ee, "objects start at its PCRs");
		}
	}
	assert_eq!(imported.groups().len(), 6);
	assert!(
		!imported.section().random_access,
		"a clock no program names marks no program's decoding boundary"
	);
}
