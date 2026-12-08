//! One connection pair per QUIC stack, the client uploading to the server, behind one interface
//! the simulator drives on its virtual clock

use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rand::{RngExt, SeedableRng, rngs::StdRng};

use crate::observe::Observed;

mod kuic;
mod noq;
mod quinn;

/// A datagram one side sends
pub struct Outgoing {
	pub from: Side,
	pub data: Vec<u8>,
	/// Whether it was sent ECN-capable, so a bottleneck may mark it CE
	pub ect: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
	/// Opens the streams and sends the media or bulk data
	Client,
	Server,
}

/// What the server read by `at`: stream `stream` (by the client's open order) now holds `total`
/// bytes in order
#[derive(Debug, Clone, Copy)]
pub struct Read {
	pub at: Duration,
	pub stream: u64,
	pub total: u64,
}

/// A connection the stack itself closed, with its reason, which the scorecard reports
#[derive(Debug, Clone, PartialEq)]
pub struct Lost(pub String);

/// The sender's congestion state
#[derive(Debug, Clone, Copy, Default)]
pub struct Stats {
	pub rtt: Duration,
	pub cwnd: u64,
	/// Bytes per second, where the controller estimates it
	pub bandwidth: Option<u64>,
	/// Where the controller has a ProbeRTT and the bench can see it
	pub probe_rtt_entries: Option<u64>,
	/// Redundant bytes sent to probe bandwidth, for a stack that probes natively
	pub probe_bytes: Option<u64>,
}

/// A client and server of one stack, connected across the simulator
///
/// Every time is virtual: the [`Duration`] since the run's epoch.
pub trait Pair {
	/// Hands `to` a datagram arriving at `now`, marked CE by the bottleneck if `ce`
	fn receive(&mut self, to: Side, now: Duration, data: &[u8], ce: bool);
	/// Runs both sides' timers and events due by `now`, reads whatever arrived on the server,
	/// and collects every datagram either side may send now, or fails once either side lost the
	/// connection
	fn poll(&mut self, now: Duration, out: &mut Vec<Outgoing>, reads: &mut Vec<Read>) -> Result<(), Lost>;
	/// The earliest time either side next needs [`Self::poll`]
	fn timeout(&mut self) -> Option<Duration>;
	/// Whether both sides finished the handshake
	fn established(&mut self) -> bool;
	/// Opens the client's next unidirectional stream, numbered from 0
	fn open(&mut self) -> u64;
	/// Queues as much of `data` as the stream's send buffer takes, returning how much
	fn write(&mut self, stream: u64, data: &[u8]) -> usize;
	fn finish(&mut self, stream: u64);
	/// Abandons what the stream has not delivered, as a media sender expiring a group does;
	/// nothing once the peer has all of it
	fn reset(&mut self, stream: u64);
	fn stats(&mut self) -> Stats;
	/// Probes toward `bytes_per_second` while application-limited, where the stack can
	fn set_probe_target(&mut self, bytes_per_second: u64);
}

/// Every stack and controller the bench compares
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
	/// kuic's KBR (MoQ's default), natively probing toward the top rung where a workload has one
	KuicKbr {
		probe: bool,
	},
	/// kuic's KBR entering every due ProbeRTT, as the draft does
	KuicKbrNoSkip,
	/// kuic's KBR reporting BBR.max_bw without the application-limited aged estimate
	KuicKbrNoAged,
	/// kuic's vanilla draft-07 BBR3, without any of KBR's live-media extensions
	KuicBbr3,
	KuicCubic,
	NoqBbr3,
	NoqCubic,
	QuinnCubic,
	QuinnBbr,
}

impl Variant {
	/// Every variant, in report order; probing is set per workload
	pub const ALL: [Variant; 9] = [
		Variant::KuicKbr { probe: false },
		Variant::KuicKbrNoSkip,
		Variant::KuicKbrNoAged,
		Variant::KuicBbr3,
		Variant::KuicCubic,
		Variant::NoqBbr3,
		Variant::NoqCubic,
		Variant::QuinnCubic,
		Variant::QuinnBbr,
	];

	pub fn label(self) -> &'static str {
		match self {
			Variant::KuicKbr { probe: false } => "kuic KBR",
			Variant::KuicKbr { probe: true } => "kuic KBR + probe",
			Variant::KuicKbrNoSkip => "kuic KBR, ProbeRTT skip off",
			Variant::KuicKbrNoAged => "kuic KBR, aged estimate off",
			Variant::KuicBbr3 => "kuic BBR3",
			Variant::KuicCubic => "kuic CUBIC",
			Variant::NoqBbr3 => "noq 1.3.5 BBR3",
			Variant::NoqCubic => "noq 1.3.5 CUBIC",
			Variant::QuinnCubic => "quinn 0.11 CUBIC",
			Variant::QuinnBbr => "quinn 0.11 BBRv1",
		}
	}

	/// Connects a pair whose randomness, controller included, all comes from `seed`
	pub fn connect(self, seed: u64, epoch: std::time::Instant) -> Box<dyn Pair> {
		let seeds = Seeds::new(seed);
		match self {
			Variant::KuicKbr { .. } => kuic::Pair::connect(epoch, seeds, kuic::Congestion::Kbr(Ablation::None)),
			Variant::KuicKbrNoSkip => kuic::Pair::connect(epoch, seeds, kuic::Congestion::Kbr(Ablation::NoSkip)),
			Variant::KuicKbrNoAged => kuic::Pair::connect(epoch, seeds, kuic::Congestion::Kbr(Ablation::NoAged)),
			Variant::KuicBbr3 => kuic::Pair::connect(epoch, seeds, kuic::Congestion::Bbr3),
			Variant::KuicCubic => kuic::Pair::connect(epoch, seeds, kuic::Congestion::Cubic),
			Variant::NoqBbr3 => noq::Pair::connect(epoch, seeds, true),
			Variant::NoqCubic => noq::Pair::connect(epoch, seeds, false),
			Variant::QuinnCubic => quinn::Pair::connect(epoch, seeds, false),
			Variant::QuinnBbr => quinn::Pair::connect(epoch, seeds, true),
		}
	}
}

/// Which KBR extension kuic turns off
#[derive(Debug, Clone, Copy)]
pub enum Ablation {
	None,
	NoSkip,
	NoAged,
}

/// The seeds one pair draws from
pub struct Seeds {
	pub client: [u8; 32],
	pub server: [u8; 32],
	/// For a vendored controller, which the endpoint's seed does not reach
	pub controller: u64,
}

impl Seeds {
	fn new(seed: u64) -> Self {
		let mut rng = StdRng::seed_from_u64(seed);
		Self {
			client: rng.random(),
			server: rng.random(),
			controller: rng.random(),
		}
	}
}

pub const CLIENT: SocketAddr = SocketAddr::new(std::net::IpAddr::V6(Ipv6Addr::LOCALHOST), 44433);
pub const SERVER: SocketAddr = SocketAddr::new(std::net::IpAddr::V6(Ipv6Addr::LOCALHOST), 4433);
pub const SERVER_NAME: &str = "localhost";

/// Flow-control windows no workload reaches, so only congestion control limits a sender: a
/// CUBIC flow filling a 64x BDP queue at 200 ms holds about 6.4 MB in flight
pub const WINDOW: u64 = 64 << 20;

/// Every datagram is sent alone, never as a GSO batch, so the bottleneck queues each one
pub const MAX_DATAGRAMS: usize = 1;

/// A self-signed Ed25519 certificate for [`SERVER_NAME`]
///
/// Ed25519 signatures are deterministic and fixed in size, so every handshake has the same
/// datagram sizes and a seed replays the same timeline. ECDSA's vary by a byte or two.
pub fn certificate() -> (
	rustls::pki_types::CertificateDer<'static>,
	rustls::pki_types::PrivateKeyDer<'static>,
) {
	let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).expect("Ed25519 key");
	let cert = rcgen::CertificateParams::new(vec![SERVER_NAME.into()])
		.expect("certificate params")
		.self_signed(&key)
		.expect("self-signed certificate");
	(
		cert.der().clone(),
		rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
	)
}

/// rustls' ring provider, for the stacks that bring their own TLS
///
/// Deprecated only for lacking post-quantum key exchange, which congestion control never sees.
#[allow(deprecated)]
pub fn ring() -> Arc<rustls::crypto::CryptoProvider> {
	Arc::new(rustls::crypto::ring::default_provider())
}

/// Adds the bytes a lease or chunk read to `stream`'s running total
pub fn record(
	totals: &mut std::collections::BTreeMap<u64, u64>,
	reads: &mut Vec<Read>,
	at: Duration,
	stream: u64,
	bytes: usize,
) {
	if bytes == 0 {
		return;
	}
	let total = totals.entry(stream).or_default();
	*total += bytes as u64;
	reads.push(Read {
		at,
		stream,
		total: *total,
	});
}

/// Reads an [`Observed`] counter
pub fn load(counter: &AtomicU64) -> u64 {
	counter.load(Ordering::Relaxed)
}

/// Shared by the vendored controllers' adapters
pub fn observed() -> Arc<Observed> {
	Arc::default()
}
