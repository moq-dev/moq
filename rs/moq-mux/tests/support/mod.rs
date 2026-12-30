//! Fixtures shared by the integration harnesses and the private tests in `src/`.
//!
//! The library's own tests compile this too, as `crate::test_support`, so it names the crate
//! `moq_mux` and reaches only its public API.

#![expect(dead_code, reason = "each test binary uses a different subset of these helpers")]

pub(crate) mod annexb_export;
pub(crate) mod av1;
pub(crate) mod estimate;
pub(crate) mod flv;
pub(crate) mod flv_export;
pub(crate) mod flv_import;
pub(crate) mod fmp4_export;
pub(crate) mod fmp4_import;
pub(crate) mod fmp4_parts;
pub(crate) mod h264;
pub(crate) mod h264_import;
pub(crate) mod history;
pub(crate) mod media;
pub(crate) mod mkv_export;
pub(crate) mod mkv_import;
pub(crate) mod psi;
pub(crate) mod sync;
pub(crate) mod ts_export;
pub(crate) mod ts_fixture;
pub(crate) mod ts_import;
pub(crate) mod ts_passthrough;
pub(crate) mod ts_pat;
pub(crate) mod ts_reader;
pub(crate) mod wait;

use bytes::Bytes;
use kio::clock::{Deadlines, Entered, Instant, Manual};

/// Enter a frozen clock with a wall time of its own until the guard drops.
pub(crate) fn mock() -> Entered {
	Deadlines::with_wall(Instant::ZERO, Manual::WALL_START).enter()
}

/// An origin whose driver runs on the test's runtime, or never without one.
pub(crate) fn produce_origin() -> moq_net::origin::Producer {
	let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	if tokio::runtime::Handle::try_current().is_ok() {
		tokio::spawn(moq_net::clock::run(driver));
	} else {
		// A sync test: nothing polls the driver, and dropping it would tear
		// the origin down, so leak it and rely on the synchronous half.
		std::mem::forget(driver);
	}
	producer
}

/// A [`Source`](moq_mux::Source) for the broadcast at `path`, resolved through `origin`.
pub(crate) async fn resolved(origin: &moq_net::origin::Producer, path: &str) -> moq_mux::Source {
	let consumer = origin.consume();
	let broadcast = consumer.request(path, None).await.expect("the broadcast resolves");
	moq_mux::Source::new(consumer, broadcast)
}

/// A [`Source`](moq_mux::Source) for a standalone `broadcast`, resolving its references through
/// a throwaway origin that serves nothing. The origin is leaked so its driver runs for the
/// source's lifetime (harmless in a test binary).
pub(crate) async fn announced(broadcast: &moq_net::broadcast::Consumer) -> moq_mux::Source {
	let origin = produce_origin();
	let source = moq_mux::Source::new(origin.consume(), broadcast.clone());
	Box::leak(Box::new(origin));
	source
}

/// Read a track's frames, passing over gaps and ends.
pub(crate) trait ReadFrame {
	type Error;
	async fn read_frame(&mut self) -> Result<Option<moq_mux::container::Frame>, Self::Error>;
}

impl<F: moq_mux::container::Container> ReadFrame for moq_mux::container::Consumer<F> {
	type Error = F::Error;

	async fn read_frame(&mut self) -> Result<Option<moq_mux::container::Frame>, F::Error> {
		use moq_mux::container::Read;
		loop {
			match self.read().await? {
				Some(Read::Frame { frame, .. }) => return Ok(Some(frame)),
				Some(_) => continue,
				None => return Ok(None),
			}
		}
	}
}

/// How often the TS export writes a PCR.
pub(crate) const PCR_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

/// The header of an ATSC A/53 caption message.
const GA94: [u8; 8] = [0xb5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03];

/// An H.264 SEI NAL unit carrying `pairs` as field 1 (`cc_type` 0) A/53 `cc_data`.
pub(crate) fn sei(pairs: &[(u8, [u8; 2])]) -> Vec<u8> {
	let mut payload = GA94.to_vec();
	payload.push(0x40 | pairs.len() as u8);
	payload.push(0xff);
	for &(kind, [a, b]) in pairs {
		payload.extend_from_slice(&[0xfc | kind, a, b]);
	}
	payload.push(0xff);
	// user_data_registered_itu_t_t35
	let mut nal = vec![0x06, 4, payload.len() as u8];
	nal.extend_from_slice(&payload);
	nal.push(0x80);
	nal
}

/// Make the first A/53 `cc_data` in `bytes` claim three more triples than it holds.
pub(crate) fn truncate(bytes: &mut [u8]) {
	let at = bytes
		.windows(GA94.len())
		.position(|window| window == GA94)
		.expect("an A/53 message")
		+ GA94.len();
	bytes[at] += 3;
}

/// An avcC record with 4-byte NALU lengths and no High profile extension.
pub(crate) fn build_avcc(sps: &[Bytes], pps: &[Bytes]) -> anyhow::Result<Bytes> {
	use mp4_atom::Atom;
	let mut out = bytes::BytesMut::new();
	mp4_atom::Avcc {
		configuration_version: 1,
		avc_profile_indication: sps[0][1],
		profile_compatibility: sps[0][2],
		avc_level_indication: sps[0][3],
		length_size: 4,
		sequence_parameter_sets: sps.iter().map(|nal| nal.to_vec()).collect(),
		picture_parameter_sets: pps.iter().map(|nal| nal.to_vec()).collect(),
		ext: None,
	}
	.encode_body(&mut out)?;
	Ok(out.freeze())
}

/// The decode timeline a fragment actually carries: its `tfdt` and each sample's composition
/// offset. This is what a player reads, as opposed to the PTS a decoder reconstructs from it.
pub(crate) fn timeline(fragment: &Bytes) -> (u64, Vec<i64>) {
	let traf = first_traf(fragment);
	let cts = traf.trun[0].samples.iter().map(|e| e.cts.unwrap_or_default()).collect();
	(traf.tfdt.as_ref().unwrap().base_media_decode_time, cts)
}

/// How long each sample in a fragment claims to last, as written into its `trun`.
pub(crate) fn sample_durations(fragment: &Bytes) -> Vec<Option<u32>> {
	first_traf(fragment).trun[0]
		.samples
		.iter()
		.map(|e| e.duration)
		.collect()
}

pub(crate) fn first_traf(fragment: &Bytes) -> mp4_atom::Traf {
	use mp4_atom::DecodeMaybe;

	let mut cursor = std::io::Cursor::new(fragment.as_ref());
	while let Some(atom) = mp4_atom::Any::decode_maybe(&mut cursor).unwrap() {
		if let mp4_atom::Any::Moof(moof) = atom {
			return moof.traf.into_iter().next().expect("a traf");
		}
	}
	panic!("no moof");
}
