//! AES-128-GCM throughput for grouped frames and datagrams through the public API.
//!
//! Run with `cargo bench -p moq-e2ee --bench protect`.

use moq_e2ee::credential::{Config, Key};
use moq_e2ee::{Credential, Profile};

const GROUPED: [u8; 1024] = [0; 1024];
const OPUS: [u8; 160] = [0; 160];

fn credential() -> Credential {
	let key = Key {
		kid: 0,
		secret: [0x11; 32],
	};
	Credential::new(Config::new(Profile::E2ee01, "bench", key)).unwrap()
}

/// Each producer is its own publisher instance.
fn broadcast() -> moq_e2ee::broadcast::Producer {
	let generation = credential().produce("bench.hang", None).unwrap();
	moq_e2ee::broadcast::Producer::new(moq_net::broadcast::Info::new().produce(), generation)
}

mod protect {
	use std::time::Duration;

	use moq_e2ee::datagram::Datagram;
	use moq_e2ee::group::Frame;
	use moq_net::Timestamp;
	use swole::bench;

	use super::{GROUPED, OPUS, broadcast};

	/// A track producer and the millisecond its next group starts at.
	struct Track {
		producer: moq_e2ee::track::Producer,
		ms: u64,
	}

	fn track() -> Track {
		// Advancing timestamps plus a zero max age leave only the newest group fresh.
		let info = moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(Duration::ZERO);
		let producer = broadcast().create_track("video", info).unwrap().unwrap();
		Track { producer, ms: 0 }
	}

	/// One frame per group, so every call derives the group's key.
	#[bench(setup = track, bytes = GROUPED.len())]
	fn grouped_1k(track: &mut Track) {
		track.ms += 1;
		let at = Timestamp::from_millis(track.ms).unwrap();
		let frame = Frame::new(at, bytes::Bytes::from_static(&GROUPED));
		let group = track.producer.append_group(frame).unwrap();
		group.finish().unwrap();
	}

	/// A datagram producer, the microsecond its last datagram carried, and the step to the next.
	struct Datagrams {
		producer: moq_e2ee::datagram::Producer,
		us: u64,
		step: u64,
	}

	fn datagrams(step: u64) -> Datagrams {
		let info = moq_net::datagram::Info::default().with_timescale(moq_net::Timescale::MICRO);
		let producer = broadcast().create_datagrams("audio", info).unwrap().unwrap();
		Datagrams { producer, us: 0, step }
	}

	fn write(datagrams: &mut Datagrams) {
		datagrams.us += datagrams.step;
		let at = Timestamp::from_micros(datagrams.us).unwrap();
		datagrams
			.producer
			.write(Datagram::new(at, bytes::Bytes::from_static(&OPUS)))
			.unwrap()
	}

	/// 20 ms Opus packets: a run of timestamps covers many, so most reuse the run's key.
	fn opus() -> Datagrams {
		datagrams(20_000)
	}

	#[bench(setup = opus, bytes = OPUS.len())]
	fn datagram_opus160(datagrams: &mut Datagrams) {
		write(datagrams)
	}

	/// Each datagram lands in a run of its own, past any key shift up to 24, so every one
	/// derives a key: the cost a shift amortizes.
	fn rekey() -> Datagrams {
		datagrams(1 << 24)
	}

	#[bench(setup = rekey, bytes = OPUS.len())]
	fn datagram_opus160_rekey(datagrams: &mut Datagrams) {
		write(datagrams)
	}
}

fn main() {
	swole::main();
}
