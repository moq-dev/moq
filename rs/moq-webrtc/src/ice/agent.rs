use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use kio::clock::Instant;
use str0m::ice::{StunMessage, TransId};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc};

use super::{Packet, Pin, Socket};

/// Backstop deadline for reaching a connected ICE state, covering the one case
/// str0m's agent deliberately never times out: a peer that provides no remote
/// candidates and sends nothing. str0m ends a connection whose candidate pairs were
/// tried and exhausted (after ~21s at its defaults), but with no remote candidates
/// it treats the session as still possible forever, since trickle ICE could add
/// one. Set above str0m's own exhaustion so a slow but real peer is not clipped.
const ESTABLISH_TIMEOUT: Duration = Duration::from_secs(30);

/// How many of its latest binding requests an agent remembers the
/// destination of, and how many addresses that answered one. str0m paces a new check
/// every 50 ms, so this spans the last few seconds of checks and their retransmits; an
/// older answer cannot be attributed or confirm an address.
const CHECKS: usize = 64;

/// Why an [`Agent`] stopped.
#[derive(Clone, Debug, thiserror::Error)]
#[cfg_attr(test, derive(PartialEq, Eq, Hash))]
pub enum Error {
	/// str0m finished draining the connection.
	#[error("peer connection closed")]
	Closed,

	/// ICE never connected before the establishment deadline, or before the DTLS
	/// handshake gave up waiting for it.
	#[error("ICE did not connect in time")]
	Timeout,

	/// str0m failed (SDP, DTLS, or ICE state).
	#[error("rtc error: {0}")]
	Rtc(String),

	/// The UDP socket the agent owns failed to receive.
	#[error("socket error: {0}")]
	Socket(SocketError),
}

/// A receive error, shared so every later [`Agent::drive`] reports the same one.
#[derive(Clone, Debug, thiserror::Error)]
#[error(transparent)]
pub struct SocketError(pub Arc<std::io::Error>);

// Only the model checker compares phases, and it never fails a socket.
#[cfg(test)]
impl PartialEq for SocketError {
	fn eq(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.0, &other.0)
	}
}

#[cfg(test)]
impl Eq for SocketError {}

#[cfg(test)]
impl std::hash::Hash for SocketError {
	fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
		Arc::as_ptr(&self.0).hash(state)
	}
}

impl Error {
	fn output(err: str0m::RtcError, phase: &Phase) -> Self {
		// Before ICE connects no DTLS record can reach the peer. Its jittered
		// retransmissions race the establishment deadline, so report either as timeout.
		if matches!(phase, Phase::Establishing { .. }) && matches!(err, str0m::RtcError::Dtls(_)) {
			Self::Timeout
		} else {
			Self::rtc(err)
		}
	}

	fn rtc(err: impl std::fmt::Display) -> Self {
		Self::Rtc(err.to_string())
	}
}

/// Where the connection is in its life.
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq, Hash))]
enum Phase {
	/// ICE has yet to connect; the [`ESTABLISH_TIMEOUT`] runs from `started`.
	Establishing {
		started: Instant,
		answered: Option<Vec<SocketAddr>>,
		closing: bool,
	},
	Connected {
		closing: bool,
	},
	/// The connection ended, for this reason: every later [`Agent::drive`] reports it.
	Failed(Error),
}

/// Drives one [`Rtc`] over a UDP socket until the connection ends.
pub struct Agent {
	pub(crate) egress: Option<Box<crate::rate::Egress>>,
	rtc: Rtc,
	raw_packets: bool,
	socket: Socket,
	/// Whether the UDP socket needs IPv4 destinations mapped.
	socket_v6: bool,
	/// The remote str0m sends DTLS and media to, which only goes to the pair ICE selected,
	/// kept routed to WebRTC on a shared port until ICE moves or the connection ends.
	selected: Option<(SocketAddr, Pin)>,
	driver: Driver<Event>,
	/// The peer's ICE password, to complete its answers to checks that leave out
	/// XOR-MAPPED-ADDRESS (see [`super::answer`]).
	peer_password: Option<String>,
	/// Whether ICE ever connected. The only producer, so dropping the agent ends the wait
	/// of anyone still watching.
	connected: kio::Producer<bool>,
}

/// The part of the drive loop that needs neither an Rtc nor a socket.
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq, Hash))]
pub(crate) struct Driver<E, const N: usize = CHECKS> {
	events: VecDeque<E>,
	timeout: Instant,
	/// Datagrams the socket refused for lack of buffer space, sent first next time.
	outbox: VecDeque<Outgoing>,
	/// Consent checks still need attribution after ICE connects.
	recent: VecDeque<(TransId, SocketAddr)>,
	phase: Phase,
}

/// A datagram to send: its contents, destination, and the local IP to send from.
type Outgoing = (Vec<u8>, SocketAddr, Option<IpAddr>);

#[derive(Debug)]
enum Action<'a, E> {
	Event(E),
	Send(&'a Outgoing),
	Close,
	Timeout,
	Wait(Instant),
	/// The establishment deadline passed: read what already arrived, then [`Driver::expire`].
	Expired,
	Failed(Error),
}

impl<E, const N: usize> Driver<E, N> {
	pub(crate) fn new(now: Instant, shared: bool) -> Self {
		Self {
			events: VecDeque::new(),
			timeout: now,
			outbox: VecDeque::new(),
			recent: VecDeque::new(),
			phase: Phase::Establishing {
				started: now,
				answered: shared.then(Vec::new),
				closing: false,
			},
		}
	}

	fn close(&mut self) {
		match &mut self.phase {
			Phase::Establishing { closing, .. } | Phase::Connected { closing } => *closing = true,
			Phase::Failed(_) => {}
		}
	}

	fn next(&mut self, now: Instant, alive: bool, connected: bool) -> Action<'_, E> {
		if let Some(event) = self.events.pop_front() {
			return Action::Event(event);
		}
		// Keep a pending send in the queue across cancellation, even after failure
		// (it may be a close_notify).
		if let Some(packet) = self.outbox.front() {
			return Action::Send(packet);
		}
		if let Phase::Failed(err) = &self.phase {
			return Action::Failed(err.clone());
		}
		// A dead Rtc asks for a never-firing timeout.
		if !alive {
			self.phase = Phase::Failed(Error::Closed);
			return Action::Failed(Error::Closed);
		}
		let mut deadline = self.timeout;
		if let Phase::Establishing { started, .. } = self.phase {
			let establish = started.saturating_add(ESTABLISH_TIMEOUT);
			if establish <= now {
				return Action::Expired;
			}
			deadline = deadline.min(establish);
		}
		// Only once SRTP is up with nothing due has str0m packetized every frame.
		if deadline <= now {
			Action::Timeout
		} else if connected
			&& let Phase::Establishing { closing, .. } | Phase::Connected { closing } = &mut self.phase
			&& std::mem::take(closing)
		{
			Action::Close
		} else {
			Action::Wait(deadline)
		}
	}

	pub(crate) fn transmit(
		&mut self,
		data: &[u8],
		dst: SocketAddr,
		ip: Option<IpAddr>,
		result: Poll<std::io::Result<()>>,
	) {
		match result {
			// Changes can keep coming while the socket stays full, so the backlog is
			// bounded like the inbound queue; ICE, DTLS, and RTP recover the loss.
			Poll::Pending if self.outbox.len() < crate::ice::INBOX => self.outbox.push_back((data.to_vec(), dst, ip)),
			Poll::Pending => {
				tracing::debug!(%dst, len = data.len(), "dropped a datagram: the socket is full")
			}
			Poll::Ready(result) => self.sent(data, dst, result),
		}
	}

	fn complete_send(&mut self, result: std::io::Result<()>) {
		let (data, dst, _) = self.outbox.pop_front().expect("pending send");
		self.sent(&data, dst, result);
	}

	// Only a check accepted by the socket can prove a path. A queued check
	// may still be dropped, so it must not displace a sent one in the ring.
	fn sent(&mut self, data: &[u8], dst: SocketAddr, result: std::io::Result<()>) {
		if let Err(err) = result {
			tracing::warn!(%err, %dst, "send failed");
		} else if let Some(check) = stun(data).filter(|m| m.is_binding_request()) {
			if self.recent.len() == N {
				self.recent.pop_front();
			}
			self.recent.push_back((check.trans_id(), canonical(dst)));
		}
	}

	/// A failed answer counts too, but only a successful one can prove a path.
	pub(crate) fn receive(&mut self, answer: &StunMessage<'_>, src: SocketAddr) -> Answer {
		if !answers_check(&self.recent, answer, src) {
			return Answer::Unmatched;
		}
		if let Phase::Establishing {
			answered: Some(answered),
			..
		} = &mut self.phase
			&& answer.is_successful_binding_response()
			&& answered.len() < N
			&& !answered.contains(&src)
		{
			answered.push(src);
			return Answer::Learn;
		}
		Answer::Matched
	}

	/// Only the first ICE connection can transfer claims, and only on proved paths.
	pub(crate) fn ice(&mut self, state: IceConnectionState) -> Vec<SocketAddr> {
		if state == IceConnectionState::Disconnected {
			self.fail(Error::Rtc("ICE disconnected".into()));
		} else if state.is_connected()
			&& let Phase::Establishing { answered, closing, .. } = &mut self.phase
		{
			let answered = answered.take().unwrap_or_default();
			self.phase = Phase::Connected { closing: *closing };
			return answered;
		}
		Vec::new()
	}

	/// Time out a connection still establishing once what arrived before the
	/// deadline was read, since a failure among it is the cause.
	fn expire(&mut self) {
		if matches!(self.phase, Phase::Establishing { .. }) {
			self.phase = Phase::Failed(Error::Timeout);
		}
	}

	/// Keep the first reason the connection ended.
	fn fail(&mut self, err: Error) {
		if !matches!(self.phase, Phase::Failed(_)) {
			self.phase = Phase::Failed(err);
		}
	}
}

impl Agent {
	/// Drive `rtc` over `socket`.
	#[cfg(test)]
	pub fn new(rtc: Rtc, socket: Socket) -> std::io::Result<Self> {
		Self::with_raw_packets(rtc, socket, false)
	}

	pub fn with_raw_packets(rtc: Rtc, socket: Socket, raw_packets: bool) -> std::io::Result<Self> {
		let socket_v6 = socket.sender.link.v6()?;
		let now = Instant::now();
		let mut agent = Self {
			egress: None,
			raw_packets,
			rtc,
			driver: Driver::new(now, socket.sender.route.is_some()),
			socket,
			socket_v6,
			selected: None,
			peer_password: None,
			connected: kio::Producer::new(false),
		};
		// str0m's ICE has no clock, and asks for no timeout, until its first one. Without
		// it a side that hears no checks, such as one facing an ICE-lite peer, would never
		// check the candidates signaling gave it. Draining on drop sends what this
		// and signaling produced.
		let result = agent.rtc_mut().handle_input(Input::Timeout(now.into_std()));
		if let Err(err) = result {
			agent.driver.fail(Error::rtc(err));
		}
		Ok(agent)
	}

	/// Accept the peer's answers that leave out XOR-MAPPED-ADDRESS, once signed with
	/// `password`, its ICE password from signaling.
	pub fn set_peer_password(&mut self, password: Option<String>) {
		self.peer_password = password;
	}

	/// Watch for ICE connecting: `true` from then on, and closed once the agent drops.
	pub fn connected(&self) -> kio::Consumer<bool> {
		self.connected.consume()
	}

	/// The connection being driven, read only.
	pub fn rtc(&self) -> &Rtc {
		&self.rtc
	}

	// The RTX mapping needs mutable direct API access, but reading it produces
	// no output and must not drain the RTC for every incoming packet.
	pub(crate) fn charge_ingress(
		&mut self,
		history: &mut crate::rate::History,
		meter: &mut crate::rate::Meter,
		header: &str0m::rtp::RtpHeader,
		data: &[u8],
	) -> Result<(), moq_net::bandwidth::Cap> {
		history.charge(meter, &mut self.rtc, header, data, Instant::now())
	}

	/// Change the connection through a guard that drains what the change produced
	/// when dropped: transmits are sent, and events wait for [`Agent::drive`].
	pub fn rtc_mut(&mut self) -> RtcMut<'_> {
		RtcMut(self)
	}

	/// An event str0m already surfaced, without driving the connection.
	pub fn queued(&mut self) -> Option<Event> {
		self.driver.events.pop_front()
	}

	/// Close the connection with an RTCP BYE and a DTLS close_notify once it has sent
	/// everything written to it, after which [`Agent::drive`] reports [`Error::Closed`].
	///
	/// str0m packetizes a written frame only on a timeout, and holds media until DTLS and
	/// SRTP are up, so the close waits for a connection with nothing due. A peer that never
	/// connects still ends with [`Error::Timeout`].
	pub fn close(&mut self) {
		self.driver.close();
	}

	#[cfg(any(test, feature = "test-support"))]
	pub async fn next(&mut self) -> Result<Event, Error> {
		loop {
			if let Some(event) = self.drive().await? {
				return Ok(event);
			}
		}
	}

	/// Drive until an event, a cap change or a paced frame draining (`None`).
	/// Losing ICE consent fails the session.
	///
	/// Cancel safe: the connection is always drained between calls, and a datagram
	/// the socket could not take yet is kept and sent first on the next call.
	pub async fn drive(&mut self) -> Result<Option<Event>, Error> {
		loop {
			match self.driver.next(
				Instant::now(),
				self.rtc.is_alive(),
				self.rtc.is_connected() && !self.egress.as_ref().is_some_and(|e| e.pending()),
			) {
				Action::Event(event) => return Ok(Some(event)),
				Action::Failed(err) => {
					// Nothing reaches an ended connection, so the shared port may route its pair elsewhere.
					self.selected = None;
					return Err(err);
				}
				Action::Send((data, dst, ip)) => {
					let result = self.socket.sender.send(data, *dst, *ip).await;
					self.driver.complete_send(result);
					continue;
				}
				Action::Close => {
					let result = self.rtc_mut().close();
					if let Err(err) = result {
						self.driver.fail(Error::rtc(err));
					}
					continue;
				}
				Action::Timeout => {}
				Action::Expired => {
					self.receive_queued();
					self.driver.expire();
					continue;
				}
				Action::Wait(deadline) => tokio::select! {
					result = async {
						self.egress.as_mut().expect("paced viewer").flush(&self.socket.sender).await
					}, if self.egress.is_some() => {
						result.map_err(Error::rtc)?;
						return Ok(None);
					}
					packet = self.socket.packets.recv() => {
						match packet {
							Some(packet) => self.receive(packet),
							None => self.inbound_ended(),
						}
						continue;
					}
					_ = kio::clock::sleep_until(deadline) => {}
				},
			}

			let result = self.rtc_mut().handle_input(Input::Timeout(Instant::now().into_std()));
			if let Err(err) = result {
				self.driver.fail(Error::rtc(err));
			}
		}
	}

	/// Feed what already arrived, at most a queue's worth, and find a socket error
	/// queued behind it.
	fn receive_queued(&mut self) {
		for _ in 0..super::INBOX {
			if matches!(self.driver.phase, Phase::Failed(_)) {
				return;
			}
			let Ok(packet) = self.socket.packets.try_recv() else {
				break;
			};
			self.receive(packet);
		}
		if self.socket.packets.is_closed() && self.socket.packets.is_empty() {
			self.inbound_ended();
		}
	}

	/// Every sender dropped: nothing more will arrive.
	fn inbound_ended(&mut self) {
		let failure = self.socket.failure.as_mut().and_then(|failure| failure.try_recv().ok());
		self.driver.fail(match failure {
			Some(err) => Error::Socket(SocketError(Arc::new(err))),
			None => Error::Rtc("media socket closed".into()),
		});
	}

	/// Poll str0m until it asks for a timeout: transmits are sent, events queued.
	fn drain(&mut self) {
		while !matches!(self.driver.phase, Phase::Failed(_)) {
			let output = match super::poll_output(&mut self.rtc, self.raw_packets) {
				Ok(output) => output,
				Err(err) => return self.driver.fail(Error::output(err, &self.driver.phase)),
			};
			match output {
				// str0m runs on std's clock.
				Output::Timeout(timeout) => {
					self.driver.timeout = Instant::from_std(timeout);
					return;
				}
				Output::Transmit(mut transmit) => {
					// str0m sends only STUN (0..=3, RFC 7983) on pairs it has not selected.
					if transmit.contents.first().is_some_and(|first| *first > 3) {
						self.select(transmit.destination);
					}
					let ip = self
						.socket
						.sender
						.route
						.as_ref()
						.and_then(|route| route.source(transmit.destination, transmit.source));
					// RTP and RTCP share the 128..192 range (RFC 7983). Keep STUN and
					// DTLS independent of the media clock, even at a zero rate.
					if let Some(egress) = &mut self.egress
						&& matches!(transmit.contents.first(), Some(128..=191))
					{
						transmit.destination = to_family(transmit.destination, self.socket_v6);
						match egress.transmit(&mut self.rtc, &self.socket.sender, ip, transmit) {
							Ok(Some(control)) => self.send(&control.contents, control.destination, ip),
							Ok(None) => {}
							Err(err) => return self.driver.fail(Error::Rtc(err)),
						}
						continue;
					}
					self.send(&transmit.contents, transmit.destination, ip)
				}
				Output::Event(event) => {
					if let str0m::Event::IceConnectionStateChange(state) = &event {
						tracing::debug!(?state, "ice state");
						let confirmed = self.driver.ice(*state);
						if matches!(self.driver.phase, Phase::Connected { .. })
							&& let Ok(mut connected) = self.connected.write()
						{
							*connected = true;
						}
						if let Some(route) = &self.socket.sender.route {
							for addr in confirmed {
								route.confirm(addr);
							}
						}
						if matches!(self.driver.phase, Phase::Failed(_)) {
							return;
						}
					}
					self.driver.events.push_back(event);
				}
			}
		}
	}

	/// Send without waiting, keeping the datagram for later when the socket is full.
	fn send(&mut self, data: &[u8], dst: SocketAddr, ip: Option<IpAddr>) {
		// Check before either sending or enqueueing. The policy never changes.
		if !self.socket.policy.allows(dst.ip()) {
			return;
		}
		let dst = to_family(dst, self.socket_v6);
		let result = self.socket.sender.try_send(data, dst, ip);
		self.driver.transmit(data, dst, ip, result);
	}

	/// Pin `remote`, the pair ICE now sends on, releasing the pair it replaced.
	fn select(&mut self, remote: SocketAddr) {
		let remote = canonical(remote);
		if self.selected.as_ref().is_some_and(|(selected, _)| *selected == remote) {
			return;
		}
		self.selected = self.socket.sender.link.pin(remote).map(|pin| {
			tracing::debug!(%remote, "pinned the selected pair");
			(remote, pin)
		});
	}

	/// The remote pinned to WebRTC on a shared port, if any.
	#[cfg(test)]
	pub(crate) fn pinned(&self) -> Option<SocketAddr> {
		self.selected.as_ref().map(|(remote, _)| *remote)
	}

	fn receive(&mut self, packet: Packet) {
		let Packet {
			data,
			src,
			dst_ip,
			signed,
			copy,
		} = packet;
		let data = data.as_slice();
		// ICE can learn peer-reflexive candidates from incoming connectivity checks.
		if !self.socket.policy.allows(src.ip()) {
			return;
		}
		// On a reused address the previous session can still send an encrypted
		// ACK. Until a Hello selects the version, dimpl cannot decrypt a DTLS
		// 1.3 unified record (RFC 9147 §4.1) and mistakes it for the first response.
		// Remove once dimpl's auto mode discards such records during version selection.
		if matches!(data.first(), Some(32..=63)) && self.rtc.direct_api().dtls_protocol_version().is_none() {
			return;
		}
		let reached = dst_ip.map(|ip| ip.to_canonical());
		let local = self
			.socket
			.locals
			.iter()
			.copied()
			.find(|addr| Some(addr.ip()) == reached)
			.unwrap_or_else(|| pick_local(&self.socket.locals, src));
		// Count the bytes that arrived, not the answer rebuilt from them.
		let received = data.len();
		let completed = self.complete(data, local);
		let data = completed.as_deref().unwrap_or(data);
		// Anything can arrive on a public socket, so a datagram that is not STUN,
		// DTLS, or RTP is noise, not a failure.
		let Ok(receive) = Receive::new(Protocol::Udp, src, local, data) else {
			tracing::debug!(%src, len = data.len(), "dropped unrecognized datagram");
			return;
		};
		// Before str0m sees it, since the answer may be what connects ICE.
		let mut learn = signed;
		let ours = match stun(data) {
			Some(request) if request.is_binding_request() => self
				.socket
				.sender
				.route
				.as_ref()
				.is_none_or(|route| route.named_by(&request)),
			Some(answer) if super::binding_response(&answer) => match self.driver.receive(&answer, src) {
				Answer::Unmatched => false,
				Answer::Matched => true,
				Answer::Learn => {
					learn = true;
					true
				}
			},
			_ => true,
		};
		if ours && !copy {
			self.socket.received(received);
		}
		if learn && let (Some(route), Some(ip)) = (&mut self.socket.sender.route, dst_ip) {
			route.learn(src, local, ip);
		}
		let result = self
			.rtc_mut()
			.handle_input(Input::Receive(Instant::now().into_std(), receive));
		if let Err(err) = result {
			self.driver.fail(Error::rtc(err));
		}
	}

	/// The answer str0m needs to a check, rebuilt from one the peer signed without
	/// XOR-MAPPED-ADDRESS. It names the candidate the answer reached, where the check
	/// left from, so str0m learns no peer-reflexive candidate from it.
	fn complete(&self, data: &[u8], local: SocketAddr) -> Option<Vec<u8>> {
		let password = self.peer_password.as_deref()?;
		let answer = super::answer::Unmapped::parse(data)?;
		let hmac = rind_str0m::default_provider().sha1_hmac_provider;
		answer
			.verify(password, hmac)
			.then(|| answer.complete(local, password, hmac))
	}
}

/// How to attribute a binding response and whether to remember its return path.
pub(crate) enum Answer {
	Unmatched,
	Matched,
	Learn,
}

/// Whether a binding response matches a check this agent sent to `src`, which proves
/// the peer is there: only `src` saw that check's transaction ID. That is the check RFC 8445
/// §7.2.5.2.1 asks for and str0m skips, pairing a response with its check by transaction
/// ID alone, so a peer could answer its own check from a spoofed source.
///
/// Once ICE connects, the agent confirms every claimed address that answered, never the
/// source of whatever datagram connected it: once any pair is valid, str0m may report the
/// connection while handling another datagram, such as a spoofed request after one switched
/// its role to controlling.
fn answers_check(checks: &VecDeque<(TransId, SocketAddr)>, message: &StunMessage<'_>, src: SocketAddr) -> bool {
	checks.contains(&(message.trans_id(), src))
}

/// Parse a datagram as STUN, which alone starts with 0..=3 (RFC 7983).
fn stun(data: &[u8]) -> Option<StunMessage<'_>> {
	if data.first().is_none_or(|first| *first > 3) {
		return None;
	}
	StunMessage::parse(data).ok()
}

/// Mutable access to an [`Agent`]'s connection, which drains it when dropped.
pub struct RtcMut<'a>(&'a mut Agent);

impl Deref for RtcMut<'_> {
	type Target = Rtc;

	fn deref(&self) -> &Rtc {
		&self.0.rtc
	}
}

impl DerefMut for RtcMut<'_> {
	fn deref_mut(&mut self) -> &mut Rtc {
		&mut self.0.rtc
	}
}

impl Drop for RtcMut<'_> {
	fn drop(&mut self) {
		self.0.drain();
	}
}

/// Unmap an IPv4-mapped address to the `V4` it really is; others pass through.
pub fn canonical(addr: SocketAddr) -> SocketAddr {
	SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// Adapt a destination to what the socket accepts: an AF_INET6 socket only sends
/// to IPv6, so an IPv4 destination goes back to its mapped form.
fn to_family(addr: SocketAddr, socket_v6: bool) -> SocketAddr {
	match addr.ip() {
		IpAddr::V4(ip) if socket_v6 => SocketAddr::new(IpAddr::V6(ip.to_ipv6_mapped()), addr.port()),
		_ => addr,
	}
}

/// The advertised candidate to tag an inbound datagram with: the first of the
/// source's family, falling back to the first, so a dual-stack peer's packets keep
/// a same-family host candidate and str0m's pairing stays consistent.
fn pick_local(locals: &[SocketAddr], src: SocketAddr) -> SocketAddr {
	locals
		.iter()
		.find(|l| l.is_ipv4() == src.is_ipv4())
		.copied()
		.unwrap_or(locals[0])
}

#[cfg(test)]
mod test;

#[cfg(test)]
mod model;
