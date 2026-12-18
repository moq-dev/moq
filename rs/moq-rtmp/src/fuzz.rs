//! Test support, enabled by the `_fuzz` feature: fuzz target bodies for the RTMP glue around
//! [`kodecs_rtmp`], plus their seeds.
//!
//! `kodecs-rtmp` fuzzes its own handshake, chunk stream, AMF0, and session state machines. These
//! targets cover what this crate adds: `rtmp_publish` plays a hostile encoder against
//! [`Request::handshake`](crate::Request::handshake) and [`Publish::accept`](crate::Publish::accept)
//! on kio's simulated clock, re-wrapping its media as FLV tags into moq-mux's importer;
//! `rtmp_tags` splits hostile FLV bytes into tags as the play path does; and `rtmp_receive`
//! checks the ingest rate limiter's token bucket against its contract.
//!
//! Each body runs under [`moq_mux::fuzz::run`], whose heap bound fails an input whose work grows
//! faster than its length. The bodies live here rather than in the root `fuzz/` package's shims
//! so the tests below replay them on stable.
//!
//! It tracks the crate's internals, so it can change in any release. See `fuzz/README.md` for the
//! workflow.

use std::time::Duration;

use kio::clock::sim;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub use moq_mux::fuzz::{Counting, run};

/// One fuzz target body: it returns whether the input was accepted, which is what [`seeds`] is
/// checked against.
pub type Target = fn(&[u8]) -> bool;

/// Every target, keyed by the name of its `fuzz/fuzz_targets/moq-rtmp/<name>.rs` shim.
pub const TARGETS: &[(&str, Target)] = &[
	("rtmp_publish", rtmp_publish),
	("rtmp_tags", rtmp_tags),
	("rtmp_receive", rtmp_receive),
];

/// The seed of the simulated runtime: the input alone picks the schedule, so a failure replays.
const SEED: u64 = 0;

/// What the server and client buffer between them, as a socket's would.
const PIPE: usize = 64 * 1024;

/// A hostile encoder publishing to the gateway: a split byte, then its side of the connection,
/// handshake included.
///
/// The bytes go out in reads of up to `split * 16` bytes, as a socket delivers them, one
/// millisecond apart, or all at once when the split is zero. A publish request is accepted into
/// an origin and pumped into moq-mux's FLV importer until the encoder hangs up; a play request is
/// dropped. Returns whether the encoder reached publishing and the publish ended cleanly.
pub fn rtmp_publish(data: &[u8]) -> bool {
	let Some((&split, input)) = data.split_first() else {
		return false;
	};
	let input = input.to_vec();
	sim::run_seeded(SEED, async move {
		let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		let driver = sim::spawn(moq_net::clock::run(driver));
		let (client, server) = tokio::io::duplex(PIPE);
		let (mut replies, mut encoder) = tokio::io::split(client);

		// Whatever the gateway answers is read and dropped, so its writes never stall.
		let reader = sim::spawn(async move {
			let mut buffer = [0; 4096];
			while matches!(replies.read(&mut buffer).await, Ok(n) if n > 0) {}
		});
		let writer = sim::spawn(async move {
			for read in reads(split, &input) {
				if encoder.write_all(read).await.is_err() {
					return;
				}
				if split != 0 {
					kio::clock::sleep(Duration::from_millis(1)).await;
				}
			}
			let _ = encoder.shutdown().await;
		});

		let peer = "127.0.0.1:1935".parse().expect("a fixed address");
		let accepted = match crate::Request::handshake(server, peer).await {
			Ok(Some(crate::Request::Publish(publish))) => {
				let mut import = crate::Import::new(&origin, moq_net::Path::from_static("fuzz"));
				import.ingest.linger = Duration::ZERO;
				publish.accept(import).await.is_ok()
			}
			Ok(Some(crate::Request::Play(_)) | None) | Err(_) => false,
		};

		writer.abort();
		reader.abort();
		driver.abort();
		accepted
	})
}

/// Split `input` into reads of up to `split * 16` bytes each, drawn from a fixed sequence, or
/// one read when `split` is zero.
fn reads(split: u8, mut input: &[u8]) -> impl Iterator<Item = &[u8]> {
	// Never zero, which xorshift would never leave.
	let mut state = u32::from(split) | 0x100;
	std::iter::from_fn(move || {
		if input.is_empty() {
			return None;
		}
		let length = match split {
			0 => input.len(),
			split => {
				state ^= state << 13;
				state ^= state >> 17;
				state ^= state << 5;
				(1 + state as usize % (usize::from(split) * 16)).min(input.len())
			}
		};
		let (read, rest) = input.split_at(length);
		input = rest;
		Some(read)
	})
}

/// FLV bytes split back into tags, as the play path forwards an export to a player: a selector
/// byte, then the bytes.
///
/// An even selector feeds the bytes as an FLV stream, in reads its upper bits size. An odd one
/// reads them as messages (a tag type, a big-endian `u32` timestamp, a big-endian `u16` length,
/// and the body), frames each with [`flv::tag`](crate::flv::tag) after
/// [`flv::file_header`](crate::flv::file_header), and checks that the reader gives back exactly
/// those messages, whatever the read sizes.
pub fn rtmp_tags(data: &[u8]) -> bool {
	use crate::flv::{TagReader, file_header, tag};

	let Some((&selector, data)) = data.split_first() else {
		return false;
	};
	let size = usize::from(selector >> 1).max(1);

	if selector & 1 == 0 {
		let mut reader = TagReader::new();
		let mut bodies = 0;
		for chunk in data.chunks(size) {
			reader.push(chunk);
			loop {
				match reader.next() {
					Ok(Some(tag)) => bodies += tag.body.len(),
					Ok(None) => break,
					Err(_) => return false,
				}
			}
		}
		assert!(
			bodies <= data.len(),
			"{bodies} body bytes read from {} input bytes",
			data.len()
		);
		return true;
	}

	let mut messages = Vec::new();
	let mut rest = data;
	while let Some((&[kind, t0, t1, t2, t3, l0, l1], after)) = rest.split_first_chunk::<7>() {
		let length = usize::from(u16::from_be_bytes([l0, l1])).min(after.len());
		let (body, after) = after.split_at(length);
		messages.push((kind, u32::from_be_bytes([t0, t1, t2, t3]), body));
		rest = after;
	}

	let mut stream = file_header().to_vec();
	for &(kind, timestamp, body) in &messages {
		stream.extend_from_slice(&tag(kind, timestamp, body));
	}
	let mut reader = TagReader::new();
	let mut read = Vec::new();
	for chunk in stream.chunks(size) {
		reader.push(chunk);
		while let Some(tag) = reader.next().expect("a framed stream reads back") {
			read.push(tag);
		}
	}
	assert_eq!(read.len(), messages.len(), "the reader lost or invented a tag");
	for (tag, (kind, timestamp, body)) in read.iter().zip(&messages) {
		assert_eq!((tag.tag_type, tag.timestamp, &tag.body[..]), (*kind, *timestamp, *body));
	}
	true
}

/// The ingest rate limiter's token bucket driven by operations: see
/// [`receive::fuzz`](crate::receive::fuzz).
pub fn rtmp_receive(data: &[u8]) -> bool {
	crate::receive::fuzz(data)
}

/// One input to start a target from.
pub struct Seed {
	/// The target it feeds, a key of [`TARGETS`].
	pub target: &'static str,
	/// The input, selector bytes included.
	pub data: Vec<u8>,
}

/// Publishers' sides of a connection, handshake included: see `fuzz/publishers/README.md`.
const PUBLISHERS: &[&[u8]] = &[
	include_bytes!("../fuzz/publishers/ffmpeg.bin"),
	include_bytes!("../fuzz/publishers/enhanced.bin"),
];

/// The starting corpus: real and scripted publishers, framed tags, and rate caps.
///
/// Every seed is accepted, so the fuzzer starts from inputs that reach publishing.
pub fn seeds() -> Vec<Seed> {
	let mut seeds = Vec::new();

	// Each publisher in small reads and in larger ones.
	for publisher in PUBLISHERS {
		for split in [1, 4] {
			seeds.push(Seed {
				target: "rtmp_publish",
				data: [&[split][..], publisher].concat(),
			});
		}
	}

	// An AVC sequence header and keyframe, then AAC, as messages and as a framed stream.
	let messages: &[(u8, u32, &[u8])] = &[
		(9, 0, &[0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x42, 0xc0, 0x1f]),
		(8, 0, &[0xaf, 0x00, 0x12, 0x10]),
		(
			9,
			33,
			&[0x17, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x65, 0x88],
		),
		(8, 0x0100_0000, &[0xaf, 0x01, 0xde, 0xad]),
	];
	let mut encoded = vec![1];
	let mut stream = crate::flv::file_header().to_vec();
	for &(kind, timestamp, body) in messages {
		encoded.push(kind);
		encoded.extend_from_slice(&timestamp.to_be_bytes());
		encoded.extend_from_slice(&(body.len() as u16).to_be_bytes());
		encoded.extend_from_slice(body);
		stream.extend_from_slice(&crate::flv::tag(kind, timestamp, body));
	}
	seeds.push(Seed {
		target: "rtmp_tags",
		data: encoded.clone(),
	});
	encoded[0] = 7 << 1 | 1;
	seeds.push(Seed {
		target: "rtmp_tags",
		data: encoded,
	});
	for selector in [0, 5 << 1] {
		seeds.push(Seed {
			target: "rtmp_tags",
			data: [&[selector][..], &stream].concat(),
		});
	}

	seeds.extend(crate::receive::seeds().into_iter().map(|data| Seed {
		target: "rtmp_receive",
		data,
	}));

	seeds
}

#[cfg(test)]
mod tests {
	use super::*;

	#[global_allocator]
	static ALLOCATOR: Counting = Counting;

	fn target(name: &str) -> Target {
		TARGETS
			.iter()
			.find(|(target, _)| *target == name)
			.unwrap_or_else(|| panic!("no such target: {name}"))
			.1
	}

	/// Every seed is accepted within the bound, and every target has one, so the fuzzer starts
	/// past the first refusal.
	#[test]
	fn seeds_are_accepted() {
		let seeds = seeds();
		for (name, _) in TARGETS {
			assert!(seeds.iter().any(|seed| seed.target == *name), "no seed for {name}");
		}
		for (index, seed) in seeds.iter().enumerate() {
			assert!(
				run(target(seed.target), &seed.data),
				"{} seed {index} refused",
				seed.target
			);
		}
	}

	/// Replay the inputs committed under `fuzz/regressions/`, so a bug the fuzzer found stays
	/// fixed on the stable toolchain, in the suite CI already runs.
	#[test]
	fn regressions() {
		let root =
			std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
				.join("fuzz/regressions");

		for (name, target) in TARGETS {
			let dir = root.join(name);
			// Skip only a missing directory, so an unreadable one fails instead of passing empty.
			if !dir.try_exists().expect("could not check the regression directory") {
				continue;
			}
			let entries = std::fs::read_dir(&dir).expect("could not read the regression directory");
			for entry in entries {
				let path = entry.expect("could not read the regression directory").path();
				let data = std::fs::read(&path).expect("could not read a regression input");
				run(*target, &data);
			}
		}
	}
}
