//! Splitting one UDP socket between QUIC, the WebRTC media path, and SRT.
//!
//! Datagrams are classified by their first byte, per RFC 7983's partition, which QUIC
//! fills as long as its fixed bit is set: every endpoint served through this must
//! turn QUIC-bit greasing (RFC 9287) off. SRT overlaps every range, so only an SRT
//! caller's handshake request is told apart, by its whole header; the rest of an SRT
//! session follows the pin its listener takes once the handshake completes.
//! [`Flows`] pins a remote address to a stack regardless of what it sends, and
//! [`Queue`] buffers one stack's datagrams with a per-source share.
//!
//! [`Demux`] puts them together for one listening port. Each of its sockets runs a
//! [`Listener`] over what it receives, which leaves QUIC to the endpoint and copies the rest
//! to the [`WebRtc`] or [`Srt`] feed an embedder hands its stack. The feeds answer through
//! the same sockets, each behind the [`Socket`] its runtime implements. None of it touches a
//! runtime, so the tokio and io_uring listeners run the same rules.

use std::{
	collections::{HashMap, VecDeque},
	net::SocketAddr,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
};

use arc_swap::ArcSwap;

mod feed;

pub use feed::{Datagram, Demux, Listener, Socket, Srt, WebRtc};

/// What a datagram carries, judged by its first byte and, for STUN, its attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
	/// A QUIC packet: the fixed bit is set, in a long (192 to 255) or short (64 to 127) header.
	Quic,
	/// ICE: a STUN Binding request carrying USERNAME (a connectivity check), or a
	/// Binding response, which answers a request only the WebRTC agent sends from
	/// this port, since a full ICE agent needs its own checks answered.
	Ice,
	/// Any other STUN message, such as a public Binding query or an indication.
	Stun,
	/// A DTLS record (20 to 63).
	Dtls,
	/// An RTP or RTCP packet (128 to 191).
	Rtp,
	/// An SRT caller's handshake request, which starts like RTP.
	Srt,
	/// Nothing this socket serves, including an empty datagram.
	Unknown,
}

const STUN_HEADER: usize = 20;
const STUN_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
const STUN_BINDING_REQUEST: [u8; 2] = [0x00, 0x01];
const STUN_BINDING_SUCCESS: [u8; 2] = [0x01, 0x01];
const STUN_BINDING_ERROR: [u8; 2] = [0x01, 0x11];
const STUN_USERNAME: u16 = 0x0006;

/// Classify a datagram by RFC 7983's first-byte ranges, and an SRT handshake request by its
/// header.
fn classify(datagram: &[u8]) -> Class {
	match datagram.first() {
		Some(0..=3) if is_ice(datagram) => Class::Ice,
		Some(0..=3) => Class::Stun,
		Some(20..=63) => Class::Dtls,
		Some(64..=127 | 192..=255) => Class::Quic,
		Some(128) if is_srt_request(datagram) => Class::Srt,
		Some(128..=191) => Class::Rtp,
		_ => Class::Unknown,
	}
}

/// An SRT handshake: the control bit, control type 0 and subtype 0, and no type-specific
/// information, in the 16-byte packet header.
const SRT_HANDSHAKE: [u8; 8] = [0x80, 0, 0, 0, 0, 0, 0, 0];
/// The packet header, then the handshake's eight words and the 16-byte peer address.
const SRT_HANDSHAKE_LEN: usize = 16 + 8 * 4 + 16;

/// Whether `datagram` is a handshake an SRT caller sends a listener before it is connected:
/// addressed to no socket yet, and either an induction (HSv4, datagram socket type, type 1)
/// or a conclusion (HSv5, type -1), as libsrt sends them.
///
/// Only the listener's induction response carries the SRT magic, so a caller's request
/// is told apart by these fixed fields instead: an RTP packet would need a payload type of
/// 0, a zero sequence number and timestamp, and a payload laid out as the handshake. An HSv4
/// conclusion is not one: kodecs-srt refuses HSv4 callers.
fn is_srt_request(datagram: &[u8]) -> bool {
	if datagram.len() < SRT_HANDSHAKE_LEN || datagram[..8] != SRT_HANDSHAKE {
		return false;
	}
	let word = |at: usize| u32::from_be_bytes(datagram[at..at + 4].try_into().unwrap());
	let destination = word(12);
	let (version, socket_type, shake) = (word(16), word(20), word(36));
	const INDUCTION: u32 = 1;
	const CONCLUSION: u32 = -1i32 as u32;
	const DATAGRAM: u32 = 2;
	destination == 0
		&& match version {
			4 => socket_type == DATAGRAM && shake == INDUCTION,
			5 => shake == CONCLUSION,
			_ => false,
		}
}

/// Whether `datagram` is a well-formed STUN Binding response, or Binding request
/// with a USERNAME attribute.
fn is_ice(datagram: &[u8]) -> bool {
	let Some((header, mut attributes)) = datagram.split_at_checked(STUN_HEADER) else {
		return false;
	};
	if header[4..8] != STUN_COOKIE || usize::from(u16::from_be_bytes([header[2], header[3]])) != attributes.len() {
		return false;
	}
	match [header[0], header[1]] {
		STUN_BINDING_SUCCESS | STUN_BINDING_ERROR => return true,
		STUN_BINDING_REQUEST => {}
		_ => return false,
	}

	while let Some((attribute, rest)) = attributes.split_at_checked(4) {
		let kind = u16::from_be_bytes([attribute[0], attribute[1]]);
		let len = usize::from(u16::from_be_bytes([attribute[2], attribute[3]]));
		if kind == STUN_USERNAME {
			return len <= rest.len();
		}
		// Values are padded to a multiple of four.
		let Some(rest) = rest.get(len.next_multiple_of(4)..) else {
			return false;
		};
		attributes = rest;
	}
	false
}

/// Where a datagram goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Route {
	/// The QUIC endpoint.
	Quic,
	/// The WebRTC media path: ICE, DTLS, and RTP.
	WebRtc,
	/// SRT: a caller's handshake request, or anything from an address pinned to SRT.
	Srt,
	/// Nowhere; counted under this reason.
	Discard(Discard),
}

/// Why a datagram was dropped instead of delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Discard {
	/// STUN that is not ICE, such as a public Binding query; the public
	/// responder binds its own port.
	Stun,
	/// Nothing this socket serves.
	Unknown,
	/// WebRTC or SRT traffic while nothing consumes it.
	Unclaimed,
	/// WebRTC or SRT traffic that found its queue full, or its source over its share.
	Overflow,
}

impl Discard {
	/// Every reason, in [`Counters`] order.
	pub const ALL: &'static [Self] = &[Self::Stun, Self::Unknown, Self::Unclaimed, Self::Overflow];

	/// A stable lowercase label, for metrics.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Stun => "stun",
			Self::Unknown => "unknown",
			Self::Unclaimed => "unclaimed",
			Self::Overflow => "overflow",
		}
	}
}

/// Datagrams dropped per [`Discard`] reason. Clones share the counts.
#[derive(Clone, Debug, Default)]
pub struct Counters(Arc<[AtomicU64; Discard::ALL.len()]>);

impl Counters {
	/// Count one datagram dropped for `reason`.
	pub fn discard(&self, reason: Discard) {
		self.0[reason as usize].fetch_add(1, Ordering::Relaxed);
	}

	/// How many datagrams were dropped for `reason`.
	pub fn get(&self, reason: Discard) -> u64 {
		self.0[reason as usize].load(Ordering::Relaxed)
	}
}

/// Remote addresses pinned to WebRTC or SRT, whatever they send. Clones share the table.
///
/// Keyed by the remote address alone: the local port is the socket's, and a
/// remote address reaching two of a wildcard socket's local addresses is
/// treated as one flow. IPv4-mapped addresses are folded to IPv4, as
/// moq-webrtc's ICE agent does, so a dual-stack socket's pins match.
///
/// A WebRTC pin wins over an SRT one: an RTP packet can start like an SRT handshake,
/// and ICE has proven its address.
#[derive(Clone, Debug, Default)]
pub struct Flows(Arc<FlowsState>);

/// The stack an address routes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stack {
	WebRtc,
	Srt,
}

impl Stack {
	fn route(self) -> Route {
		match self {
			Self::WebRtc => Route::WebRtc,
			Self::Srt => Route::Srt,
		}
	}
}

/// Who a [`Pin`] holds its address for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Holder {
	WebRtc,
	/// The [`SrtOwner`] it was taken from, which counts only while that owner is current.
	Srt(u64),
}

/// How many [`Pin`]s hold one address to each stack.
#[derive(Debug, Default)]
struct Holders {
	webrtc: usize,
	srt: usize,
}

impl Holders {
	/// The stack the address routes to, or `None` once nothing holds it.
	fn stack(&self) -> Option<Stack> {
		match (self.webrtc, self.srt) {
			(0, 0) => None,
			(0, _) => Some(Stack::Srt),
			_ => Some(Stack::WebRtc),
		}
	}
}

#[derive(Debug, Default)]
struct FlowsState {
	/// Whether anything is pinned, so an unpinned listener skips the map entirely.
	any: AtomicBool,
	/// Each pinned address's stack, read without a lock on every datagram by every
	/// shard and replaced whole on the rare pin or release.
	pinned: ArcSwap<HashMap<SocketAddr, Stack, foldhash::fast::RandomState>>,
	/// What holds each address, which only pinning and releasing touch.
	pins: Mutex<Pins>,
}

#[derive(Debug, Default)]
struct Pins {
	holders: HashMap<SocketAddr, Holders>,
	/// The [`SrtOwner`] whose pins count, if one is current.
	srt: Option<u64>,
	/// The last [`SrtOwner`] handed out, so each has its own.
	owners: u64,
}

impl Pins {
	/// The count `holder` adds to, or `None` for an [`SrtOwner`] no longer current.
	fn count(&mut self, remote: SocketAddr, holder: Holder) -> Option<&mut usize> {
		let current = self.srt;
		let holders = self.holders.entry(remote).or_default();
		match holder {
			Holder::WebRtc => Some(&mut holders.webrtc),
			Holder::Srt(owner) if current == Some(owner) => Some(&mut holders.srt),
			Holder::Srt(_) => None,
		}
	}

	/// Release every SRT hold, returning whether any address's stack changed.
	fn clear_srt(&mut self) -> bool {
		let mut changed = false;
		self.holders.retain(|_, holders| {
			changed |= holders.srt > 0 && holders.webrtc == 0;
			holders.srt = 0;
			holders.webrtc > 0
		});
		changed
	}
}

impl FlowsState {
	fn publish(&self, pins: &Pins) {
		let pinned = pins
			.holders
			.iter()
			.filter_map(|(remote, holders)| Some((*remote, holders.stack()?)))
			.collect();
		self.pinned.store(Arc::new(pinned));
		self.any.store(!pins.holders.is_empty(), Ordering::Release);
	}
}

impl Flows {
	/// Route `datagram` from `remote`: a pin wins, otherwise its first byte decides.
	pub fn route(&self, remote: SocketAddr, datagram: &[u8]) -> Route {
		if let Some(stack) = self.pinned(remote) {
			return stack.route();
		}
		match classify(datagram) {
			Class::Quic => Route::Quic,
			Class::Ice | Class::Dtls | Class::Rtp => Route::WebRtc,
			Class::Srt => Route::Srt,
			Class::Stun => Route::Discard(Discard::Stun),
			Class::Unknown => Route::Discard(Discard::Unknown),
		}
	}

	/// Pin `remote` to WebRTC until the returned [`Pin`] drops.
	pub fn pin(&self, remote: SocketAddr) -> Pin {
		self.hold(remote, Holder::WebRtc)
	}

	/// Hand SRT pinning to a new owner, the one SRT listener reading this port, and release
	/// every SRT pin an earlier owner took.
	pub fn srt_owner(&self) -> SrtOwner {
		let mut pins = self.0.pins.lock().unwrap();
		pins.owners += 1;
		let id = pins.owners;
		pins.srt = Some(id);
		if pins.clear_srt() {
			self.0.publish(&pins);
		}
		SrtOwner {
			flows: self.clone(),
			id,
		}
	}

	fn hold(&self, remote: SocketAddr, holder: Holder) -> Pin {
		let remote = canonical(remote);
		let mut pins = self.0.pins.lock().unwrap();
		let before = pins.holders.get(&remote).and_then(Holders::stack);
		match pins.count(remote, holder) {
			Some(count) => *count += 1,
			None => {
				// A retired owner's pin routes nothing; leave no empty entry behind.
				if before.is_none() {
					pins.holders.remove(&remote);
				}
			}
		}
		if pins.holders.get(&remote).and_then(Holders::stack) != before {
			self.0.publish(&pins);
		}
		Pin {
			flows: self.clone(),
			remote,
			holder,
		}
	}

	fn pinned(&self, remote: SocketAddr) -> Option<Stack> {
		if !self.0.any.load(Ordering::Acquire) {
			return None;
		}
		self.0.pinned.load().get(&canonical(remote)).copied()
	}
}

/// The right to pin addresses to SRT, held by the one SRT listener reading a port. Clones
/// share it.
///
/// Its pins route until each drops, until it is [retired](Self::retire), or until
/// [`Flows::srt_owner`] hands SRT to another listener, whichever comes first; once it is
/// retired or replaced, a pin it takes routes nothing.
#[derive(Clone, Debug)]
pub struct SrtOwner {
	flows: Flows,
	id: u64,
}

impl SrtOwner {
	/// Pin `remote` to SRT until the returned [`Pin`] drops or this owner is retired or
	/// replaced, unless WebRTC holds it too.
	///
	/// An SRT listener takes one once a caller's handshake completes, before answering it,
	/// so every packet of the session that follows reaches SRT.
	pub fn pin(&self, remote: SocketAddr) -> Pin {
		self.flows.hold(remote, Holder::Srt(self.id))
	}

	/// Release every pin this owner took, at once, and route none it takes later. Does
	/// nothing once another owner has replaced it.
	pub fn retire(&self) {
		let mut pins = self.flows.0.pins.lock().unwrap();
		if pins.srt != Some(self.id) {
			return;
		}
		pins.srt = None;
		if pins.clear_srt() {
			self.flows.0.publish(&pins);
		}
	}
}

fn canonical(addr: SocketAddr) -> SocketAddr {
	SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// Keeps a remote address pinned to a stack in its [`Flows`]; dropping it releases the pin.
#[derive(Debug)]
pub struct Pin {
	flows: Flows,
	remote: SocketAddr,
	holder: Holder,
}

impl Drop for Pin {
	fn drop(&mut self) {
		let mut pins = self.flows.0.pins.lock().unwrap();
		let Some(before) = pins.holders.get(&self.remote).and_then(Holders::stack) else {
			return;
		};
		// A retired owner's pins were released with it.
		let Some(count) = pins.count(self.remote, self.holder) else {
			return;
		};
		*count -= 1;
		let after = pins.holders.get(&self.remote).and_then(Holders::stack);
		if after.is_none() {
			pins.holders.remove(&self.remote);
		}
		if after != Some(before) {
			self.flows.0.publish(&pins);
		}
	}
}

/// A FIFO of one stack's datagrams, bounded by cost with a per-source share.
///
/// A source may hold at most an eighth of the capacity, so one flooding
/// sender is refused while the rest still get in; filling the queue takes that
/// many sources at once.
#[derive(Debug)]
pub struct Queue<T> {
	items: VecDeque<(SocketAddr, usize, T)>,
	/// The cost each source holds in `items`; a source holding nothing has no entry.
	sources: HashMap<SocketAddr, usize>,
	cost: usize,
	capacity: usize,
}

impl<T> Queue<T> {
	/// The fraction of the capacity, as a divisor, one source may hold.
	const SHARE: usize = 8;

	/// An empty queue holding up to `capacity` in total cost.
	pub fn new(capacity: usize) -> Self {
		Self {
			items: VecDeque::new(),
			sources: HashMap::new(),
			cost: 0,
			capacity,
		}
	}

	/// Whether an item from `source` charged `cost` would be taken now: the queue has room and
	/// `source` is under its share.
	pub fn fits(&self, source: SocketAddr, cost: usize) -> bool {
		let held = self.sources.get(&source).copied().unwrap_or(0);
		self.cost + cost <= self.capacity && held + cost <= self.capacity / Self::SHARE
	}

	/// Append `item` from `source`, charged `cost`, or hand it back when it does not
	/// [fit](Self::fits).
	pub fn push(&mut self, source: SocketAddr, cost: usize, item: T) -> Result<(), T> {
		if !self.fits(source, cost) {
			return Err(item);
		}
		self.cost += cost;
		*self.sources.entry(source).or_default() += cost;
		self.items.push_back((source, cost, item));
		Ok(())
	}

	/// Remove the oldest item.
	pub fn pop(&mut self) -> Option<T> {
		let (source, cost, item) = self.items.pop_front()?;
		self.cost -= cost;
		if let Some(held) = self.sources.get_mut(&source) {
			*held -= cost;
			if *held == 0 {
				self.sources.remove(&source);
			}
		}
		Some(item)
	}

	/// Drop every item.
	pub fn clear(&mut self) {
		self.items.clear();
		self.sources.clear();
		self.cost = 0;
	}

	/// Whether nothing is queued.
	pub fn is_empty(&self) -> bool {
		self.items.is_empty()
	}

	/// What everything queued is charged, in total.
	pub fn cost(&self) -> usize {
		self.cost
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A Binding request: header, then the given attributes.
	fn binding(attributes: &[(u16, &[u8])]) -> Vec<u8> {
		stun(STUN_BINDING_REQUEST, attributes)
	}

	/// A STUN message of `kind`: header, then the given attributes.
	fn stun(kind: [u8; 2], attributes: &[(u16, &[u8])]) -> Vec<u8> {
		let mut body = Vec::new();
		for (kind, value) in attributes {
			body.extend_from_slice(&kind.to_be_bytes());
			body.extend_from_slice(&(value.len() as u16).to_be_bytes());
			body.extend_from_slice(value);
			body.resize(body.len().next_multiple_of(4), 0);
		}
		let mut out = Vec::new();
		out.extend_from_slice(&kind);
		out.extend_from_slice(&(body.len() as u16).to_be_bytes());
		out.extend_from_slice(&STUN_COOKIE);
		out.extend_from_slice(&[7; 12]);
		out.extend_from_slice(&body);
		out
	}

	const PRIORITY: u16 = 0x0024;
	const XOR_MAPPED_ADDRESS: u16 = 0x0020;

	fn addr(port: u16) -> SocketAddr {
		SocketAddr::from(([192, 0, 2, 1], port))
	}

	#[test]
	fn first_byte_classes() {
		let check = binding(&[(PRIORITY, &[0, 0, 0, 1]), (STUN_USERNAME, b"abc:def")]);
		let cases: &[(&[u8], Class)] = &[
			(&check, Class::Ice),
			(
				&stun(STUN_BINDING_SUCCESS, &[(XOR_MAPPED_ADDRESS, &[0; 8])]),
				Class::Ice,
			),
			(&stun(STUN_BINDING_ERROR, &[]), Class::Ice),
			(&binding(&[(PRIORITY, &[0, 0, 0, 1])]), Class::Stun),
			// A Binding indication, which no ICE agent here waits on.
			(&stun([0x00, 0x11], &[]), Class::Stun),
			(&[0x01, 0x01, 0, 0], Class::Stun),
			(&[3], Class::Stun),
			(&[4], Class::Unknown),
			(&[19], Class::Unknown),
			(&[20], Class::Dtls),
			(&[0x16, 0xfe, 0xfd], Class::Dtls),
			(&[63], Class::Dtls),
			(&[64], Class::Quic),
			(&[127], Class::Quic),
			(&[128], Class::Rtp),
			(&[0x80, 0x00], Class::Rtp),
			(&[191], Class::Rtp),
			(&[192], Class::Quic),
			(&[255], Class::Quic),
			(&[], Class::Unknown),
		];
		for (datagram, class) in cases {
			assert_eq!(classify(datagram), *class, "{datagram:02x?}");
		}
	}

	#[test]
	fn malformed_checks_are_plain_stun() {
		let check = binding(&[(STUN_USERNAME, b"abc:def")]);

		let mut cookie = check.clone();
		cookie[4] ^= 1;
		assert_eq!(classify(&cookie), Class::Stun);

		// A response is held to the same framing as a check.
		let mut response = stun(STUN_BINDING_SUCCESS, &[(XOR_MAPPED_ADDRESS, &[0; 8])]);
		response.push(0);
		assert_eq!(classify(&response), Class::Stun);

		// The header's length must cover the attributes exactly.
		let mut long = check.clone();
		long.push(0);
		assert_eq!(classify(&long), Class::Stun);
		assert_eq!(classify(&check[..check.len() - 4]), Class::Stun);

		// An attribute running past the message hides any USERNAME after it.
		let mut truncated = binding(&[(PRIORITY, &[0, 0, 0, 1]), (STUN_USERNAME, b"abc:def")]);
		truncated[STUN_HEADER + 3] = 200;
		assert_eq!(classify(&truncated), Class::Stun);
	}

	#[test]
	fn routes_follow_the_class() {
		let flows = Flows::default();
		let check = binding(&[(STUN_USERNAME, b"abc:def")]);
		assert_eq!(flows.route(addr(1), &check), Route::WebRtc);
		assert_eq!(flows.route(addr(1), &stun(STUN_BINDING_SUCCESS, &[])), Route::WebRtc);
		assert_eq!(flows.route(addr(1), &[0x16]), Route::WebRtc);
		assert_eq!(flows.route(addr(1), &[0x80]), Route::WebRtc);
		assert_eq!(flows.route(addr(1), &[0x40]), Route::Quic);
		assert_eq!(flows.route(addr(1), &[0xc0]), Route::Quic);
		assert_eq!(flows.route(addr(1), &binding(&[])), Route::Discard(Discard::Stun));
		assert_eq!(flows.route(addr(1), &[5]), Route::Discard(Discard::Unknown));
	}

	#[test]
	fn a_pin_wins_until_every_holder_releases_it() {
		let flows = Flows::default();
		let mapped = SocketAddr::from((std::net::Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped(), 1));

		let first = flows.pin(addr(1));
		let second = flows.pin(mapped);
		assert_eq!(flows.route(addr(1), &[0x40]), Route::WebRtc);
		assert_eq!(flows.route(mapped, &[5]), Route::WebRtc);
		assert_eq!(flows.route(addr(2), &[0x40]), Route::Quic);

		drop(first);
		assert_eq!(flows.route(addr(1), &[0x40]), Route::WebRtc);
		drop(second);
		assert_eq!(flows.route(addr(1), &[0x40]), Route::Quic);
	}

	/// What ffmpeg 9.0.2 sent srt-live-transmit (libsrt 1.5.7) to connect, recorded in
	/// kodecs-srt's `fuzz/captures/plain.bin`: its induction, then its conclusion.
	const SRT_INDUCTION: &[u8] = &[
		0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x55, 0x00, 0x00, 0x00, 0x00, // header
		0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x02, 0x15, 0x29, 0x59, 0xa4, 0x00, 0x00, 0x05, 0xdc, //
		0x00, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x01, 0x04, 0x9f, 0x9a, 0x12, 0x00, 0x00, 0x00, 0x00, //
		0x01, 0x00, 0x00, 0x7f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // peer
	];
	const SRT_CONCLUSION: &[u8] = &[
		0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x62, 0x00, 0x00, 0x00, 0x00, // header
		0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x05, 0x15, 0x29, 0x59, 0xa4, 0x00, 0x00, 0x05, 0xdc, //
		0x00, 0x00, 0x20, 0x00, 0xff, 0xff, 0xff, 0xff, 0x04, 0x9f, 0x9a, 0x12, 0xd9, 0xc6, 0x53, 0x73, //
		0x01, 0x00, 0x00, 0x7f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // peer
		0x00, 0x01, 0x00, 0x03, 0x00, 0x01, 0x05, 0x06, 0x00, 0x00, 0x00, 0xbf, 0x00, 0x28, 0x00, 0x28, // HSREQ
		0x00, 0x05, 0x00, 0x01, 0x65, 0x76, 0x69, 0x6c, // stream id
	];
	/// srt-live-transmit's answer to that induction, with the SRT magic and the caller's socket.
	const SRT_INDUCTION_RESPONSE: &[u8] = &[
		0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x80, 0xea, 0x04, 0x9f, 0x9a, 0x12, // header
		0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x4a, 0x17, 0x15, 0x29, 0x59, 0xa4, 0x00, 0x00, 0x05, 0xdc, //
		0x00, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x01, 0x04, 0x9f, 0x9a, 0x12, 0xd9, 0xc6, 0x53, 0x73, //
		0x01, 0x00, 0x00, 0x7f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // peer
	];

	/// An RTP packet with marker 0 and payload type 0 (PCMU), sequence number and timestamp 0,
	/// as long as an induction: the first eight bytes match an SRT handshake's.
	fn rtp_pt0() -> Vec<u8> {
		let mut rtp = vec![0x80, 0x00, 0, 0, 0, 0, 0, 0, 0x12, 0x34, 0x56, 0x78];
		rtp.resize(SRT_INDUCTION.len(), 0xff);
		rtp
	}

	#[test]
	fn an_srt_callers_handshake_is_srt() {
		assert_eq!(classify(SRT_INDUCTION), Class::Srt);
		assert_eq!(classify(SRT_CONCLUSION), Class::Srt);
		// A listener's answer is never sent to this port's SRT listener.
		assert_eq!(classify(SRT_INDUCTION_RESPONSE), Class::Rtp);
		assert_eq!(classify(&rtp_pt0()), Class::Rtp);
		assert_eq!(classify(&SRT_INDUCTION[..SRT_HANDSHAKE_LEN - 1]), Class::Rtp);
	}

	/// Each field the check reads, changed alone, makes the induction plain RTP.
	#[test]
	fn every_handshake_field_counts() {
		// The control bit and type, subtype, type-specific word, destination socket,
		// version, socket type, and handshake type.
		for at in [0, 1, 3, 7, 15, 19, 23, 39] {
			let mut packet = SRT_INDUCTION.to_vec();
			packet[at] ^= 0x10;
			assert_eq!(classify(&packet), Class::Rtp, "byte {at}");
		}
		// An HSv5 induction or an HSv4 conclusion is neither request.
		let mut packet = SRT_INDUCTION.to_vec();
		packet[19] = 5;
		assert_eq!(classify(&packet), Class::Rtp);
		let mut packet = SRT_CONCLUSION.to_vec();
		packet[19] = 4;
		assert_eq!(classify(&packet), Class::Rtp);
	}

	#[test]
	fn an_srt_pin_takes_whatever_its_address_sends() {
		let flows = Flows::default();
		assert_eq!(flows.route(addr(1), SRT_INDUCTION), Route::Srt);
		assert_eq!(flows.route(addr(1), &[0x40]), Route::Quic);

		let owner = flows.srt_owner();
		let pin = owner.pin(addr(1));
		// An SRT data packet, and control packets, start anywhere in the first byte's range.
		for first in [0x00, 0x14, 0x40, 0x80, 0xc0] {
			assert_eq!(flows.route(addr(1), &[first, 0]), Route::Srt, "{first:#x}");
		}
		// A new address on the same host is still QUIC.
		assert_eq!(flows.route(addr(2), &[0x40]), Route::Quic);
		drop(pin);
		assert_eq!(flows.route(addr(1), &[0x40]), Route::Quic);
	}

	/// An address ICE proved stays WebRTC's, even while SRT holds it or it sends an SRT
	/// handshake, and falls back to SRT once WebRTC lets go.
	#[test]
	fn a_webrtc_pin_wins_over_srt() {
		let flows = Flows::default();
		let srt = flows.srt_owner().pin(addr(1));
		let webrtc = flows.pin(addr(1));
		assert_eq!(flows.route(addr(1), SRT_INDUCTION), Route::WebRtc);
		assert_eq!(flows.route(addr(1), &[0x00]), Route::WebRtc);
		drop(webrtc);
		assert_eq!(flows.route(addr(1), &[0x80]), Route::Srt);
		drop(srt);
		assert_eq!(flows.route(addr(1), &[0x80]), Route::WebRtc);
	}

	/// Handshakes from any number of addresses leave no state in the flow table, so a
	/// flood of them never displaces an established session's pin.
	#[test]
	fn a_handshake_flood_keeps_the_established_pin() {
		let flows = Flows::default();
		let established = SocketAddr::from(([198, 51, 100, 1], 9000));
		let _pin = flows.srt_owner().pin(established);
		for i in 0..65_536u32 {
			let [_, _, high, low] = i.to_be_bytes();
			let spoofed = SocketAddr::from(([203, 0, high, low], 9000));
			assert_eq!(flows.route(spoofed, SRT_INDUCTION), Route::Srt);
			assert_eq!(flows.route(spoofed, SRT_CONCLUSION), Route::Srt);
		}
		assert_eq!(flows.0.pinned.load().len(), 1);
		assert_eq!(flows.route(established, &[0x00, 0, 0, 1]), Route::Srt);
	}

	/// A new SRT owner releases the old one's pins at once, and none the old one takes or
	/// drops later touches the new one's, while WebRTC's stay.
	#[test]
	fn an_srt_owner_takes_its_pins_with_it() {
		let flows = Flows::default();
		let old = flows.srt_owner();
		let first = old.pin(addr(1));
		let shared = old.pin(addr(2));
		let webrtc = flows.pin(addr(2));

		let new = flows.srt_owner();
		assert_eq!(flows.route(addr(1), &[0x40]), Route::Quic);
		assert_eq!(flows.route(addr(2), &[0x40]), Route::WebRtc);
		let late = old.pin(addr(3));
		assert_eq!(flows.route(addr(3), &[0x40]), Route::Quic);

		let again = new.pin(addr(1));
		drop((first, shared, late));
		assert_eq!(flows.route(addr(1), &[0x40]), Route::Srt);
		drop(webrtc);
		assert_eq!(flows.route(addr(2), &[0x40]), Route::Quic);
		assert!(flows.0.pins.lock().unwrap().holders.len() == 1);

		// Retiring an owner that was replaced is a no-op; retiring the current one releases all.
		old.retire();
		assert_eq!(flows.route(addr(1), &[0x40]), Route::Srt);
		new.retire();
		assert_eq!(flows.route(addr(1), &[0x40]), Route::Quic);
		let _after = new.pin(addr(1));
		assert_eq!(flows.route(addr(1), &[0x40]), Route::Quic);
		drop(again);
		assert!(flows.0.pins.lock().unwrap().holders.is_empty());
	}

	#[test]
	fn counters_count_each_reason() {
		let counters = Counters::default();
		counters.clone().discard(Discard::Overflow);
		counters.discard(Discard::Overflow);
		counters.discard(Discard::Stun);
		assert_eq!(counters.get(Discard::Overflow), 2);
		assert_eq!(counters.get(Discard::Stun), 1);
		assert_eq!(counters.get(Discard::Unknown), 0);
	}

	#[test]
	fn a_flooding_source_is_held_to_its_share() {
		let mut queue = Queue::new(16);
		queue.push(addr(1), 1, 0).unwrap();
		queue.push(addr(1), 1, 1).unwrap();
		assert_eq!(queue.push(addr(1), 1, 2), Err(2));

		// Its share is spent, not the queue: everyone else still gets in.
		for port in 2..9 {
			queue.push(addr(port), 2, 10 + port).unwrap();
		}
		// Now the queue is full, whatever the source.
		assert_eq!(queue.push(addr(9), 1, 19), Err(19));

		// Popping refunds the oldest item's source.
		assert_eq!(queue.pop(), Some(0));
		queue.push(addr(1), 1, 2).unwrap();
		let drained: Vec<_> = std::iter::from_fn(|| queue.pop()).collect();
		assert_eq!(drained, [1, 12, 13, 14, 15, 16, 17, 18, 2]);
		assert!(queue.is_empty());
		assert!(queue.sources.is_empty());
	}

	#[test]
	fn clear_forgets_every_source() {
		let mut queue = Queue::new(16);
		queue.push(addr(1), 2, ()).unwrap();
		queue.clear();
		assert!(queue.is_empty());
		queue.push(addr(1), 2, ()).unwrap();
	}
}
