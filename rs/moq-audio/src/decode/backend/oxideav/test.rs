use super::super::conformance::fixture;
use super::*;
use crate::ring::test::Random;

/// Samples in one decoded 5.1 syncframe of the fixtures.
const SURROUND_FRAME: usize = 1536 * 6;

const VECTORS: [&str; 2] = ["ac3-surround", "eac3-surround"];

fn open(catalog: &AudioConfig) -> Box<dyn Backend> {
	Oxideav::open(catalog).unwrap()
}

/// Submit `packet` and take every output it readied.
fn decode(decoder: &mut Box<dyn Backend>, packet: &[u8]) -> Result<Vec<Decoded>, Rejected> {
	decoder.decode(packet).unwrap()?;
	Ok(std::iter::from_fn(|| decoder.receive().unwrap()).collect())
}

/// One whole 5.1 output from a packet that decodes.
fn decodes(decoder: &mut Box<dyn Backend>, packet: &[u8]) {
	let outputs = decode(decoder, packet).unwrap();
	let [output] = outputs.as_slice() else {
		panic!("{} outputs from one packet", outputs.len());
	};
	assert_eq!(output.samples.len(), SURROUND_FRAME);
	assert!(output.samples.iter().all(|sample| sample.is_finite()));
}

fn refused(decoder: &mut Box<dyn Backend>, packet: &[u8]) {
	assert!(
		decode(decoder, packet).is_err(),
		"decoded a {}-byte packet",
		packet.len()
	);
	assert!(decoder.receive().unwrap().is_none());
}

/// CRC-16 with generator x^16 + x^15 + x^2 + 1, MSB first from zero (A/52 7.10.1).
fn crc16(bytes: &[u8]) -> u16 {
	bytes.iter().fold(0, |crc, &byte| {
		(0..8).fold(crc ^ (u16::from(byte) << 8), |crc, _| match crc & 0x8000 {
			0 => crc << 1,
			_ => (crc << 1) ^ 0x8005,
		})
	})
}

/// Rewrite the trailing crc2 so the syncframe verifies again, as an encoder writes it.
fn seal(frame: &mut [u8]) {
	let end = frame.len() - 2;
	let crc = crc16(&frame[2..end]);
	frame[end..].copy_from_slice(&crc.to_be_bytes());
}

/// A damaged or misplaced packet is refused before it reaches the codec, so the
/// next one decodes as though it never came.
#[tokio::test(start_paused = true)]
async fn refuses_damaged_packets_alone() {
	for name in VECTORS {
		let (config, packets) = fixture(name).await;
		let mut decoder = open(&config);
		let good = &packets[0];

		let mut flipped = good.to_vec();
		flipped[good.len() / 2] ^= 0x10;
		let damaged: Vec<Vec<u8>> = vec![
			Vec::new(),
			good[..good.len() - 1].to_vec(),
			[good.as_ref(), &[0]].concat(),
			[good.as_ref(), good.as_ref()].concat(),
			flipped,
			vec![0x55; good.len()],
		];
		for packet in &damaged {
			refused(&mut decoder, packet);
			decodes(&mut decoder, good);
		}
	}
}

/// An E-AC-3 period may carry dependent substreams after its program syncframe, as an
/// RTMP payload does for 7.1: the program decodes and the rest is skipped, but a
/// dependent substream alone opens nothing.
#[tokio::test(start_paused = true)]
async fn skips_dependent_substreams_in_a_period() {
	let (config, packets) = fixture("eac3-surround").await;
	let mut decoder = open(&config);
	let good = &packets[0];
	let mut dependent = good.to_vec();
	// strmtyp 1, a dependent substream.
	dependent[2] = (dependent[2] & 0x3f) | 0x40;
	refused(&mut decoder, &dependent);
	decodes(&mut decoder, &[good.as_ref(), &dependent, &dependent].concat());
	refused(
		&mut decoder,
		&[good.as_ref(), &dependent[..dependent.len() - 1]].concat(),
	);
	decodes(&mut decoder, good);
}

/// A catalog this backend can never decode is refused at open, so a player tries
/// another rendition instead of refusing every packet.
#[test]
fn refuses_catalogs_no_syncframe_matches() {
	let catalog = |codec, rate, channels| {
		let config = AudioConfig::new(codec, rate, channels);
		Oxideav::configuration(&config).map(|(rate, layout)| (rate, layout.channels()))
	};
	assert_eq!(catalog(AudioCodec::Ac3, 48_000, 6).unwrap(), (48_000, 6));
	assert_eq!(catalog(AudioCodec::Ec3, 22_050, 1).unwrap(), (22_050, 1));
	assert!(
		catalog(AudioCodec::Ac3, 24_000, 2).is_err(),
		"AC-3 has no reduced rates"
	);
	assert!(catalog(AudioCodec::Ec3, 96_000, 2).is_err());
	// Doubled, these wrap to 44.1 and 48 kHz.
	for rate in [2_147_505_698, 2_147_507_648] {
		assert!(catalog(AudioCodec::Ec3, rate, 2).is_err(), "{rate} Hz");
	}
	assert!(
		catalog(AudioCodec::Ec3, 48_000, 8).is_err(),
		"7.1 needs a dependent substream"
	);
	assert!(catalog(AudioCodec::Ec3, 48_000, 0).is_err());
	assert!(catalog(AudioCodec::Opus, 48_000, 2).is_err());
}

/// A syncframe at another rate than the catalog's is refused; one coding other
/// speakers is mixed into the catalog's layout.
#[tokio::test(start_paused = true)]
async fn mixes_frames_into_the_catalog_layout() {
	for name in VECTORS {
		let (config, packets) = fixture(name).await;
		let mut slower = config.clone();
		slower.sample_rate = 44_100;
		refused(&mut open(&slower), &packets[0]);

		let mut stereo = config.clone();
		stereo.channel_count = 2;
		let mut decoder = open(&stereo);
		let output = decode(&mut decoder, &packets[3]).unwrap();
		assert_eq!(output[0].samples.len(), 1536 * 2, "{name}");
	}
}

/// Power of `hz` at 48 kHz in `channel` of `channels` interleaved.
fn power(samples: &[f32], channels: usize, channel: usize, hz: f32) -> f32 {
	let (mut re, mut im) = (0.0, 0.0);
	for (n, frame) in samples.chunks_exact(channels).enumerate() {
		let (sin, cos) = (std::f32::consts::TAU * hz * n as f32 / 48_000.0).sin_cos();
		re += frame[channel] * cos;
		im += frame[channel] * sin;
	}
	re * re + im * im
}

/// Syncframes from oxideav's own encoder, of `channels` tones at 48 kHz in its
/// bitstream channel order, one per packet.
fn encode(codec: &str, tones: &[f32], options: &[(&str, &str)]) -> Vec<Vec<u8>> {
	use oxideav_core::{AudioFrame, CodecOptions, Encoder};

	let channels = tones.len();
	let mut params = CodecParameters::audio(CodecId::new(codec));
	params.sample_rate = Some(48_000);
	params.channels = Some(channels as u16);
	params.sample_format = Some(SampleFormat::S16);
	params.options = options
		.iter()
		.fold(CodecOptions::new(), |bag, (key, value)| bag.set(*key, *value));
	let mut encoder: Box<dyn Encoder> = match codec {
		oxideav_ac3::CODEC_ID_STR => oxideav_ac3::encoder::make_encoder(&params),
		_ => oxideav_ac3::eac3::encoder::make_encoder(&params),
	}
	.unwrap();
	let frames = 48_000 / 2;
	let pcm: Vec<u8> = (0..frames)
		.flat_map(|n| {
			tones
				.iter()
				.map(move |hz| (std::f32::consts::TAU * hz * n as f32 / 48_000.0).sin())
		})
		.flat_map(|sample| ((sample * 0.3 * 32767.0) as i16).to_le_bytes())
		.collect();
	encoder
		.send_frame(&Frame::Audio(AudioFrame {
			samples: frames,
			pts: Some(0),
			data: vec![pcm],
		}))
		.unwrap();
	encoder.flush().unwrap();
	let stream: Vec<u8> = std::iter::from_fn(|| encoder.receive_packet().ok())
		.flat_map(|packet| packet.data.to_vec())
		.collect();
	let mut rest = stream.as_slice();
	std::iter::from_fn(|| {
		let frame = parse_sync_frame(rest)?;
		let (frame, tail) = rest.split_at(frame.len);
		rest = tail;
		Some(frame.to_vec())
	})
	.collect()
}

/// E-AC-3 of one, two, or three audio blocks per syncframe decodes to that many
/// 256-frame blocks per packet.
#[test]
fn decodes_reduced_block_eac3() {
	for blocks in [1, 2, 3, 6] {
		let packets = encode(
			oxideav_ac3::CODEC_ID_STR_EAC3,
			&[400.0, 700.0],
			&[("blocks", &blocks.to_string())],
		);
		assert!(packets.len() > 8, "{blocks} blocks");
		let mut decoder = open(&AudioConfig::new(AudioCodec::Ec3, 48_000, 2));
		let mut pcm = Vec::new();
		for packet in &packets {
			let [output] = decode(&mut decoder, packet).unwrap().try_into().unwrap();
			assert_eq!(output.samples.len(), 256 * blocks * 2, "{blocks} blocks");
			pcm.extend(output.samples);
		}
		let pcm = &pcm[pcm.len() / 2..];
		assert!(
			power(pcm, 2, 0, 400.0) > 100.0 * power(pcm, 2, 1, 400.0),
			"{blocks} blocks"
		);
		assert!(
			power(pcm, 2, 1, 700.0) > 100.0 * power(pcm, 2, 0, 700.0),
			"{blocks} blocks"
		);
	}
}

/// A 3/0 program in a three-channel track, which names 2.1, plays its center from
/// both fronts and leaves the LFE silent rather than refusing every packet.
#[test]
fn mixes_a_3_0_program_into_2_1() {
	// Bitstream order: left, center, right.
	let packets = encode(oxideav_ac3::CODEC_ID_STR, &[400.0, 1000.0, 700.0], &[]);
	assert_eq!(packets[0][6] >> 5, 3, "the encoder codes acmod 3/0");
	let mut decoder = open(&AudioConfig::new(AudioCodec::Ac3, 48_000, 3));
	assert_eq!(decoder.layout(), Layout::TwoPointOne);
	let mut pcm = Vec::new();
	for packet in &packets {
		let [output] = decode(&mut decoder, packet).unwrap().try_into().unwrap();
		pcm.extend(output.samples);
	}
	let pcm = &pcm[pcm.len() / 2..];
	assert!(power(pcm, 3, 0, 400.0) > 100.0 * power(pcm, 3, 1, 400.0));
	assert!(power(pcm, 3, 1, 700.0) > 100.0 * power(pcm, 3, 0, 700.0));
	for front in [0, 1] {
		assert!(power(pcm, 3, front, 1000.0) > 100.0 * power(pcm, 3, front, 2500.0));
	}
	assert!(
		pcm.as_chunks::<3>().0.iter().all(|frame| frame[2] == 0.0),
		"a silent LFE"
	);
}

#[test]
#[expect(clippy::unusual_byte_groupings, reason = "the groups are the BSI fields")]
fn speakers_follow_acmod_and_lfeon() {
	use Speaker::*;

	// E-AC-3: acmod and lfeon are the low four bits of byte 4.
	let eac3 = |acmod: u8, lfeon: u8| speakers(&[0x0b, 0x77, 0, 0, (acmod << 1) | lfeon, 16 << 3], true).unwrap();
	assert_eq!(eac3(7, 1), Layout::FivePointOne.speakers().unwrap());
	assert_eq!(eac3(7, 0), Layout::FivePointZero.speakers().unwrap());
	assert_eq!(eac3(2, 0), Layout::Stereo.speakers().unwrap());
	assert_eq!(eac3(1, 0), Layout::Mono.speakers().unwrap());
	assert_eq!(eac3(5, 0), Layout::FourPointZero.speakers().unwrap());
	assert_eq!(eac3(4, 0), [FrontLeft, FrontRight, BackCenter]);
	assert_eq!(eac3(1, 1), [FrontCenter, Lfe]);

	// AC-3: lfeon trails the mix levels acmod selects in byte 6.
	let ac3 = |byte: u8| speakers(&[0x0b, 0x77, 0, 0, 0, 8 << 3, byte], false).unwrap();
	// 3/2: cmixlev and surmixlev, then lfeon on the last bit.
	assert_eq!(ac3(0b111_00_00_1), Layout::FivePointOne.speakers().unwrap());
	assert_eq!(ac3(0b111_00_00_0), Layout::FivePointZero.speakers().unwrap());
	// 2/0: dsurmod, then lfeon.
	assert_eq!(ac3(0b010_00_1_00), Layout::TwoPointOne.speakers().unwrap());
	assert_eq!(ac3(0b010_11_0_00), Layout::Stereo.speakers().unwrap());
	// 2/2: surmixlev only.
	assert_eq!(ac3(0b110_00_0_00), Layout::Quad.speakers().unwrap());
	assert!(speakers(&[0x0b, 0x77, 0, 0, 0, 8 << 3], false).is_err());
}

/// Hostile syncframes, resealed so they pass the CRC and reach the parser and the
/// transform, never panic, never end the decoder, never decode to a non-finite sample,
/// and never cost an intact packet its output. A hostile frame may make the decoder hold
/// the next period for its look-ahead, so outputs are counted once the flush releases it.
async fn hostile_syncframes(seed: u64, rounds: u64) {
	let mut random = Random::new(seed);
	for name in VECTORS {
		let (config, packets) = fixture(name).await;
		for packet in &packets {
			let mut resealed = packet.to_vec();
			seal(&mut resealed);
			assert_eq!(&resealed, packet, "{name}: crc2 is recomputed as the encoder wrote it");
		}
		let mut decoder = open(&config);
		let mut accepted = 0;
		let mut hostile_accepted = 0;
		let mut outputs = 0;
		let mut drain = |decoder: &mut Box<dyn Backend>| {
			while let Some(output) = decoder.receive().unwrap() {
				assert_eq!(output.samples.len(), SURROUND_FRAME, "{name}");
				assert!(output.samples.iter().all(|sample| sample.is_finite()), "{name}");
				outputs += 1;
			}
		};
		for _ in 0..rounds {
			let good = &packets[random.below(packets.len())];
			let mut hostile = good.to_vec();
			// Past the header and, for AC-3, past the span crc1 guards, so only crc2 needs resealing.
			let start = oxideav_ac3::crc::crc1_boundary_bytes(good.len())
				.filter(|_| name == "ac3-surround")
				.unwrap_or(8);
			for _ in 0..1 + random.below(16) {
				let bit = start * 8 + random.below((good.len() - 2 - start) * 8);
				hostile[bit / 8] ^= 0x80 >> (bit % 8);
			}
			seal(&mut hostile);
			if decoder.decode(&hostile).unwrap().is_ok() {
				accepted += 1;
				hostile_accepted += 1;
			}
			drain(&mut decoder);
			decoder.decode(good).unwrap().unwrap();
			accepted += 1;
			drain(&mut decoder);
		}
		decoder.flush().unwrap();
		drain(&mut decoder);
		assert_eq!(outputs, accepted, "{name}: one output per accepted packet");
		// The CRC passes, so mutations reach the transform rather than the parser's refusal.
		assert!(hostile_accepted > 0, "{name}: every hostile syncframe was refused");
	}
}

#[tokio::test(start_paused = true)]
async fn survives_hostile_syncframes() {
	hostile_syncframes(1, 40).await;
}

/// Mutates far more than a pull request's run, differently each time: a failure names its seed.
#[tokio::test(start_paused = true)]
#[ignore = "deep randomized sweep; run by just rs audio-sweep"]
async fn hostile_sweep() {
	let seed = u64::from(rand::random::<u32>());
	println!("seed {seed}");
	hostile_syncframes(seed, 30_000).await;
}
