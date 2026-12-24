use super::*;

const SIZE: usize = 64;

fn jitter(import: &Import) -> Option<Duration> {
	let snapshot = import.catalog.snapshot();
	let config = snapshot.audio.renditions.values().next().unwrap();
	config.jitter
}

/// Whether the catalog is on the wire.
fn published(import: &Import) -> bool {
	let mut catalog = import.catalog.consume().unwrap();
	crate::catalog::Stream::poll_next(&mut catalog, &kio::Waiter::noop()).is_ready()
}

fn fragment(id: u32, decode_time: u64, samples: usize) -> Vec<u8> {
	let offsets: Vec<_> = (0..samples).map(|sample| sample * SIZE).collect();
	media_header(id, decode_time, &offsets, SIZE as u32, Some(samples * SIZE))
}

/// The first fragment's header declares its span before any of its media arrives, and a later,
/// longer one never republishes the catalog.
#[test]
fn the_first_fragment_declares_its_span() {
	let _clock = crate::clock::mock();
	for passthrough in [false, true] {
		let (mut import, id, _) = initialized(passthrough);
		assert!(!published(&import));
		import.decode(&fragment(id, 0, 8)).unwrap();
		assert!(published(&import), "the header is enough");
		// Eight frames of 1024 samples at 44.1 kHz.
		let declared = jitter(&import).unwrap();
		assert_eq!(declared.as_millis(), 185, "passthrough: {passthrough}");

		import.decode(&[0; 8 * SIZE]).unwrap();
		import.decode(&fragment(id, 8 * 1024, 20)).unwrap();
		import.decode(&[0; 20 * SIZE]).unwrap();
		assert_eq!(jitter(&import), Some(declared), "static once published");
		let estimate = match &import.tracks[&id].output {
			Output::Passthrough(output) => output.estimator.estimate(),
			Output::Audio(producer) => producer.estimate(),
			Output::Video(_) => unreachable!("an audio track"),
		};
		assert_eq!(estimate.jitter.unwrap().as_millis(), 464, "still measured");
	}
}

/// A lone sample waited for no other, so a chunked source declares no jitter.
#[test]
fn a_chunk_of_one_sample_declares_nothing() {
	let _clock = crate::clock::mock();
	for passthrough in [false, true] {
		let (mut import, id, _) = initialized(passthrough);
		import.decode(&fragment(id, 0, 1)).unwrap();
		assert!(published(&import));
		assert_eq!(jitter(&import), None, "passthrough: {passthrough}");
	}
}

/// An import of the test file's video track with `sps` as its parameter set.
fn video(sps: &'static [u8], config: crate::catalog::Config, cmaf: bool) -> (Import, u32, u64) {
	use mp4_atom::Decode;
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, config).unwrap();
	let mut data = include_bytes!("../../test_data/bbb.mp4").as_slice();
	mp4_atom::Ftyp::decode(&mut data).unwrap();
	let mut moov = Moov::decode(&mut data).unwrap();
	moov.trak.retain(|trak| trak.mdia.hdlr.handler.as_ref() == b"vide");
	let trak = &mut moov.trak[0];
	for codec in &mut trak.mdia.minf.stbl.stsd.codecs {
		if let mp4_atom::Codec::Avc1(avc1) = codec {
			avc1.avcc.sequence_parameter_sets = vec![sps.to_vec()];
		}
	}
	let (id, timescale) = (trak.tkhd.track_id, trak.mdia.mdhd.timescale);
	let mut import = Import::new(broadcast, catalog.reserve()).with_cmaf(cmaf);
	import.init(moov).unwrap();
	(import, id, timescale.into())
}

/// Video declares its fragments' span whether or not it declares how deep it reorders.
#[test]
fn video_declares_its_span_with_or_without_a_reorder() {
	use crate::codec::h264::fixtures;
	let _clock = crate::clock::mock();
	for (sps, reorder) in [(fixtures::SPS_IPB, Some(1)), (fixtures::SPS_FIELD, None)] {
		for cmaf in [false, true] {
			let (mut import, id, timescale) = video(sps, Default::default(), cmaf);
			let offsets: Vec<_> = (0..8).map(|sample| sample * SIZE).collect();
			let frame = (timescale / 25) as u32;
			let header = media_header_lasting(id, 0, frame, &offsets, SIZE as u32, Some(8 * SIZE));
			import.decode(&header).unwrap();
			let snapshot = import.catalog.snapshot();
			let config = snapshot.video.renditions.values().next().unwrap();
			assert_eq!(config.reorder, reorder);
			assert_eq!(config.jitter, Some(Duration::from_millis(320)), "cmaf: {cmaf}");
		}
	}
}

/// A passthrough fragment counts every frame it holds toward the framerate a waiting catalog takes.
#[test]
fn passthrough_measures_frames_not_fragments() {
	let _clock = crate::clock::mock();
	let config = crate::catalog::Config::default().with_estimate_wait(Duration::from_secs(5));
	let (mut import, id, timescale) = video(crate::codec::h264::fixtures::SPS_FIELD, config, true);
	let frame = timescale / 50;
	for fragment in 0..80 {
		let start = fragment * 2 * frame;
		let header = media_header_lasting(id, start, frame as u32, &[0, SIZE], SIZE as u32, Some(2 * SIZE));
		import.decode(&header).unwrap();
		import.decode(&[0; 2 * SIZE]).unwrap();
		if fragment % 10 == 9 {
			import.cut().unwrap();
		}
	}
	let snapshot = import.catalog.snapshot();
	let config = snapshot.video.renditions.values().next().unwrap();
	assert_eq!(config.framerate, Some(50.0));
}

/// Packing the same frames into uneven fragments never changes the framerate.
#[test]
fn passthrough_measures_uneven_fragments() {
	let _clock = crate::clock::mock();
	let config = crate::catalog::Config::default().with_estimate_wait(Duration::from_secs(5));
	let (mut import, id, timescale) = video(crate::codec::h264::fixtures::SPS_FIELD, config, true);
	let frame = timescale / 50;
	let mut start = 0;
	// Each fragment opens a group, and the one a second in is larger than the first.
	for samples in [2; 25].into_iter().chain([12, 2]) {
		let offsets: Vec<_> = (0..samples).map(|sample| sample * SIZE).collect();
		let size = samples * SIZE;
		let header = media_header_lasting(id, start, frame as u32, &offsets, SIZE as u32, Some(size));
		import.decode(&header).unwrap();
		import.decode(&vec![0; size]).unwrap();
		start += samples as u64 * frame;
	}
	let snapshot = import.catalog.snapshot();
	let config = snapshot.video.renditions.values().next().unwrap();
	assert_eq!(config.framerate, Some(50.0));
}
