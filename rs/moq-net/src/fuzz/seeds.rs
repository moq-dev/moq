//! The seed corpus: inputs every fuzz target is known to decode.

use super::*;

/// A generated fuzzer input.
pub struct Seed {
	/// The target whose corpus it belongs in.
	pub target: &'static str,
	/// The dispatch arm it aims at. Only the tests use this, to check that no arm is
	/// left with nothing that reaches it.
	pub kind: u8,
	/// The bytes to feed the target.
	pub data: Vec<u8>,
}

/// The inputs the fuzzer starts from: every (version, type) pair the dispatch knows,
/// bodied with byte patterns that decode as small valid fields.
///
/// Generated rather than committed so the corpus follows the dispatch instead of
/// rotting next to it. `just rs fuzz` writes these out before each run; the tests
/// in `src/fuzz/tests.rs` replay them.
pub fn seeds() -> Vec<Seed> {
	// Each is a small valid varint (and an empty or short string): 0x10 additionally
	// opens the IETF group header's flag range, and 0x02 its FETCH_TYPE range, neither
	// of which the others reach.
	const FILLS: &[u8] = &[0x00, 0x01, 0x02, 0x10];
	const LENGTHS: std::ops::RangeInclusive<u8> = 0..=6;

	let mut seeds = Vec::new();

	// Two body framings per type, because only the control messages carry a size
	// prefix: the stream headers, datagrams, and parameter maps are read raw.
	for version in 0..LITE_VERSIONS.len() as u8 {
		for kind in 0..LITE_KINDS {
			for fill in FILLS {
				for len in LENGTHS {
					let body = std::iter::repeat_n(*fill, len as usize);

					// A one-byte varint size prefix covers anything this small.
					let mut prefixed = vec![version, kind, len];
					prefixed.extend(body.clone());
					seeds.push(Seed {
						target: "lite",
						kind,
						data: prefixed,
					});

					let mut raw = vec![version, kind];
					raw.extend(body);
					seeds.push(Seed {
						target: "lite",
						kind,
						data: raw,
					});
				}
			}
		}
	}

	for &(kind, body) in TYPED_LITE_SEEDS {
		let mut data = vec![(LITE_VERSIONS.len() - 1) as u8, kind];
		data.extend_from_slice(body);
		seeds.push(Seed {
			target: "lite",
			kind,
			data,
		});
	}

	for (selector, version) in ietf_versions() {
		for kind in 0..IETF_KINDS {
			for fill in FILLS {
				for len in LENGTHS {
					let body = std::iter::repeat_n(*fill, len as usize);

					let mut prefixed = vec![selector, kind];
					ietf_seed_length(&mut prefixed, version, u64::from(len));
					prefixed.extend(body.clone());
					seeds.push(Seed {
						target: "ietf",
						kind,
						data: prefixed,
					});

					let mut raw = vec![selector, kind];
					raw.extend(body);
					seeds.push(Seed {
						target: "ietf",
						kind,
						data: raw,
					});
				}
			}
		}
	}

	// SETUP has its own type prefix, which uniform bodies cannot synthesize.
	for (selector, version) in ietf_versions() {
		let outer = crate::Version::ietf(version);
		let parameters = ietf::Parameters::default().encode_bytes(version).unwrap();
		let mut data = vec![selector, IETF_SETUP_KIND];
		data.extend(crate::setup::Setup { parameters }.encode_bytes(outer).unwrap());
		seeds.push(Seed {
			target: "ietf",
			kind: IETF_SETUP_KIND,
			data,
		});
	}

	// The `moql` SETUP pair, framed as lite-01/02, also has its own type prefix.
	for (index, version) in LITE_VERSIONS.iter().enumerate() {
		let outer = crate::Version::lite(*version);
		let client = crate::setup::Client {
			versions: coding::Versions::from([outer.into()]),
			parameters: Default::default(),
		};
		let server = crate::setup::Server {
			version: outer.into(),
			parameters: Default::default(),
		};
		let (Ok(client), Ok(server)) = (client.encode_bytes(outer), server.encode_bytes(outer)) else {
			continue;
		};
		for (kind, message) in [(27, client), (28, server)] {
			let mut data = vec![index as u8, kind];
			data.extend(message);
			seeds.push(Seed {
				target: "lite",
				kind,
				data,
			});
		}
	}

	// FETCH is the one arm the sweep above cannot reach: its body ends in a parameter
	// count, and a uniform fill never lands a zero there. Build it from the encoder
	// instead, which also means a field change breaks the build rather than the seed.
	// Draft-22 dropped the joining forms, so each draft gets whichever layout it has.
	for (selector, version) in ietf_versions() {
		let fetch_types = [
			ietf::FetchType::AbsoluteJoining {
				subscriber_request_id: ietf::RequestId(0),
				group_id: 0,
			},
			ietf::FetchType::Filtered {
				namespace: crate::Path::from_static("a"),
				track: "b".into(),
				filter: ietf::Filter::Relative(1),
			},
		];
		let Some(encoded) = fetch_types.into_iter().find_map(|fetch_type| {
			let fetch = ietf::Fetch {
				authorization_token: None,
				request_id: ietf::RequestId(0),
				subscriber_priority: 128,
				group_order: ietf::GroupOrder::Ascending,
				fetch_type,
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
			};
			fetch.encode_bytes(version).ok()
		}) else {
			continue;
		};

		let mut data = vec![selector, 1];
		data.extend_from_slice(&encoded);
		seeds.push(Seed {
			target: "ietf",
			kind: 1,
			data,
		});
	}

	// A SUBSCRIBE_OK carrying LARGEST_OBJECT, whose value is two bare varints. A uniform
	// fill never lands a valid parameter count followed by a Location, so build it from
	// the encoder.
	for (selector, version) in ietf_versions() {
		let subscribe_ok = ietf::SubscribeOk {
			track_alias: 0,
			largest: Some(ietf::Location { group: 427, object: 0 }),
			properties: Default::default(),
		};

		let Ok(encoded) = subscribe_ok.encode_bytes(version) else {
			continue;
		};

		let mut data = vec![selector, 12];
		data.extend_from_slice(&encoded);
		seeds.push(Seed {
			target: "ietf",
			kind: 12,
			data,
		});
	}

	// Announce streams from our own encoder: routes sharing path heads and relay tails,
	// with retractions and updates moving the bases around.
	let mut announced = Vec::new();
	for n in 0..12u64 {
		let suffix = Path::new(&format!("pid{}/private/channel_{}/health-{n}", n % 3, n % 2)).unwrap();
		announced.push(Announced::Start(suffix, vec![100 + n % 3, 1 << 40, 1 << 41]));
		if n % 4 == 3 {
			announced.push(Announced::Update(n, vec![200, 1 << 41]));
		}
		if n % 5 == 4 {
			announced.push(Announced::End(n));
		}
		seeds.push(Seed {
			target: "announce",
			kind: 0,
			data: encode_announces(&announced, true),
		});
	}

	// One of each length tag in both codecs, plus the all-ones forms that only the
	// leading-ones codec accepts.
	for selector in 0..12u8 {
		for fill in [0x00u8, 0x01, 0x40, 0x80, 0xC0, 0xFE, 0xFF] {
			for len in 1..=9u8 {
				let mut data = vec![selector];
				data.extend(std::iter::repeat_n(fill, len as usize));
				seeds.push(Seed {
					target: "varint",
					kind: 0,
					data,
				});
			}
		}
	}

	for text in [
		"",
		"/",
		"//",
		"a",
		"a/b",
		"a/b/c",
		"a//b",
		"/a/b/",
		".",
		"..",
		"a/.",
		"a/..",
		"./a",
		"../a",
		"a\nb",
		"a/b\na/b",
		"a/b/c\na/b",
		"a/c\na/b",
		"c\na/b",
		"a\na/b",
		"a/..\na/b",
		"a/b\n",
		"\na/b",
		"a/b\n..",
		"a/b\n../..",
		"a/b/c\n.",
		"a/b\na/b/c",
	] {
		seeds.push(Seed {
			target: "path",
			kind: 0,
			data: text.as_bytes().to_vec(),
		});
	}

	// Length prefixes at and one past each cap, ahead of a body far too short for them, so
	// the fuzzer starts beside every rejection path instead of searching for its bound: a
	// moq-lite message's size (0xffff for most, a segment for ANNOUNCE_INIT) and a
	// moq-transport control message's length field.
	for (index, version) in LITE_VERSIONS.iter().enumerate() {
		for kind in 0..LITE_KINDS {
			let announce_init = <crate::lite::AnnounceInit as crate::lite::Message>::MAX_SIZE as u64;
			for size in limits(&[0xffff, announce_init]) {
				let mut data = vec![index as u8, kind];
				Encoder::new(&mut data, (*version).into()).varint(size).unwrap();
				data.extend_from_slice(&[0; 4]);
				seeds.push(Seed {
					target: "lite",
					kind,
					data,
				});
			}
		}
	}
	for (selector, version) in ietf_versions() {
		for kind in 0..IETF_KINDS {
			let mut prefix = vec![selector, kind];
			let cap = if kind == IETF_SETUP_KIND {
				Encoder::new(&mut prefix, version.into())
					.varint(crate::setup::SETUP)
					.unwrap();
				crate::setup::MAX_SETUP_SIZE as u64
			} else {
				ietf::message::MAX_CONTROL_MESSAGE_SIZE as u64
			};
			// Only a varint can declare a length past the cap.
			let lengths = [cap, cap + 1];
			let lengths = &lengths[..if version.varint_length() { 2 } else { 1 }];
			for &length in lengths {
				let mut data = prefix.clone();
				ietf_seed_length(&mut data, version, length);
				data.extend_from_slice(&[0; 4]);
				seeds.push(Seed {
					target: "ietf",
					kind,
					data,
				});
			}
		}
	}

	seeds.extend(ingest::seeds());
	seeds.extend(ingest::limit_seeds());
	seeds.extend(request::seeds());
	seeds.extend(session::seeds());

	seeds
}

/// Write a length without a body, so a seed can deliberately declare too much.
fn ietf_seed_length(data: &mut Vec<u8>, version: ietf::Version, length: u64) {
	if version.varint_length() {
		Encoder::new(data, version.into()).varint(length).unwrap();
	} else {
		data.extend_from_slice(&u16::try_from(length).unwrap().to_be_bytes());
	}
}
