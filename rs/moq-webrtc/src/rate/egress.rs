//! Pace protected datagrams, including str0m's automatic RTX. One admitted video
//! frame drains to completion. Live audio can preempt it between packets.

use std::collections::{HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::task::Poll;

use kio::clock::Instant;
use moq_net::bandwidth::{Limit, Rate};
use moq_net::stats::Bill;
use str0m::media::Mid;
use str0m::net::Transmit;
use str0m::rtp::RawPacket;
use str0m::{Event, Output, Rtc};

use super::Meter;
use crate::egress::{Group, WriteRequest};
use crate::ice::Sender;

struct Packet {
	data: Vec<u8>,
	dst: SocketAddr,
	ip: Option<IpAddr>,
	bytes: u64,
	// Only the last primary of a connected write carries its delivery.
	charge: Option<(Bill, u64)>,
}

enum AudioLane {
	Idle,
	Waiting(WriteRequest),
	// All packets of the one admitted frame share its original deadline.
	Queued {
		expires: Instant,
		packets: VecDeque<Packet>,
	},
}

pub(crate) struct Egress {
	limit: Limit,
	meter: Meter,
	skipping: HashSet<Mid>,
	audio: AudioLane,
	video: VecDeque<Packet>,
	send_failures: crate::ice::SendFailures,
}

impl Egress {
	pub fn new(mut limit: Limit, now: Instant) -> Self {
		Self {
			meter: Meter::new(limit.get(), now),
			limit,
			skipping: HashSet::new(),
			audio: AudioLane::Idle,
			video: VecDeque::new(),
			send_failures: Default::default(),
		}
	}

	fn update_limit(&mut self, now: Instant) {
		let cap = self.limit.get();
		if cap != self.meter.cap() {
			self.meter.set(cap, now);
		}
	}

	fn update(&mut self, now: Instant) {
		self.update_limit(now);
		if self.expires().is_some_and(|at| now >= at || self.paused()) {
			self.audio = AudioLane::Idle;
			self.cancel_wait();
		}
	}

	fn paused(&self) -> bool {
		self.meter.cap().is_some_and(|cap| cap.rate == Rate::ZERO)
	}

	fn cancel_wait(&mut self) {
		if let Some(pacer) = self.meter.pacer() {
			pacer.cancel_wait();
		}
	}

	/// Decide once per video group, before str0m assigns any sequence numbers.
	pub fn admit(&mut self, mid: Mid, start: bool, bytes: usize, now: Instant) -> bool {
		if start {
			self.update(now);
			let skip = self.paused()
				|| self.meter.pacer().is_some_and(|pacer| {
					let first = bytes.min(str0m::DATAGRAM_MTU_TARGET) as u64;
					pacer.available(now) < first.min(pacer.capacity())
				});
			if skip {
				self.skipping.insert(mid);
			} else {
				self.skipping.remove(&mid);
			}
		}
		!self.skipping.contains(&mid)
	}

	pub fn audio_idle(&self) -> bool {
		matches!(self.audio, AudioLane::Idle)
	}

	pub fn pending(&self) -> bool {
		!self.audio_idle() || !self.video.is_empty()
	}

	pub fn offer_audio(&mut self, req: WriteRequest, now: Instant) {
		debug_assert!(self.audio_idle());
		if let Some(pacer) = self.meter.pacer() {
			pacer.preempt(now);
		}
		self.audio = AudioLane::Waiting(req);
		self.update(now);
	}

	fn expires(&self) -> Option<Instant> {
		match &self.audio {
			AudioLane::Idle => None,
			AudioLane::Waiting(req) => match req.group {
				Group::Audio { expires } => Some(expires),
				Group::Video { .. } => unreachable!("only audio waits before packetization"),
			},
			AudioLane::Queued { expires, .. } => Some(*expires),
		}
	}

	fn head(&self) -> Option<u64> {
		match &self.audio {
			AudioLane::Waiting(req) => Some(req.payload.len() as u64),
			AudioLane::Queued { packets, .. } => packets.front().map(|p| p.bytes),
			AudioLane::Idle => self.video.front().map(|p| p.bytes),
		}
	}

	fn ready_at(&mut self, bytes: u64, now: Instant) -> Option<Instant> {
		let Some(pacer) = self.meter.pacer() else {
			return Some(now);
		};
		pacer.ready_at(bytes, now)
	}

	/// Opus carries the encoded payload verbatim. Wait before assigning an RTP
	/// sequence number, then charge the actual packets only as UDP accepts them.
	pub fn take_ready_audio(&mut self, now: Instant) -> Option<WriteRequest> {
		if !matches!(self.audio, AudioLane::Waiting(_)) {
			return None;
		}
		self.update(now);
		let expires = self.expires()?;
		if self.ready_at(self.head()?, now) != Some(now) {
			return None;
		}
		let lane = AudioLane::Queued {
			expires,
			packets: VecDeque::new(),
		};
		let AudioLane::Waiting(req) = std::mem::replace(&mut self.audio, lane) else {
			unreachable!()
		};
		Some(req)
	}

	pub fn packetized(&mut self, group: Group, charge: Option<(Bill, u64)>) {
		let packets = match group {
			Group::Audio { .. } => {
				let AudioLane::Queued { packets, .. } = &mut self.audio else {
					return;
				};
				packets
			}
			Group::Video { .. } => &mut self.video,
		};
		if let Some(last) = packets.back_mut() {
			last.charge = charge;
		} else if matches!(group, Group::Audio { .. }) {
			self.audio = AudioLane::Idle;
			self.cancel_wait();
		}
	}

	/// str0m 0.25 and 0.26 emit the corresponding raw event on the next poll after
	/// each protected datagram. Check the clear header before trusting its length.
	/// This avoids assuming a particular SRTP cipher's tag size, or mistaking an
	/// offered payload type for RTCP. Only sessions with a limit pay for the clone.
	pub fn transmit(
		&mut self,
		rtc: &mut Rtc,
		socket: &Sender,
		ip: Option<IpAddr>,
		tx: Transmit,
	) -> Result<Option<Transmit>, String> {
		let Output::Event(Event::RawPacket(raw)) = crate::ice::poll_output(rtc, true).map_err(|e| e.to_string())?
		else {
			return Err("missing str0m packet metadata".into());
		};
		match *raw {
			RawPacket::RtcpTx(_) => return Ok(Some(tx)),
			RawPacket::RtpTx(header, plain) => {
				let Some(prefix) = plain.get(..header.header_len) else {
					return Err("short str0m RTP header".into());
				};
				if !tx.contents.starts_with(prefix) {
					return Err("unexpected str0m RTP packet".into());
				}
				let pt = header.payload_type;
				let params = rtc
					.codec_config()
					.params()
					.iter()
					.find(|p| p.pt() == pt || p.resend() == Some(pt))
					.ok_or("unknown str0m RTP payload type")?;
				let resend = params.resend() == Some(pt);
				let bytes = payload_size(&plain[prefix.len()..], header.has_padding, resend)?;
				if resend {
					self.repair(bytes, Instant::now(), || {
						socket.try_send(&tx.contents, tx.destination, ip)
					});
				} else {
					let queue = if params.spec().codec.is_audio() {
						let AudioLane::Queued { packets, .. } = &mut self.audio else {
							return Err("unexpected str0m audio outside an admitted frame".into());
						};
						packets
					} else {
						&mut self.video
					};
					queue.push_back(Packet {
						data: tx.contents.into(),
						dst: tx.destination,
						ip,
						bytes,
						charge: None,
					});
				}
			}
			_ => return Err("unexpected str0m receive event after transmit".into()),
		}
		Ok(None)
	}

	fn repair(&mut self, bytes: u64, now: Instant, send: impl FnOnce() -> Poll<std::io::Result<()>>) -> bool {
		// A repair may interleave with packetization. Only the session or
		// flush can retire the audio lane and resume polling its channel.
		self.update_limit(now);
		let head = self.head().unwrap_or_default();
		if let Some(pacer) = self.meter.pacer()
			&& pacer.available(now) < head.saturating_add(bytes)
		{
			return false;
		}
		match send() {
			Poll::Ready(Ok(())) => {}
			Poll::Ready(Err(err)) => {
				tracing::debug!(%err, "could not send repair");
				return false;
			}
			Poll::Pending => {
				tracing::debug!("could not send repair: the socket is full");
				return false;
			}
		}
		self.meter
			.charge(bytes, now)
			.expect("checked repair credit without yielding");
		true
	}

	/// Cancel safe. Return to the session after each packet so it can poll audio
	/// before spending the next packet's credit on video.
	pub async fn flush(&mut self, socket: &Sender) -> std::io::Result<()> {
		if !self.pending() {
			let cap = self.limit.changed().await;
			self.meter.set(cap, Instant::now());
			return Ok(());
		}
		let now = Instant::now();
		let audio = !self.audio_idle();
		self.update(now);
		if audio && self.audio_idle() {
			return Ok(());
		}
		let Some(bytes) = self.head() else { return Ok(()) };
		let at = self.ready_at(bytes, now);
		let expires = self.expires();
		if at != Some(now) {
			tokio::select! {
				_ = self.limit.changed() => {},
				_ = wait_until(at) => {},
				_ = wait_until(expires) => {},
			}
			self.update(Instant::now());
			return Ok(());
		}
		let queue = match &mut self.audio {
			AudioLane::Queued { packets, .. } => packets,
			AudioLane::Idle => &mut self.video,
			AudioLane::Waiting(_) => return Ok(()),
		};
		let packet = queue.front().expect("checked the active head");
		let mut now = now;
		let sent = match socket.try_send(&packet.data, packet.dst, packet.ip) {
			Poll::Ready(sent) => sent,
			Poll::Pending => {
				let sent = tokio::select! {
					// A cap change or the head expiring picks the next packet afresh.
					biased;
					_ = self.limit.changed() => None,
					_ = wait_until(expires) => None,
					sent = socket.send(&packet.data, packet.dst, packet.ip) => Some(sent),
				};
				let Some(sent) = sent else {
					self.update(Instant::now());
					return Ok(());
				};
				// Charge at the send, so time spent blocked earns no credit twice. Nothing
				// else charged meanwhile, and credit only grows with time.
				now = Instant::now();
				sent
			}
		};
		let packet = queue.pop_front().expect("sent the active head");
		let finished_audio = audio && queue.is_empty();
		if finished_audio {
			self.audio = AudioLane::Idle;
		} else if sent.is_err()
			&& let Some(last) = queue.back_mut()
		{
			// A later successful send cannot complete a locally dropped frame.
			last.charge = None;
		}
		match sent {
			Ok(()) => {
				self.meter.charge(bytes, now).expect("checked credit without yielding");
				if let Some((bill, bytes)) = packet.charge {
					bill.deliver(bytes);
				}
			}
			Err(err) => {
				if !audio {
					self.cancel_wait();
				}
				self.send_failures.report(now, packet.dst, err);
			}
		}
		if finished_audio {
			self.cancel_wait();
		}
		Ok(())
	}
}

async fn wait_until(at: Option<Instant>) {
	match at {
		Some(at) => kio::clock::sleep_until(at).await,
		None => std::future::pending().await,
	}
}

// RFC 3550 padding includes its count byte. RFC 4588 prefixes a repair with
// the original sequence number, except for pure padding probes.
fn payload_size(payload: &[u8], padded: bool, resend: bool) -> Result<u64, &'static str> {
	let mut len = payload.len();
	if padded {
		let count = payload
			.last()
			.copied()
			.filter(|&n| n != 0)
			.ok_or("missing RTP padding count")?;
		len = len.checked_sub(usize::from(count)).ok_or("invalid RTP padding")?;
	}
	if resend && len > 0 {
		len = len.checked_sub(2).ok_or("short RTX payload")?;
	}
	Ok(len as u64)
}

#[cfg(test)]
mod test;
