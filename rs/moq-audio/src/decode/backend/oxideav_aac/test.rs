use super::super::conformance::fixture;
use super::*;
use crate::ring::test::Random;

/// One vector per shape: mono, stereo, and 5.1 AAC-LC, then HE-AAC v1 and v2.
const VECTORS: [&str; 5] = [
	"aac-speech",
	"aac-48000-stereo",
	"aac-surround",
	"aac-he-v1",
	"aac-he-v2",
];

fn open(catalog: &AudioConfig) -> Box<dyn Backend> {
	OxideavAac::open(catalog).unwrap()
}

/// Submit `packet`, expecting it alone to be accepted or refused, and check what it readied: one
/// output of `samples` finite samples, or none.
fn submit(decoder: &mut Box<dyn Backend>, packet: &[u8], samples: usize) -> Option<Vec<f32>> {
	let accepted = decoder.decode(packet).unwrap().is_ok();
	let output = decoder.receive().unwrap().map(|output| output.samples);
	assert_eq!(output.is_some(), accepted, "one output per accepted packet");
	assert!(decoder.receive().unwrap().is_none());
	if let Some(output) = &output {
		assert_eq!(output.len(), samples);
		assert!(output.iter().all(|sample| sample.is_finite()));
	}
	output
}

/// Samples in every output of a vector's decoder.
fn output_len(decoder: &mut Box<dyn Backend>, packet: &[u8]) -> usize {
	decoder.decode(packet).unwrap().unwrap();
	decoder.receive().unwrap().unwrap().samples.len()
}

fn described(profile: u8, rate: u32, channels: u32, description: &[u8]) -> AudioConfig {
	let mut catalog = AudioConfig::new(hang::catalog::AAC { profile }, rate, channels);
	catalog.description = Some(bytes::Bytes::copy_from_slice(description));
	catalog
}

/// Hostile access units (AAC has no checksum, so every one reaches the parser) never panic,
/// never end the decoder, never change the output's shape, and never cost an intact packet its
/// output.
async fn hostile_access_units(seed: u64, rounds: u64) {
	let mut random = Random::new(seed);
	for name in VECTORS {
		let (config, packets) = fixture(name).await;
		let mut decoder = open(&config);
		let samples = output_len(&mut decoder, &packets[0]);
		let mut accepted = 0;
		for round in 0..rounds {
			let good = &packets[random.below(packets.len())];
			let mut hostile = good.to_vec();
			match round % 5 {
				// Cut short.
				0 => hostile.truncate(random.below(good.len())),
				// Random bytes.
				1 => hostile.iter_mut().for_each(|byte| *byte = random.below(256) as u8),
				// Another packet's tail spliced on.
				2 => {
					let other = &packets[random.below(packets.len())];
					hostile.truncate(random.below(good.len()));
					hostile.extend_from_slice(&other[random.below(other.len())..]);
				}
				// Flipped bits, often early, where the side information lies.
				_ => {
					let span = if round % 2 == 0 { good.len().min(24) } else { good.len() };
					for _ in 0..1 + random.below(8) {
						let bit = random.below(span * 8);
						hostile[bit / 8] ^= 0x80 >> (bit % 8);
					}
				}
			}
			accepted += usize::from(submit(&mut decoder, &hostile, samples).is_some());
			assert!(
				submit(&mut decoder, good, samples).is_some(),
				"{name}: round {round} cost the intact packet after it"
			);
		}
		assert!(accepted > 0, "{name}: every hostile packet was refused");
	}
}

#[tokio::test(start_paused = true)]
async fn survives_hostile_access_units() {
	hostile_access_units(1, 20).await;
}

/// Every truncation of a packet is refused or decodes to the same shape.
#[tokio::test(start_paused = true)]
async fn survives_every_truncation() {
	for name in ["aac-speech", "aac-he-v2"] {
		let (config, packets) = fixture(name).await;
		let mut decoder = open(&config);
		let good = &packets[2];
		let samples = output_len(&mut decoder, good);
		for len in 0..good.len() {
			submit(&mut decoder, &good[..len], samples);
		}
		assert!(submit(&mut decoder, &[], samples).is_none(), "{name}");
		assert!(submit(&mut decoder, good, samples).is_some(), "{name}");
	}
}

/// A packet past the decoder input buffer is refused unread, and one full of elements the config
/// doesn't have costs a bounded amount of work.
#[tokio::test(start_paused = true)]
async fn refuses_an_oversized_or_flooded_access_unit() {
	for (name, channels) in [("aac-48000-stereo", 2), ("aac-surround", 6), ("aac-he-v1", 2)] {
		let (config, packets) = fixture(name).await;
		let mut decoder = open(&config);
		let samples = output_len(&mut decoder, &packets[0]);
		assert!(submit(&mut decoder, &vec![0; channels * MAX_CHANNEL_BYTES + 1], samples).is_none());
		// Silent 29-bit single channel elements back to back, the cheapest to code, then the end.
		let mut flood = vec![0; channels * MAX_CHANNEL_BYTES];
		let end = (flood.len() * 8 - 3) / 29 * 29;
		for bit in end..end + 3 {
			flood[bit / 8] |= 0x80 >> (bit % 8);
		}
		assert!(submit(&mut decoder, &flood, samples).is_none());
		assert!(submit(&mut decoder, &packets[0], samples).is_some(), "{name}");
	}
}

/// Bad AudioSpecificConfigs are refused at open; one that opens has the shape it declares and
/// survives any packet.
async fn hostile_configs(seed: u64, rounds: u64) {
	let mut random = Random::new(seed);
	let (_, packets) = fixture("aac-he-v1").await;
	let valid: [&[u8]; 7] = [
		&[0x12, 0x08],
		&[0x11, 0xB0],
		&[0x11, 0xB8],
		&[0x2B, 0x11, 0x88, 0x00],
		&[0xEB, 0x09, 0x88],
		&[0x13, 0x08, 0x56, 0xE5, 0x9D, 0x48, 0x80],
		&[0x17, 0x80, 0x56, 0x22, 0x08],
	];
	let mut opened = 0;
	for round in 0..rounds {
		let description: Vec<u8> = match round % 3 {
			0 => (0..random.below(24)).map(|_| random.below(256) as u8).collect(),
			_ => {
				let mut bytes = valid[random.below(valid.len())].to_vec();
				for _ in 0..1 + random.below(3) {
					let bit = random.below(bytes.len() * 8);
					bytes[bit / 8] ^= 0x80 >> (bit % 8);
				}
				if random.below(4) == 0 {
					bytes.truncate(random.below(bytes.len()));
				}
				bytes
			}
		};
		let catalog = described(2, 48_000, 2, &description);
		let Ok(mut decoder) = OxideavAac::open(&catalog) else {
			continue;
		};
		opened += 1;
		assert!(decoder.sample_rate() > 0);
		// Whatever the first packet decodes to, nothing after it changes shape.
		let channels = decoder.layout().channels() as usize;
		for packet in [&packets[0][..], &packets[1][..], &[0; 64]] {
			if decoder.decode(packet).unwrap().is_ok() {
				let output = decoder.receive().unwrap().unwrap();
				assert!(matches!(output.samples.len() / channels, 960 | 1024 | 1920 | 2048));
				assert!(output.samples.iter().all(|sample| sample.is_finite()));
			}
		}
	}
	assert!(opened > rounds / 30, "only {opened} mutated configs opened");
}

#[tokio::test(start_paused = true)]
async fn survives_hostile_configs() {
	hostile_configs(1, 300).await;
}

/// Mutates far more than a pull request's run, differently each time: a failure names its seed.
#[tokio::test(start_paused = true)]
#[ignore = "deep randomized sweep; run by just rs audio-sweep"]
async fn hostile_sweep() {
	let seed = u64::from(rand::random::<u32>());
	println!("seed {seed}");
	hostile_access_units(seed, 5_000).await;
	hostile_configs(seed, 50_000).await;
}

/// What this backend opens, by the shape it decodes to.
#[test]
fn configs_name_their_shape() {
	let shape = |description: &[u8]| {
		OxideavAac::open(&described(2, 1, 1, description)).map(|decoder| (decoder.sample_rate(), decoder.layout()))
	};
	for (configuration, layout) in [
		(1, Layout::Mono),
		(2, Layout::Stereo),
		(3, Layout::ThreePointZero),
		(4, Layout::FourPointZero),
		(5, Layout::FivePointZero),
		(6, Layout::FivePointOne),
		(7, Layout::SevenPointOne),
	] {
		assert_eq!(shape(&[0x11, 0x80 | configuration << 3]).unwrap(), (48_000, layout));
	}
	// HE-AAC v1 and v2, explicit (whole, then one bit short, as GPAC writes it) and
	// backward-compatible.
	assert_eq!(shape(&[0x2B, 0x11, 0x88, 0x00]).unwrap(), (48_000, Layout::Stereo));
	assert_eq!(shape(&[0x2B, 0x11, 0x88]).unwrap(), (48_000, Layout::Stereo));
	assert_eq!(shape(&[0xEB, 0x09, 0x88]).unwrap(), (48_000, Layout::Stereo));
	assert_eq!(
		shape(&[0x13, 0x10, 0x56, 0xE5, 0x98]).unwrap(),
		(48_000, Layout::Stereo)
	);
	assert_eq!(
		shape(&[0x13, 0x08, 0x56, 0xE5, 0x9D, 0x48, 0x80]).unwrap(),
		(48_000, Layout::Stereo)
	);
	// AAC Main, a program config element, and a reserved configuration.
	for refused in [&[0x09, 0x90][..], &[0x11, 0x80, 0x00], &[0x11, 0xC0], &[0x11]] {
		assert!(matches!(shape(refused), Err(Error::Unsupported(_))), "{refused:02x?}");
	}
}

/// Under a config that declares SBR, packets carrying none keep the output's shape, before the
/// first SBR payload and after.
#[tokio::test(start_paused = true)]
async fn sbr_configs_keep_their_shape_without_sbr() {
	let silence = silence(1, false);
	let (he, packets) = fixture("aac-he-v2").await;
	let mut decoder = open(&he);
	for packet in [&silence[..], &packets[0], &silence] {
		assert!(submit(&mut decoder, packet, 2048 * 2).is_some());
	}
	// Parametric stereo in a track that declares only mono SBR plays its mono.
	let mut decoder = open(&described(5, 48_000, 1, &[0x2B, 0x09, 0x88, 0x00]));
	assert_eq!(decoder.layout(), Layout::Mono);
	for packet in &packets[..4] {
		assert!(submit(&mut decoder, packet, 2048).is_some());
	}
}

/// SBR a config never declared can't change the opened shape, so every packet plays its core,
/// from the first and across a reset.
#[tokio::test(start_paused = true)]
async fn undeclared_sbr_plays_its_core() {
	for name in ["aac-he-v1-adts", "aac-he-v2-adts"] {
		let (config, packets) = fixture(name).await;
		let mut decoder = open(&config);
		let samples = 1024 * config.channel_count as usize;
		for _ in 0..2 {
			for packet in &packets {
				assert!(submit(&mut decoder, packet, samples).is_some(), "{name}");
			}
			decoder.reset().unwrap();
		}
	}
}

/// Catalogs without a description carry ADTS headers, which must agree with them.
#[tokio::test(start_paused = true)]
async fn strips_adts_headers() {
	let catalog = AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
	let (_, packets) = fixture("aac-48000-stereo").await;
	let raw = &packets[1];
	let header = |channels: u8| {
		let len = raw.len() + 7;
		[
			0xFF,
			0xF1,
			0x40 | 3 << 2,
			channels << 6 | (len >> 11) as u8,
			(len >> 3) as u8,
			(len << 5) as u8 | 0x1F,
			0xFC,
		]
	};
	let mut decoder = open(&catalog);
	assert!(submit(&mut decoder, &[&header(2)[..], raw].concat(), 2048).is_some());
	assert!(submit(&mut decoder, raw, 2048).is_none());
	assert!(submit(&mut decoder, &[&header(1)[..], raw].concat(), 2048).is_none());
}
