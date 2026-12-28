use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::ops::{Deref, DerefMut};
#[cfg(any(feature = "client", feature = "test-support"))]
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use kio::clock::Instant;
use str0m::ice::StunMessage;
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

	/// The server has no room for the session: a newer pending one took its place, or it
	/// connected past the session limit.
	#[error("the server has no room for the session")]
	Full,

	/// str0m failed (SDP, DTLS, or ICE state).
	#[error("rtc error: {0}")]
	Rtc(String),

	/// The UDP socket the agent owns failed to receive.
	#[cfg(any(feature = "client", feature = "test-support"))]
	#[error("socket error: {0}")]
	Socket(SocketError),
}

/// A receive error, shared so every later [`Agent::drive`] reports the same one.
#[cfg(any(feature = "client", feature = "test-support"))]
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
	send_failures: super::SendFailures,
	/// The peer's ICE password, to rebuild its answers to checks (see [`super::answer`]).
	peer_password: Option<String>,
	/// An ICE-lite agent's own checks, which str0m sends none of (see [`super::lite`]).
	lite: Option<super::lite::Paths>,
	/// The peer addresses str0m has learned (see [`super::sources`]).
	sources: super::sources::Sources,
	/// Whether ICE ever connected. The only producer, so dropping the agent ends the wait
	/// of anyone still watching.
	connected: kio::Producer<bool>,
}

/// The part of the drive loop that needs neither an Rtc nor a socket.
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq, Hash))]
struct Driver<E> {
	events: VecDeque<E>,
	timeout: Instant,
	/// Datagrams the socket refused for lack of buffer space, sent first next time.
	outbox: VecDeque<Outgoing>,
	phase: Phase,
}

/// A datagram to send: its contents, destination, and the local IP to send from.
type Outgoing = (Vec<u8>, SocketAddr, Option<IpAddr>);

/// A failed immediate or queued send names the destination for the agent's log.
type SendResult = Result<(), (SocketAddr, std::io::Error)>;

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

impl<E> Driver<E> {
	fn new(now: Instant) -> Self {
		Self {
			events: VecDeque::new(),
			timeout: now,
			outbox: VecDeque::new(),
			phase: Phase::Establishing {
				started: now,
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

	fn transmit(
		&mut self,
		data: &[u8],
		dst: SocketAddr,
		ip: Option<IpAddr>,
		result: Poll<std::io::Result<()>>,
	) -> SendResult {
		match result {
			// Changes can keep coming while the socket stays full, so the backlog is
			// bounded like the inbound queue; ICE, DTLS, and RTP recover the loss.
			Poll::Pending if self.outbox.len() < crate::ice::INBOX => self.outbox.push_back((data.to_vec(), dst, ip)),
			Poll::Pending => {
				tracing::debug!(%dst, len = data.len(), "dropped a datagram: the socket is full")
			}
			Poll::Ready(result) => return result.map_err(|err| (dst, err)),
		}
		Ok(())
	}

	fn complete_send(&mut self, result: std::io::Result<()>) -> SendResult {
		let (_, dst, _) = self.outbox.pop_front().expect("pending send");
		result.map_err(|err| (dst, err))
	}

	fn ice(&mut self, state: IceConnectionState) {
		if state == IceConnectionState::Disconnected {
			self.fail(Error::Rtc("ICE disconnected".into()));
		} else if state.is_connected()
			&& let Phase::Establishing { closing, .. } = self.phase
		{
			self.phase = Phase::Connected { closing };
		}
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

impl super::SendFailures {
	fn sent(&mut self, result: SendResult) {
		if let Err((dst, err)) = result {
			self.report(Instant::now(), dst, err);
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
			driver: Driver::new(now),
			send_failures: Default::default(),
			socket,
			socket_v6,
			selected: None,
			peer_password: None,
			lite: None,
			sources: Default::default(),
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

	/// Rebuild the peer's answers to checks (see [`super::answer`]), once signed with `password`,
	/// its ICE password from signaling.
	pub fn set_peer_password(&mut self, password: Option<String>) {
		self.peer_password = password;
	}

	/// Hand str0m, an ICE-lite agent, requests only from addresses where the peer, whose ICE
	/// password is `password`, answered a check (see [`super::lite`]). Only for a socket whose
	/// mux marks what the peer signed.
	pub fn set_ice_lite(&mut self, password: String) {
		self.lite = Some(super::lite::Paths::default());
		self.set_peer_password(Some(password));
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
					self.send_failures.sent(self.driver.complete_send(result));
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
		self.driver
			.fail(failure.unwrap_or_else(|| Error::Rtc("media socket closed".into())));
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
						self.driver.ice(*state);
						if matches!(self.driver.phase, Phase::Connected { .. }) {
							if let Some(route) = &self.socket.sender.route
								&& !route.connect()
							{
								return self.driver.fail(Error::Full);
							}
							if let Ok(mut connected) = self.connected.write() {
								*connected = true;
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
		// Before sending, since the answer can arrive before this returns. A check that waits in
		// the outbox is answered the same way.
		if let Some(route) = &self.socket.sender.route
			&& let Some(check) = stun(data).filter(|message| message.is_binding_request())
		{
			route.check(check.trans_id(), canonical(dst));
		}
		let dst = to_family(dst, self.socket_v6);
		let result = self.socket.sender.try_send(data, dst, ip);
		self.send_failures.sent(self.driver.transmit(data, dst, ip, result));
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
		let input = Input::Receive(Instant::now().into_std(), receive);
		// A request naming an ended session can reach the one that holds its address.
		let request = stun(data).filter(|message| message.is_binding_request());
		let ours = match (&self.socket.sender.route, &request) {
			(Some(route), Some(request)) => route.named_by(request),
			_ => true,
		};
		if ours && !copy {
			self.socket.received(received);
		}
		if signed && let (Some(route), Some(ip)) = (&mut self.socket.sender.route, dst_ip) {
			// Besides requests, only an answer that proves the peer is there counts as signed.
			route.learn(src, local, ip, request.is_none());
		}
		if let (Some(lite), Some(password)) = (&mut self.lite, &self.peer_password) {
			match &request {
				// str0m would refuse it too.
				Some(_) if !signed => return,
				Some(request) => {
					let Some(check) = super::lite::check(request, password) else {
						return;
					};
					let passes = lite.request(src, local, data);
					self.send(&check, src, dst_ip);
					if !passes {
						return;
					}
				}
				// str0m sent no check for this to answer. It only lets the held request through.
				None if signed => {
					let Some((local, held)) = lite.answered(src) else {
						return;
					};
					let Ok(receive) = Receive::new(Protocol::Udp, src, local, &held) else {
						return;
					};
					let input = Input::Receive(Instant::now().into_std(), receive);
					self.receive_ice(src, input, true);
					return;
				}
				None => {}
			}
		}
		self.receive_ice(src, input, request.is_some());
	}

	/// Charge only requests str0m can learn from. In ICE-lite this includes the held request
	/// released by a successful check, never a request still waiting for proof.
	fn receive_ice(&mut self, src: SocketAddr, input: Input<'_>, request: bool) {
		if !self.sources.admit(src, request && self.rtc.accepts(&input)) {
			tracing::debug!(%src, "dropped a request from a new address: the session has learned the most it keeps");
			return;
		}
		let result = self.rtc_mut().handle_input(input);
		if let Err(err) = result {
			self.driver.fail(Error::rtc(err));
		}
	}

	/// The answer str0m needs to a check, rebuilt to name the local candidate the answer
	/// reached as the mapped address, so str0m learns no peer-reflexive candidate from it.
	///
	/// Every verified answer is rebuilt, whether or not it states an address. [`Answer`] uses
	/// str0m's own parser and the peer's password, so these are exactly the answers str0m accepts.
	///
	/// [`Answer`]: super::answer::Answer
	fn complete(&self, data: &[u8], local: SocketAddr) -> Option<Vec<u8>> {
		let password = self.peer_password.as_deref()?;
		let answer = super::answer::Answer::parse(data)?;
		let hmac = rind_str0m::default_provider().sha1_hmac_provider;
		answer
			.succeeded(password, hmac)
			.then(|| answer.complete(local, password, hmac))
	}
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
