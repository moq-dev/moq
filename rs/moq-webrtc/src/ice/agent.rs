use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::time::Duration;

use kio::clock::Instant;
use str0m::ice::{StunMessage, TransId};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;

use super::{Inbound, Packet, Socket};

/// Backstop deadline for reaching a connected ICE state, covering the one case
/// str0m's agent deliberately never times out: a peer that provides no remote
/// candidates and sends nothing. str0m ends a connection whose candidate pairs were
/// tried and exhausted (after ~21s at its defaults), but with no remote candidates
/// it treats the session as still possible forever, since trickle ICE could add
/// one. Set above str0m's own exhaustion so a slow but real peer is not clipped.
const ESTABLISH_TIMEOUT: Duration = Duration::from_secs(30);

/// How many of its latest binding requests an establishing agent remembers the
/// destination of, and how many addresses that answered one. str0m paces a new check
/// every 50 ms, so this spans the last few seconds of checks and their retransmits; an
/// answer to an older one only fails to confirm, and the address then waits for its
/// holder to end.
const CHECKS: usize = 64;

/// Why an [`Agent`] stopped.
#[derive(Clone, Debug, thiserror::Error)]
pub enum Error {
	/// The peer disconnected, str0m closed the connection, or the inbound queue ended.
	#[error("peer connection closed")]
	Closed,

	/// ICE never connected before the establishment deadline, or before the DTLS
	/// handshake gave up waiting for it.
	#[error("ICE did not connect in time")]
	Timeout,

	/// str0m failed (SDP, DTLS, or ICE state).
	#[error("rtc error: {0}")]
	Rtc(String),
}

impl Error {
	fn rtc(err: impl std::fmt::Display) -> Self {
		Self::Rtc(err.to_string())
	}
}

/// Where the connection is in its life.
enum Phase {
	/// ICE has yet to connect; the [`ESTABLISH_TIMEOUT`] runs from `started`.
	Establishing {
		started: Instant,
		/// Where each recent binding request went, newest last, at most [`CHECKS`].
		checks: VecDeque<(TransId, SocketAddr)>,
		/// The addresses that answered one of `checks` themselves, at most [`CHECKS`].
		answered: Vec<SocketAddr>,
	},
	Connected,
	/// The connection ended, for this reason: every later [`Agent::next`] reports it.
	Failed(Error),
}

/// Drives one [`Rtc`] over a UDP socket until the connection ends.
pub struct Agent {
	rtc: Rtc,
	/// Send side, possibly shared by several agents (a demuxed server socket).
	socket: Arc<UdpSocket>,
	/// Whether `socket` is AF_INET6, which needs IPv4 destinations mapped.
	socket_v6: bool,
	/// The host candidates advertised to the peer. Each inbound datagram is tagged
	/// with the reached IP when advertised, else a family match behind NAT.
	/// str0m drops a STUN request
	/// whose destination is not a local candidate, and a wildcard bind is not one.
	/// Never empty.
	locals: Vec<SocketAddr>,
	inbound: Inbound,
	events: VecDeque<Event>,
	/// When str0m next wants a timeout, as of the last drain.
	timeout: Instant,
	/// Datagrams the socket refused for lack of buffer space, sent first next time.
	outbox: VecDeque<(Vec<u8>, SocketAddr, Option<IpAddr>)>,
	phase: Phase,
	/// Close once connected with nothing due, which [`Agent::close`] asked for.
	closing: bool,
}

impl Agent {
	/// Drive `rtc` over `socket`.
	pub fn new(rtc: Rtc, socket: Socket) -> std::io::Result<Self> {
		let Socket {
			udp: socket,
			locals,
			inbound,
		} = socket;
		let socket_v6 = socket.local_addr()?.is_ipv6();
		let now = Instant::now();
		let mut agent = Self {
			rtc,
			socket,
			socket_v6,
			locals,
			inbound,
			events: VecDeque::new(),
			timeout: now,
			outbox: VecDeque::new(),
			phase: Phase::Establishing {
				started: now,
				checks: VecDeque::new(),
				answered: Vec::new(),
			},
			closing: false,
		};
		// str0m's ICE has no clock, and asks for no timeout, until its first one. Without
		// it a side that hears no checks, such as one facing an ICE-lite peer, would never
		// check the candidates signaling gave it. Draining on drop sends what this
		// and signaling produced.
		let result = agent.rtc_mut().handle_input(Input::Timeout(now.into_std()));
		if let Err(err) = result {
			agent.fail(Error::rtc(err));
		}
		Ok(agent)
	}

	/// The connection being driven, read only.
	pub fn rtc(&self) -> &Rtc {
		&self.rtc
	}

	/// Change the connection through a guard that drains what the change produced
	/// when dropped: transmits are sent, and events wait for [`Agent::next`].
	pub fn rtc_mut(&mut self) -> RtcMut<'_> {
		RtcMut(self)
	}

	/// An event str0m already surfaced, without driving the connection.
	pub fn queued(&mut self) -> Option<Event> {
		self.events.pop_front()
	}

	/// Close the connection with an RTCP BYE and a DTLS close_notify once it has sent
	/// everything written to it, after which [`Agent::next`] reports [`Error::Closed`].
	///
	/// str0m packetizes a written frame only on a timeout, and holds media until DTLS and
	/// SRTP are up, so the close waits for a connection with nothing due. A peer that never
	/// connects still ends with [`Error::Timeout`].
	pub fn close(&mut self) {
		self.closing = true;
	}

	/// Drive the connection until str0m surfaces an [`Event`]. ICE disconnection is
	/// reported as [`Error::Closed`] instead.
	///
	/// Cancel safe: the connection is always drained between calls, and a datagram
	/// the socket could not take yet is kept and sent first on the next call.
	pub async fn next(&mut self) -> Result<Event, Error> {
		loop {
			if let Some(event) = self.events.pop_front() {
				return Ok(event);
			}
			// Sent before reporting an end too, which may have queued a close_notify.
			while let Some((data, dst, ip)) = self.outbox.front() {
				match self
					.socket
					.writable()
					.await
					.and_then(|()| self.try_send(data, *dst, *ip))
				{
					Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
					Ok(_) => {}
					Err(err) => tracing::warn!(%err, dst = %dst, "send failed"),
				}
				self.outbox.pop_front();
			}
			if let Phase::Failed(err) = &self.phase {
				return Err(err.clone());
			}

			// A dead Rtc (DTLS failure, explicit disconnect) reports a never-firing
			// timeout instead of an error, which would park this loop forever.
			if !self.rtc.is_alive() {
				self.fail(Error::Closed);
				continue;
			}
			let establish = self.establish();
			if establish.is_some_and(|at| at <= Instant::now()) {
				self.fail(Error::Timeout);
				continue;
			}
			let deadline = establish.map_or(self.timeout, |at| at.min(self.timeout));

			let now = Instant::now();
			// Once SRTP is up with nothing due, str0m has packetized and sent every frame
			// written to it.
			if deadline > now && self.rtc.is_connected() && std::mem::take(&mut self.closing) {
				let result = self.rtc_mut().close();
				if let Err(err) = result {
					self.fail(Error::rtc(err));
				}
				continue;
			}
			if deadline > now {
				tokio::select! {
					packet = self.inbound.packets.recv() => {
						let Some(packet) = packet else {
							// Every sender dropped: nothing more will arrive.
							self.fail(Error::Closed);
							continue;
						};
						self.receive(packet);
						continue;
					}
					_ = kio::clock::sleep_until(deadline) => {}
				}
			}

			let result = self.rtc_mut().handle_input(Input::Timeout(Instant::now().into_std()));
			if let Err(err) = result {
				self.fail(Error::rtc(err));
			}
		}
	}

	/// When [`ESTABLISH_TIMEOUT`] expires, or `None` once ICE connected or the connection ended.
	fn establish(&self) -> Option<Instant> {
		match &self.phase {
			Phase::Establishing { started, .. } => Some(started.saturating_add(ESTABLISH_TIMEOUT)),
			_ => None,
		}
	}

	/// Poll str0m until it asks for a timeout: transmits are sent, events queued.
	fn drain(&mut self) {
		while !matches!(self.phase, Phase::Failed(_)) {
			let output = match self.rtc.poll_output() {
				Ok(output) => output,
				// Before ICE connects no DTLS record can reach the peer, so a DTLS failure
				// is its handshake giving up on retransmitting into the void. Its flights
				// (~31s, randomly jittered) race the establishment deadline, so report
				// either as ICE never connecting.
				Err(str0m::RtcError::Dtls(_)) if !matches!(self.phase, Phase::Connected) => {
					return self.fail(Error::Timeout);
				}
				Err(err) => return self.fail(Error::rtc(err)),
			};
			match output {
				// str0m runs on std's clock.
				Output::Timeout(timeout) => {
					self.timeout = Instant::from_std(timeout);
					return;
				}
				Output::Transmit(transmit) => {
					// Only a shared socket's route needs to know where checks went.
					if self.inbound.route.is_some()
						&& let Phase::Establishing { checks, .. } = &mut self.phase
						&& let Some(check) = stun(&transmit.contents).filter(|m| m.is_binding_request())
					{
						if checks.len() == CHECKS {
							checks.pop_front();
						}
						checks.push_back((check.trans_id(), transmit.destination));
					}
					let ip = self
						.inbound
						.route
						.as_ref()
						.and_then(|route| route.source(transmit.destination, transmit.source));
					self.send(&transmit.contents, transmit.destination, ip)
				}
				Output::Event(event) => {
					if let str0m::Event::IceConnectionStateChange(state) = &event {
						tracing::debug!(?state, "ice state");
						if *state == IceConnectionState::Disconnected {
							return self.fail(Error::Closed);
						}
						if state.is_connected() {
							// Take each claimed address the peer proved it is at.
							if let Phase::Establishing { answered, .. } = &self.phase
								&& let Some(route) = &self.inbound.route
							{
								answered.iter().for_each(|addr| route.confirm(*addr));
							}
							self.phase = Phase::Connected;
						}
					}
					self.events.push_back(event);
				}
			}
		}
	}

	/// Keep the first reason the connection ended.
	fn fail(&mut self, err: Error) {
		if !matches!(self.phase, Phase::Failed(_)) {
			self.phase = Phase::Failed(err);
		}
	}

	fn try_send(&self, data: &[u8], dst: SocketAddr, src_ip: Option<IpAddr>) -> std::io::Result<()> {
		let Some(route) = &self.inbound.route else {
			return self.socket.try_send_to(data, dst).map(|_| ());
		};
		let transmit = kuic_sock::udp::Transmit {
			destination: dst,
			src_ip,
			contents: data,
			ecn: None,
			segment_size: None,
		};
		self.socket.try_io(tokio::io::Interest::WRITABLE, || {
			route.state.try_send(self.socket.as_ref().into(), &transmit)
		})
	}

	/// Send without waiting, keeping the datagram for later when the socket is full.
	fn send(&mut self, data: &[u8], dst: SocketAddr, ip: Option<IpAddr>) {
		let dst = to_family(dst, self.socket_v6);
		match self.try_send(data, dst, ip) {
			Ok(_) => {}
			// Changes can keep coming while the socket stays full, so the backlog is
			// bounded like the inbound queue; ICE, DTLS, and RTP recover the loss.
			Err(err) if err.kind() == std::io::ErrorKind::WouldBlock && self.outbox.len() < crate::ice::INBOX => {
				self.outbox.push_back((data.to_vec(), dst, ip))
			}
			Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
				tracing::debug!(%dst, len = data.len(), "dropped a datagram: the socket is full")
			}
			Err(err) => tracing::warn!(%err, %dst, "send failed"),
		}
	}

	fn receive(&mut self, packet: Packet) {
		let Packet {
			data,
			src,
			dst_ip,
			signed,
		} = packet;
		let data = data.as_slice();
		// On a reused address the previous session can still send an encrypted
		// ACK. Until a Hello selects the version, dimpl cannot decrypt a DTLS
		// 1.3 unified record (RFC 9147 §4.1) and mistakes it for the first response.
		if matches!(data.first(), Some(32..=63)) && self.rtc.direct_api().dtls_protocol_version().is_none() {
			return;
		}
		let reached = dst_ip.map(|ip| ip.to_canonical());
		let local = self
			.locals
			.iter()
			.copied()
			.find(|addr| Some(addr.ip()) == reached)
			.unwrap_or_else(|| pick_local(&self.locals, src));
		// Anything can arrive on a public socket, so a datagram that is not STUN,
		// DTLS, or RTP is noise, not a failure.
		let Ok(receive) = Receive::new(Protocol::Udp, src, local, data) else {
			tracing::debug!(%src, len = data.len(), "dropped unrecognized datagram");
			return;
		};
		// Before str0m sees it, since the answer may be what connects ICE.
		let mut learn = signed;
		if self.inbound.route.is_some()
			&& let Phase::Establishing { checks, answered, .. } = &mut self.phase
			&& answered.len() < CHECKS
			&& !answered.contains(&src)
			&& answers_check(checks, data, src)
		{
			answered.push(src);
			learn = true;
		}
		if learn && let (Some(route), Some(ip)) = (&mut self.inbound.route, dst_ip) {
			route.learn(src, local, ip);
		}
		let result = self
			.rtc_mut()
			.handle_input(Input::Receive(Instant::now().into_std(), receive));
		if let Err(err) = result {
			self.fail(Error::rtc(err));
		}
	}
}

/// Whether a datagram from `src` answers a check this agent sent to `src`, which proves
/// the peer is there: only `src` saw that check's transaction ID. That is the check RFC 8445
/// §7.2.5.2.1 asks for and str0m skips, pairing a response with its check by transaction
/// ID alone, so a peer could answer its own check from a spoofed source.
///
/// Once ICE connects, the agent confirms every claimed address that answered, never the
/// source of whatever datagram connected it: once any pair is valid, str0m may report the
/// connection while handling another datagram, such as a spoofed request after one switched
/// its role to controlling.
fn answers_check(checks: &VecDeque<(TransId, SocketAddr)>, data: &[u8], src: SocketAddr) -> bool {
	let Some(message) = stun(data) else {
		return false;
	};
	let id = message.trans_id();
	message.is_successful_binding_response() && checks.iter().any(|check| *check == (id, src))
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
