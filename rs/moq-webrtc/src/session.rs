//! str0m session driver shared by every HTTP role / media direction.
//!
//! [`crate::ice::Agent`] drives the sans-IO [`str0m::Rtc`] over UDP;
//! [`Session::run`] feeds it egress writes and handles the media events it surfaces.
//!
//! The session itself doesn't care whether the [`Rtc`] was populated by
//! accepting an SDP offer (server side) or by minting one and posting it
//! to a remote URL (client side), or whether the media flow is RTP-in
//! ([`MediaSink`]) or RTP-out ([`crate::egress::EgressSource`]).

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use kio::clock::Instant;

use str0m::{Candidate, Event, Rtc};
use tokio::net::UdpSocket;

use crate::egress::{EgressClock, EgressSource, Format, Group, WriteRequest, Writes};
use crate::rate::{self, Meter};
use crate::{Error, Result, codec};

/// str0m's outbound video buffer depth (packets), which also backs NACK resends.
/// Raised above the str0m default (1000) so a late-joining peer can recover a
/// large keyframe and the rest of the current group via NACK; see
/// [`rtc_config_with_codecs`].
const EGRESS_SEND_BUFFER_VIDEO: usize = 3000;

/// How often egress sends an audio sender report, matching str0m's video default.
///
/// A receiver plays audio and video in sync only once it holds two reports of each, and
/// str0m's audio default of 5 s leaves a viewer's sound late for its first ten seconds.
const EGRESS_AUDIO_REPORT_INTERVAL: Duration = Duration::from_secs(1);

/// How often a capped ingest repeats its REMB, as libwebrtc does, so a lost one costs
/// at most this long, and an encoder that drifted up is pulled back.
const REMB_INTERVAL: Duration = Duration::from_secs(1);

/// How often an ingest repeats its keyframe request while a video line waits on its first
/// keyframe, so a lost PLI costs at most this long rather than a whole GOP.
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_secs(1);

/// Receives `MediaData` events from str0m and dispatches to the right codec
/// [`Bridge`](codec::Bridge). Used as the per-session sink in [`Session::run`]
/// for any flow where RTP arrives from the peer (`server publish` / WHIP
/// server, `client subscribe` / WHEP client).
pub trait MediaSink: Send {
	/// Called once str0m has confirmed which codec is on which `mid`.
	fn on_track(
		&mut self,
		mid: str0m::media::Mid,
		kind: str0m::media::MediaKind,
		codec: str0m::format::Codec,
		audio_params: Option<(u32, u32)>,
	) -> Result<()>;

	/// Called before the [`on_frame`](Self::on_frame) of a frame that opens a group, when the
	/// session timeline stepped to it: the track's timeline breaks there.
	fn on_discontinuity(&mut self, mid: str0m::media::Mid) -> Result<()>;

	/// Called on each [`MediaData`](str0m::media::MediaData) event. The session
	/// loop has already converted the timestamp to microseconds.
	fn on_frame(&mut self, mid: str0m::media::Mid, frame: codec::Frame) -> Result<()>;

	/// Called once when the peer ends the session cleanly after its final media: finish
	/// every track and return the broadcast. The finished tracks stay servable while the sink
	/// is held.
	fn finish(&mut self) -> Result<moq_net::broadcast::Producer>;
}

/// What the session does with the negotiated media stream.
#[non_exhaustive]
pub enum MediaRole {
	/// RTP-in: dispatch peer frames into a [`MediaSink`], through the [`Ingest`] that decides
	/// which reach it and where on the session timeline.
	Ingest(Box<dyn MediaSink>, Ingest),
	/// RTP-out: pull frames from a [`crate::egress::EgressSource`] and forward to the peer.
	Egress(Box<EgressSource>),
}

#[derive(Clone, Copy)]
enum MediaFlow {
	Ingest,
	Egress,
}

impl MediaFlow {
	fn accepts(self, direction: str0m::media::Direction) -> bool {
		match self {
			Self::Ingest => direction.is_receiving(),
			Self::Egress => direction.is_sending(),
		}
	}
}

/// Drives a [`Rtc`] instance until it ends.
///
/// The caller pre-populates the `Rtc` with whatever SDP exchange they need.
/// Sends go out the (possibly shared) `socket`; inbound datagrams arrive on
/// `inbound` rather than being read off the socket directly, so several
/// sessions can share one socket behind the `crate::server::mux`.
pub struct Session {
	agent: crate::ice::Agent,
	role: MediaRole,
	opened_media: HashSet<str0m::media::Mid>,
	/// Egress write requests. `Some` only for [`MediaRole::Egress`]
	/// sessions; pumps send frames here, the main loop forwards them into
	/// str0m's [`Writer`](str0m::media::Writer).
	writes_rx: Option<Writes>,
	/// Where an egress source's catalog stands.
	catalog: Catalog,
	/// Maps the shared MoQ presentation timeline to str0m's sender-report
	/// wallclock. Unused by ingest sessions.
	egress_clock: EgressClock,
	/// The ingest's cap, metered and steered through REMB. `None` until
	/// [`Session::with_rate`], so always for egress sessions.
	rate: Option<IngestRate>,
}

impl Session {
	/// Convenience for the ingest case (WHIP server, WHEP client). The socket's
	/// `inbound` comes from the server mux, or [`crate::ice::reader`] for a 1:1 client socket.
	pub fn ingest(rtc: Rtc, socket: crate::ice::Socket, sink: Box<dyn MediaSink>, raw_packets: bool) -> Result<Self> {
		Ok(Self {
			agent: crate::ice::Agent::with_raw_packets(rtc, socket, raw_packets)?,
			role: MediaRole::Ingest(sink, Ingest::default()),
			opened_media: HashSet::new(),
			writes_rx: None,
			catalog: Catalog::Settled,
			egress_clock: EgressClock::default(),
			rate: None,
		})
	}

	/// Convenience for the egress case (WHEP server, WHIP client). The socket's
	/// `inbound` comes from the server mux, or [`crate::ice::reader`] for a 1:1 client socket.
	pub fn egress(rtc: Rtc, socket: crate::ice::Socket, mut source: EgressSource, raw_packets: bool) -> Result<Self> {
		let writes_rx = source.take_writes();
		let catalog_end = source.take_catalog_end();
		Ok(Self {
			agent: crate::ice::Agent::with_raw_packets(rtc, socket, raw_packets)?,
			role: MediaRole::Egress(Box::new(source)),
			opened_media: HashSet::new(),
			writes_rx: Some(writes_rx),
			catalog: Catalog::Following(catalog_end),
			egress_clock: EgressClock::default(),
			rate: None,
		})
	}

	/// Watch for ICE connecting; closes once the session releases its transport.
	pub(crate) fn connected(&self) -> kio::Consumer<bool> {
		self.agent.connected()
	}

	/// Pace a viewer, including str0m's autonomous repairs.
	pub(crate) fn pace(&mut self, limit: moq_net::bandwidth::Limit) {
		self.agent.egress = Some(Box::new(rate::Egress::new(limit, Instant::now())));
	}

	/// Accept the peer's answers to ICE checks that leave out XOR-MAPPED-ADDRESS, once
	/// signed with `password`, its ICE password from its offer.
	pub(crate) fn set_peer_password(&mut self, password: Option<String>) {
		self.agent.set_peer_password(password);
	}

	/// Meter an ingest against `limit`'s cap, following its updates, and steer the
	/// publisher under it with REMB on every video line that negotiated it.
	pub(crate) fn with_rate(mut self, mut limit: moq_net::bandwidth::Limit) -> Self {
		// One read sets both the meter and the cap `changed` compares against.
		let cap = limit.get();
		self.rate = Some(IngestRate {
			meter: Meter::new(cap, Instant::now()),
			history: rate::History::default(),
			limit,
			remb: Vec::new(),
			next_remb: Instant::now(),
			steered: cap.is_some(),
		});
		self
	}

	/// Open a locally offered media line after its answer has been applied.
	pub(crate) fn open_media(&mut self, mid: str0m::media::Mid) -> Result<()> {
		self.handle_media(mid)
	}

	/// Release the transport and return the finished tracks for late readers.
	pub fn finish(self) -> Result<Option<(moq_net::broadcast::Producer, Box<dyn MediaSink>)>> {
		match self.role {
			MediaRole::Ingest(mut sink, _) => Ok(Some((sink.finish()?, sink))),
			MediaRole::Egress(_) => Ok(None),
		}
	}

	/// A stop also cuts short an ongoing linger.
	pub async fn finish_ingest(self, stop: &moq_mux::Stop, linger: Duration) -> Result<()> {
		if let Some((broadcast, sink)) = self.finish()? {
			let tail = moq_mux::Linger::new([broadcast], sink, linger);
			tokio::select! {
				biased;
				_ = stop.stopped() => {},
				_ = tail.wait() => {},
			}
		}
		Ok(())
	}

	/// Only a peer close_notify or a drained local close ends cleanly.
	pub async fn run(&mut self) -> Result<()> {
		loop {
			let remb_at = self.rate.as_ref().and_then(IngestRate::remb_at);
			if let Some(egress) = &mut self.agent.egress
				&& let Some(req) = egress.take_ready_audio(Instant::now())
			{
				self.write(req)?;
			}
			let audio = self.agent.egress.as_ref().is_none_or(|e| e.audio_idle());
			let video = self.agent.egress.as_ref().is_none_or(|e| !e.pending());
			tokio::select! {
				// Egress writes get drained promptly; `Agent::drive` is cancel safe.
				biased;

				// A failed catalog, as every subscription fails once the source's route dies,
				// means nothing more will flow, so fail rather than idle. A clean end lets the
				// pumps serve what they still hold until the writes run dry. Polled before the
				// writes, which could otherwise stay ready and starve it; it completes once.
				ended = async {
					match &mut self.catalog {
						Catalog::Following(end) => end.join().await,
						_ => std::future::pending().await,
					}
				} => {
					if let Some(Err(err)) = ended {
						return Err(err);
					}
					self.catalog = Catalog::Ended;
					self.settle()?;
				}

				req = async {
					match self.writes_rx.as_mut() {
						Some(rx) => rx.recv(video).await,
						None => std::future::pending::<Option<WriteRequest>>().await,
					}
				}, if audio => match req {
					Some(req) => {
						if let Some(egress) = &mut self.agent.egress {
							match req.group {
								Group::Audio { .. } => {
									egress.offer_audio(req, Instant::now());
									continue;
								}
								Group::Video { start } => {
									if !egress.admit(req.mid, start, req.payload.len(), Instant::now()) {
										continue;
									}
								}
							}
						}
						self.write(req)?;
					}
					// The catalog ended and every pump has written its last frame: close once
					// str0m has sent them, so the peer learns at once that the broadcast is over.
					None => {
						self.writes_rx = None;
						self.agent.close();
					}
				},

				cap = async {
					match self.rate.as_mut() {
						Some(rate) => rate.limit.changed().await,
						None => std::future::pending().await,
					}
				} => {
					let rate = self.rate.as_mut().expect("only a rated session watches its cap");
					tracing::debug!(?cap, "ingest cap updated");
					rate.meter.set(cap, Instant::now());
					rate.steered |= cap.is_some();
					// REMB follows an update at once.
					rate.next_remb = Instant::now();
				}

				_ = async {
					match remb_at {
						Some(at) => kio::clock::sleep_until(at).await,
						None => std::future::pending().await,
					}
				} => self.send_remb(),

				event = self.agent.drive() => match event {
					Ok(None) => continue,
					Ok(Some(Event::Closed)) => return Ok(()),
					Ok(Some(event)) => {
						self.handle_event(event)?;
						self.settle()?;
					}
					// A local close has no Event::Closed. Wait for the agent to flush
					// the last datagrams before acknowledging the end to the caller.
					Err(crate::ice::Error::Closed) => {
						if matches!(self.role, MediaRole::Egress(_)) && self.writes_rx.is_none() {
							return Ok(());
						}
						return Err(Error::Rtc("peer connection lost".into()));
					}
					Err(crate::ice::Error::Timeout) => return Err(Error::IceTimeout),
					Err(crate::ice::Error::Rtc(err)) => return Err(Error::Rtc(err)),
					Err(crate::ice::Error::Socket(crate::ice::SocketError(err))) => return Err(Error::Io(err)),
				},
			}
		}
	}

	fn write(&mut self, req: WriteRequest) -> Result<()> {
		let wallclock = self.egress_clock.wallclock(req.time, Instant::now());
		let accepted = crate::egress::dispatch(&mut self.agent.rtc_mut(), &req, wallclock);
		if self.agent.egress.is_some() {
			// The guard drains all primary packets synchronously, before another
			// frame of this kind can enter str0m or the socket can send any of them.
			self.agent
				.rtc_mut()
				.handle_input(str0m::Input::Timeout(Instant::now().into_std()))
				.map_err(Error::rtc)?;
			if let Some(egress) = &mut self.agent.egress {
				egress.packetized(req.group, accepted.then_some(req.charge));
			}
		} else if accepted {
			let (bill, bytes) = req.charge;
			bill.deliver(bytes);
		}
		Ok(())
	}

	/// Once the catalog ended and the peer connected, open the negotiated lines and stop the
	/// source opening more, so its writes run dry once those lines' pumps finish. str0m opens
	/// the lines only once SRTP is up, all in the drain that connected, so a catalog that ends
	/// before the peer connects still has its lines served.
	fn settle(&mut self) -> Result<()> {
		if !matches!(self.catalog, Catalog::Ended) || !self.agent.rtc().is_connected() {
			return Ok(());
		}
		self.catalog = Catalog::Settled;
		while let Some(event) = self.agent.queued() {
			self.handle_event(event)?;
		}
		if let MediaRole::Egress(source) = &mut self.role {
			source.end();
		}
		Ok(())
	}

	fn handle_event(&mut self, event: Event) -> Result<()> {
		match event {
			Event::IceConnectionStateChange(state) => {
				tracing::debug!(?state, "ice state");
			}
			Event::MediaAdded(added) => self.handle_media(added.mid)?,
			Event::RawPacket(packet) => {
				// str0m reports authenticated payload after removing padding, before
				// depacketization. Incomplete frames count and empty BWE probes do not.
				if let Some(rate) = &mut self.rate
					&& let str0m::rtp::RawPacket::RtpRx(header, data) = *packet
					&& let Err(cap) = self
						.agent
						.charge_ingress(&mut rate.history, &mut rate.meter, &header, &data)
				{
					return Err(Error::RateLimited { cap: cap.rate });
				}
			}
			Event::MediaData(data) => {
				// Egress sessions never get here.
				if let MediaRole::Ingest(sink, ingest) = &mut self.role {
					let (mid, rid) = (data.mid, data.rid);
					let frame = Ingested {
						mid,
						keyframe: data.is_keyframe(),
						media_us: media_time_to_micros(&data.time),
						arrival: Instant::from_std(data.network_time),
						payload: bytes::Bytes::from_owner(data.data),
					};
					if ingest.frame(sink.as_mut(), frame, Instant::now())? {
						request_keyframe(&mut self.agent, mid, rid)?;
					}
				}
			}
			Event::SenderFeedback(feedback) => {
				if let MediaRole::Ingest(_, ingest) = &mut self.role {
					ingest.observe(feedback.mid, feedback.sender_info);
				}
			}
			Event::EgressBitrateEstimate(str0m::bwe::BweKind::Remb { estimate, mid }) => {
				// The receiver's ceiling for what we send. Egress forwards the catalog's renditions
				// rather than encoding, so there is no encoder to steer: only log it.
				tracing::debug!(?mid, bps = estimate.as_u64(), "peer sent REMB");
			}
			Event::KeyframeRequest(req) => {
				// PLI / FIR from the egress peer. For v1 we just log and
				// rely on the next natural keyframe from the MoQ source.
				tracing::debug!(?req, "keyframe request from peer");
			}
			_ => {}
		}
		Ok(())
	}

	fn handle_media(&mut self, mid: str0m::media::Mid) -> Result<()> {
		if self.opened_media.contains(&mid) {
			return Ok(());
		}

		// str0m's CodecConfig is the negotiated set; `remote_pts` lists this
		// `mid`'s share of it in the peer's order.
		let Some(media) = self.agent.rtc().media(mid) else {
			tracing::warn!(?mid, "negotiated media is missing; ignoring");
			return Ok(());
		};
		let kind = media.kind();
		let flow = match &self.role {
			MediaRole::Ingest(..) => MediaFlow::Ingest,
			MediaRole::Egress(_) => MediaFlow::Egress,
		};
		if !flow.accepts(media.direction()) {
			return Ok(());
		}
		let negotiated: Vec<_> = media
			.remote_pts()
			.iter()
			.filter_map(|pt| {
				self.agent
					.rtc()
					.codec_config()
					.params()
					.iter()
					.find(|p| p.pt() == *pt)
					.copied()
			})
			.collect();
		let Some(first) = negotiated.first() else {
			tracing::warn!(?mid, "no codec params for media; ignoring");
			return Ok(());
		};
		let spec = first.spec();
		self.opened_media.insert(mid);

		match &mut self.role {
			MediaRole::Ingest(sink, ingest) => {
				let codec = spec.codec;
				let audio_params = if codec.is_audio() {
					Some((spec.clock_rate.get(), spec.channels.unwrap_or(1) as u32))
				} else {
					None
				};
				let pli = negotiated.iter().any(|params| params.fb_pli());
				let line = Line {
					mid,
					kind,
					codec,
					audio_params,
					pli,
				};
				ingest.open(sink.as_mut(), line, Instant::now())?;
				// REMB only where the publisher negotiated it; str0m offers it on video alone.
				if let Some(rate) = &mut self.rate
					&& negotiated.iter().any(|params| params.fb_remb())
				{
					rate.remb.push(mid);
					rate.next_remb = Instant::now();
				}
			}
			// Any negotiated codec may be sent, so the catalog picks among all of them.
			MediaRole::Egress(source) => {
				let formats = negotiated
					.iter()
					.map(|params| Format {
						codec: params.spec().codec,
						pt: params.pt(),
						clock_rate: params.spec().clock_rate,
					})
					.collect();
				source.on_track(mid, formats)?;
			}
		}
		Ok(())
	}

	/// Ask the publisher for at most the steered rate on every video line that negotiated
	/// REMB, and schedule the next repeat.
	fn send_remb(&mut self) {
		let Some(rate) = &mut self.rate else {
			return;
		};
		rate.next_remb = Instant::now().saturating_add(REMB_INTERVAL);
		// Chrome rejects a REMB above signed 64-bit range (libwebrtc Remb::Parse).
		// Use the largest 18-bit mantissa and exponent that fit, including when
		// lifting a cap. Going silent would leave the previous ceiling in place.
		const MAX_REMB_BPS: u64 = ((1 << 18) - 1) << (63 - 18);
		let bps = rate
			.meter
			.cap()
			.map_or(MAX_REMB_BPS, |cap| rate::steer(cap).as_bps().min(MAX_REMB_BPS));
		let bitrate = str0m::bwe::Bitrate::bps(bps);
		let mut rtc = self.agent.rtc_mut();
		for &mid in &rate.remb {
			// One REMB per receive stream, simulcast layers included; a stream that has yet to
			// see its first packet gets the next one.
			let rids = match rtc.media(mid).map(|media| media.rids_rx()) {
				Some(str0m::media::Rids::Specific(rids)) => rids.iter().copied().map(Some).collect(),
				_ => vec![None],
			};
			let mut api = rtc.direct_api();
			for rid in rids {
				if let Some(stream) = api.stream_rx_by_mid(mid, rid) {
					stream.request_remb(bitrate);
				}
			}
		}
	}
}

/// Where an egress source's catalog stands.
enum Catalog {
	/// Followed until it stops, for why.
	Following(crate::task::Task<Result<()>>),
	/// Ended cleanly, with the source still opening lines until the peer connects.
	Ended,
	/// Opening no more lines: an ingest, or an egress whose catalog ended.
	Settled,
}

/// An ingest's cap: the meter that closes it past the cap plus burst, and the REMB that
/// steers the publisher under it.
struct IngestRate {
	meter: Meter,
	history: rate::History,
	/// Live cap updates.
	limit: moq_net::bandwidth::Limit,
	/// Video lines that negotiated REMB.
	remb: Vec<str0m::media::Mid>,
	next_remb: Instant,
	/// Whether a cap was ever set, so REMB has a ceiling to keep current.
	steered: bool,
}

impl IngestRate {
	/// When the next REMB is due, once a cap was set and there is a line to send it on.
	fn remb_at(&self) -> Option<Instant> {
		(self.steered && !self.remb.is_empty()).then_some(self.next_remb)
	}
}

/// Ask the publisher of `mid` for a keyframe with PLI.
fn request_keyframe(
	agent: &mut crate::ice::Agent,
	mid: str0m::media::Mid,
	rid: Option<str0m::media::Rid>,
) -> Result<()> {
	if let Some(mut writer) = agent.rtc_mut().writer(mid) {
		writer
			.request_keyframe(rid, str0m::media::KeyframeRequestKind::Pli)
			.map_err(Error::rtc)?;
	}
	Ok(())
}

/// A negotiated line an ingest session opens: what [`MediaSink::on_track`] is told, and whether the
/// publisher answers a keyframe request.
pub(crate) struct Line {
	pub mid: str0m::media::Mid,
	pub kind: str0m::media::MediaKind,
	pub codec: str0m::format::Codec,
	pub audio_params: Option<(u32, u32)>,
	/// Whether the line negotiated PLI.
	pub pli: bool,
}

/// One frame str0m depacketized on an ingest line.
pub(crate) struct Ingested {
	pub mid: str0m::media::Mid,
	pub keyframe: bool,
	/// The line's own RTP time, in microseconds from its random base.
	pub media_us: u64,
	/// When its first packet arrived.
	pub arrival: Instant,
	pub payload: bytes::Bytes,
}

/// The ingest half of a session: which of str0m's frames reach the [`MediaSink`], and where on the
/// session timeline.
#[derive(Default)]
pub(crate) struct Ingest {
	order: IngestOrder,
	clock: IngestClock,
}

impl Ingest {
	/// Open a negotiated line on `sink`.
	pub(crate) fn open(&mut self, sink: &mut dyn MediaSink, line: Line, now: Instant) -> Result<()> {
		let Line {
			mid,
			kind,
			codec,
			audio_params,
			pli,
		} = line;
		sink.on_track(mid, kind, codec, audio_params)?;
		self.order.open(mid, kind == str0m::media::MediaKind::Video, pli, now);
		Ok(())
	}

	/// Record a line's sender report.
	pub(crate) fn observe(&mut self, mid: str0m::media::Mid, sender: str0m::rtp::rtcp::SenderInfo) {
		self.clock.observe(mid, sender);
	}

	/// Hand `frame` to `sink` if its line admits it, on the session timeline, returning whether to
	/// ask the line's publisher for a keyframe.
	pub(crate) fn frame(&mut self, sink: &mut dyn MediaSink, frame: Ingested, now: Instant) -> Result<bool> {
		let Ingested {
			mid,
			keyframe,
			media_us,
			arrival,
			payload,
		} = frame;
		// Ordered on the line's own RTP time: the session timeline keeps each line strictly
		// increasing, which would hide a late frame.
		match self.order.admit(mid, keyframe, media_us, now) {
			Admit::Forward => {}
			Admit::Drop => return Ok(false),
			Admit::Request => return Ok(true),
		}
		let opens_group = keyframe || self.order.is_audio(mid);
		let mapped = self.clock.normalize(mid, arrival, media_us, opens_group);
		// A video step waits for a keyframe, which a publisher that sends one only when asked
		// never volunteers.
		let request = mapped.deferred && self.order.keyframe_due(mid, now);
		if mapped.stepped {
			sink.on_discontinuity(mid)?;
		}
		let timestamp_us = mapped.timestamp_us;
		sink.on_frame(mid, codec::Frame { timestamp_us, payload })?;
		Ok(request)
	}
}

/// Which ingested frames may reach the sink, line by line.
///
/// RTP can join a publisher mid-group, and deliver a packet late, as a retransmission does. A
/// frame that depends on a keyframe never seen cannot open a group, so a video line drops its
/// frames until its first keyframe, asking the publisher for one meanwhile where it negotiated
/// PLI. A late frame would rewind a group already published, so a line drops it too: audio,
/// whose every frame opens a group, anything not after its last frame, and video anything
/// before its last keyframe.
#[derive(Default)]
struct IngestOrder {
	lines: HashMap<str0m::media::Mid, IngestLine>,
}

/// Where one ingested line stands.
enum IngestLine {
	/// Video yet to see a keyframe, with when it may next ask for one: `None` without PLI.
	Keyless { request_at: Option<Instant> },
	/// Video forwarding, refusing anything before its last keyframe at `keyframe`, and with when
	/// it may next ask for one (`None` without PLI) to take a deferred timeline step.
	Video { keyframe: u64, request_at: Option<Instant> },
	/// Audio forwarding, refusing anything not after its last frame at `last`.
	Audio { last: Option<u64> },
}

/// What to do with an ingested frame.
#[derive(Debug, PartialEq, Eq)]
enum Admit {
	/// Hand it to the sink.
	Forward,
	/// Drop it.
	Drop,
	/// Drop it and ask the publisher for a keyframe.
	Request,
}

impl IngestOrder {
	/// Start ordering `mid`'s frames; a video line asks for its first keyframe with PLI if `pli`.
	fn open(&mut self, mid: str0m::media::Mid, video: bool, pli: bool, now: Instant) {
		let line = match video {
			true => IngestLine::Keyless {
				request_at: pli.then_some(now),
			},
			false => IngestLine::Audio { last: None },
		};
		self.lines.insert(mid, line);
	}

	/// Whether `mid` is an audio line, whose every frame opens a group.
	fn is_audio(&self, mid: str0m::media::Mid) -> bool {
		matches!(self.lines.get(&mid), Some(IngestLine::Audio { .. }))
	}

	/// Whether to ask `mid`, a video line that deferred a timeline step, for a keyframe now: at
	/// most once an interval, and never without PLI.
	fn keyframe_due(&mut self, mid: str0m::media::Mid, now: Instant) -> bool {
		match self.lines.get_mut(&mid) {
			Some(IngestLine::Video {
				request_at: Some(at), ..
			}) if now >= *at => {
				*at = now.saturating_add(KEYFRAME_REQUEST_INTERVAL);
				true
			}
			_ => false,
		}
	}

	/// Whether a frame on `mid` at its line's RTP time `timestamp_us` reaches the sink, and whether
	/// to ask for a keyframe.
	fn admit(&mut self, mid: str0m::media::Mid, keyframe: bool, timestamp_us: u64, now: Instant) -> Admit {
		let Some(line) = self.lines.get_mut(&mid) else {
			return Admit::Forward;
		};
		match line {
			IngestLine::Keyless { request_at } if !keyframe => match request_at {
				Some(at) if now >= *at => {
					*at = now.saturating_add(KEYFRAME_REQUEST_INTERVAL);
					Admit::Request
				}
				_ => Admit::Drop,
			},
			IngestLine::Keyless { request_at } => {
				*line = IngestLine::Video {
					keyframe: timestamp_us,
					request_at: *request_at,
				};
				Admit::Forward
			}
			IngestLine::Video { keyframe: floor, .. } if timestamp_us < *floor => Admit::Drop,
			IngestLine::Video { keyframe: floor, .. } => {
				if keyframe {
					*floor = timestamp_us;
				}
				Admit::Forward
			}
			IngestLine::Audio { last: Some(last) } if timestamp_us <= *last => Admit::Drop,
			IngestLine::Audio { last } => {
				*last = Some(timestamp_us);
				Admit::Forward
			}
		}
	}
}

/// Per-session clock that rebases each ingested track's raw RTP timestamps onto
/// one timeline so audio and video stay in sync.
///
/// str0m hands us the RTP header timestamp verbatim
/// ([`MediaData::time`](str0m::media::MediaData::time)). Per RFC 3550 that base
/// is random and independent for each track, and str0m applies no RTCP
/// sender-report correlation, so publishing the values as-is would desync audio
/// from video (their bases differ by hours) and start the broadcast at an
/// arbitrary offset. Until every track has an RTCP sender report, we anchor each
/// track on its first frame's arrival. Once reports are available, their common
/// NTP clock replaces arrival time as the cross-track reference. The NTP epoch
/// is chosen so the transition can only move timestamps forward, never rewind a
/// track that has already been published.
#[derive(Default)]
pub(crate) struct IngestClock {
	/// Arrival time of the first frame seen in the session; the timeline origin.
	arrival_epoch: Option<Instant>,
	/// Remote NTP time corresponding to timestamp zero on the published timeline.
	ntp_epoch_us: Option<i128>,
	tracks: HashMap<str0m::media::Mid, IngestTrackClock>,
}

impl IngestClock {
	/// Record the newest RTP-to-NTP correlation for a track.
	///
	/// A report outside the wall range is ignored, keeping the track on arrival
	/// time: RFC 3550 lets a sender without a wall clock report NTP time zero. So is
	/// one ahead of the track's first packet, as FFmpeg sends: str0m learns the clock
	/// rate from that packet, and until then counts the RTP ticks as seconds.
	fn observe(&mut self, mid: str0m::media::Mid, sender: str0m::rtp::rtcp::SenderInfo) {
		if sender.rtp_time.frequency() == str0m::media::Frequency::SECONDS {
			tracing::debug!(?mid, "ignoring a sender report ahead of its media");
			return;
		}
		let Ok(anchor) = SenderAnchor::new(sender) else {
			tracing::debug!(?mid, "ignoring a sender report outside the wall range");
			return;
		};
		self.tracks.entry(mid).or_default().sender = Some(anchor);
		self.establish_ntp_epoch();
	}

	/// Map a raw RTP-derived microsecond timestamp onto the session timeline.
	/// `arrival` is the packet's network time
	/// ([`MediaData::network_time`](str0m::media::MediaData::network_time)).
	///
	/// A track's timeline steps when the sender reports replace arrival time, by as much as the
	/// arrival skew between tracks was. A step is only taken by a frame that `opens_group`, which a
	/// reader can be told is a break ([`Mapped::stepped`]): the readers' clocks follow a track
	/// that continues, and would read the step as drift. A frame that continues a group keeps the
	/// track's timeline until the next one that opens a group.
	fn normalize(&mut self, mid: str0m::media::Mid, arrival: Instant, media_us: u64, opens_group: bool) -> Mapped {
		let epoch = *self.arrival_epoch.get_or_insert(arrival);
		let track = self.tracks.entry(mid).or_default();
		let offset = *track.arrival_offset_us.get_or_insert_with(|| {
			// Signed wall delta from the epoch: a track whose first frame we dequeue
			// after the epoch frame may have actually arrived *before* it, and that
			// lead must pull its timeline earlier (not clamp to the epoch via an
			// unsigned subtraction) so it stays in sync.
			let wall_us = if arrival >= epoch {
				arrival.duration_since(epoch).as_micros() as i64
			} else {
				-(epoch.duration_since(arrival).as_micros() as i64)
			};
			wall_us as i128 - media_us as i128
		});
		let fallback = to_u64(media_us as i128 + offset);
		let previous = track.last_output_us;
		// Where the track's last frame puts this one if its timeline just continues, never
		// behind it: a reordered picture decodes before the last, as its media time says.
		let continued = previous.zip(track.last_media_us).map(|(output, media)| {
			let next = output as i128 + media_us as i128 - media as i128;
			to_u64(next.max(output as i128 + 1))
		});
		track.last_media_us = Some(media_us);
		track.last_output_us = Some(fallback);

		self.establish_ntp_epoch();
		let mapped = self
			.ntp_epoch_us
			.zip(self.tracks.get(&mid).and_then(|track| track.sender))
			.map(|(epoch, sender)| to_u64(sender.capture_time_us(media_us) - epoch));
		let output = match mapped {
			// The epoch chosen during the transition makes `mapped >= fallback`.
			// Later sender reports can make tiny clock corrections, so retain strict
			// monotonicity if one would otherwise move this track backwards.
			Some(mapped) => mapped.max(previous.map_or(fallback, |last| last.saturating_add(1))),
			None => fallback,
		};
		let step = continued.is_some_and(|continued| output > continued.saturating_add(STEP_US));
		let (output, stepped, deferred) = match continued {
			Some(continued) if step && !opens_group => (continued, false, true),
			_ => (output, step, false),
		};
		self.tracks.get_mut(&mid).expect("track was inserted").last_output_us = Some(output);
		Mapped {
			timestamp_us: output,
			stepped,
			deferred,
		}
	}

	/// Switch to the sender's common clock once every negotiated track has both
	/// a media sample and an RTCP sender report.
	fn establish_ntp_epoch(&mut self) {
		// A single RTP clock needs rebasing but no cross-track synchronization.
		// Waiting for two observed tracks also avoids a dormant negotiated m-line
		// preventing active audio and video from ever switching to sender reports.
		if self.ntp_epoch_us.is_some() || self.tracks.len() < 2 {
			return;
		}

		let mut epoch = i128::MAX;
		for track in self.tracks.values() {
			let (Some(sender), Some(media_us), Some(output_us)) =
				(track.sender, track.last_media_us, track.last_output_us)
			else {
				return;
			};
			// Choosing the minimum candidate makes every track's NTP-derived
			// timestamp at least its last published timestamp. The common timeline
			// may jump forward, but no individual track can rewind.
			epoch = epoch.min(sender.capture_time_us(media_us) - output_us as i128);
		}
		self.ntp_epoch_us = Some(epoch);
	}
}

/// How far a frame may land ahead of where its track's timeline continues before it is a step: a
/// sender report's own correction, which readers absorb, stays under it.
const STEP_US: u64 = 20_000;

/// A frame's place on the session timeline.
struct Mapped {
	timestamp_us: u64,
	/// The frame opens a group the track's timeline stepped to, which no earlier frame led to.
	stepped: bool,
	/// The track's timeline should step but this frame continues a group, so it waits for the
	/// next keyframe.
	deferred: bool,
}

#[derive(Default)]
struct IngestTrackClock {
	arrival_offset_us: Option<i128>,
	sender: Option<SenderAnchor>,
	last_media_us: Option<u64>,
	last_output_us: Option<u64>,
}

#[derive(Clone, Copy)]
struct SenderAnchor {
	ntp_us: i128,
	rtp_us: i128,
}

impl SenderAnchor {
	fn new(sender: str0m::rtp::rtcp::SenderInfo) -> std::result::Result<Self, kio::clock::OutOfRange> {
		let wall = kio::clock::Wall::try_from(sender.ntp_time)?;
		Ok(Self {
			ntp_us: wall.saturating_duration_since(kio::clock::Wall::UNIX_EPOCH).as_micros() as i128,
			rtp_us: media_time_to_micros(&sender.rtp_time) as i128,
		})
	}

	fn capture_time_us(self, media_us: u64) -> i128 {
		self.ntp_us + media_us as i128 - self.rtp_us
	}
}

fn to_u64(value: i128) -> u64 {
	value.clamp(0, u64::MAX as i128) as u64
}

/// Log a finished session at the right level, keeping normal WebRTC churn out of the
/// warning stream. `role` labels the path (e.g. `"whip server"`).
pub(crate) fn end(role: &str, result: Result<()>) -> Result<()> {
	match &result {
		Ok(()) => tracing::debug!(role, "session ended"),
		// An abandoned offer (peer answered but never connected) is normal churn, not
		// a failure: keep it out of the warning stream.
		Err(Error::IceTimeout) => tracing::debug!(role, "session ended: ICE never connected"),
		Err(err) => tracing::warn!(%err, role, "session ended"),
	}
	result
}

/// Convert a str0m [`MediaTime`](str0m::media::MediaTime) to microseconds.
fn media_time_to_micros(time: &str0m::media::MediaTime) -> u64 {
	// MediaTime stores `numer / denom` seconds; cast through i128 so the
	// product doesn't overflow at 90 kHz video timestamps.
	let numer = time.numer() as i128;
	let denom = time.denom() as i128;
	if denom == 0 {
		return 0;
	}
	let micros = (numer.saturating_mul(1_000_000)) / denom;
	micros.max(0) as u64
}

/// Type-erased map of `Mid` -> codec bridge, populated as `MediaAdded`
/// events arrive on the ingest side.
pub(crate) struct Bridges {
	inner: HashMap<str0m::media::Mid, Box<dyn codec::Bridge>>,
	/// The finished bridges' tracks, served until the bridges are dropped.
	finished: Vec<codec::Finished>,
}

impl Bridges {
	pub fn new() -> Self {
		Self {
			inner: HashMap::new(),
			finished: Vec::new(),
		}
	}

	pub fn insert(&mut self, mid: str0m::media::Mid, bridge: Box<dyn codec::Bridge>) {
		self.inner.insert(mid, bridge);
	}

	pub fn push(&mut self, mid: str0m::media::Mid, frame: codec::Frame) -> Result<()> {
		if let Some(bridge) = self.inner.get_mut(&mid) {
			bridge.push(frame)?;
		}
		Ok(())
	}

	/// Mark a break in `mid`'s track before its next frame.
	pub fn discontinuity(&mut self, mid: str0m::media::Mid) -> Result<()> {
		if let Some(bridge) = self.inner.get_mut(&mid) {
			bridge.discontinuity()?;
		}
		Ok(())
	}

	/// Finish every bridge's track after the final frame.
	pub fn finish(&mut self) -> Result<()> {
		for bridge in std::mem::take(&mut self.inner).into_values() {
			self.finished.push(bridge.finish()?);
		}
		Ok(())
	}
}

/// Build a [`Rtc`] with `CodecConfig` restricted to the supplied codecs.
///
/// Used by the two egress paths so we don't advertise codecs we have no
/// source for in the catalog (WHIP client) or accept incoming codecs we
/// can't fulfil (WHEP server). For both, the negotiated SDP intersects with
/// what we can actually deliver, so `MediaAdded` only fires for codecs that
/// [`crate::egress::EgressSource`] can match to a rendition.
pub fn rtc_config_with_codecs(codecs: &[str0m::format::Codec]) -> str0m::RtcConfig {
	use str0m::format::Codec;
	// str0m fulfils NACK resends from the video send buffer (default 1000
	// packets). MoQ has no PLI path back to the publisher, so a late joiner's
	// recovery is whatever the peer can NACK out of this buffer while the current
	// group is still in flight. Widen it so a large keyframe plus the rest of the
	// group stays recoverable instead of aging out after ~1000 packets.
	let mut config = rtc_config()
		.clear_codecs()
		.set_send_buffer_video(EGRESS_SEND_BUFFER_VIDEO)
		.set_rtcp_report_interval_audio(EGRESS_AUDIO_REPORT_INTERVAL);
	for c in codecs {
		config = match c {
			Codec::Opus => config.enable_opus(true, false),
			Codec::H264 => config.enable_h264(true),
			Codec::H265 => config.enable_h265(true),
			Codec::Vp8 => config.enable_vp8(true),
			Codec::Vp9 => config.enable_vp9(true),
			Codec::Av1 => config.enable_av1(true),
			// Any other codec str0m grows is one we have no egress source for.
			_ => config,
		};
	}
	config
}

/// A str0m config on rind's crypto.
pub(crate) fn rtc_config() -> str0m::RtcConfig {
	str0m::RtcConfig::new()
		.set_crypto_provider(Arc::new(rind_str0m::default_provider()))
		.set_dtls_version(str0m::config::DtlsVersion::Auto)
}

/// Build a codec-restricted [`Rtc`] for the client egress path (which lets
/// str0m mint its own ICE credentials). The server egress path uses
/// [`rtc_config_with_codecs`] directly so it can inject the mux's known
/// credentials before building.
pub fn rtc_with_codecs(codecs: &[str0m::format::Codec]) -> Rtc {
	rtc_config_with_codecs(codecs).build(kio::clock::now().into_std())
}

/// Bind an ephemeral UDP socket for a single client session, read by its own
/// [`crate::ice::reader`], advertising the bound address (loopback when it is
/// unspecified).
///
/// The client paths are 1:1 (one socket per dialed session, no demux); the
/// server paths share one socket via `crate::server::mux` instead.
pub async fn bind_udp(policy: kuic_sock::DialPolicy) -> Result<crate::ice::Socket> {
	let udp = UdpSocket::bind(("0.0.0.0", 0)).await?;
	#[cfg(windows)]
	ignore_icmp_unreachable(&udp)?;
	let udp = Arc::new(udp);
	let locals = advertised_candidates(&[], udp.local_addr()?)?;
	let mut socket = crate::ice::Socket::new(udp.clone(), locals, crate::ice::reader(udp))?;
	socket.policy = policy;
	Ok(socket)
}

/// Windows reports an ICMP port unreachable (`WSAECONNRESET`) or TTL expired
/// (`WSAENETRESET`) on an unconnected UDP socket at its next receive, which would end
/// the session over one ICE check to a dead or looping candidate. Other platforms
/// report them only when asked (`IP_RECVERR` on Linux), so there a receive error is
/// the socket failing.
#[cfg(windows)]
fn ignore_icmp_unreachable(udp: &UdpSocket) -> std::io::Result<()> {
	use std::os::windows::io::AsRawSocket;
	use windows_sys::Win32::Networking::WinSock::{SIO_UDP_CONNRESET, SIO_UDP_NETRESET, SOCKET_ERROR, WSAIoctl};

	for control in [SIO_UDP_CONNRESET, SIO_UDP_NETRESET] {
		let enabled: u32 = 0;
		let mut returned = 0u32;
		// SAFETY: the socket is open for the call, the input buffer is a live BOOL of the
		// size given, and no output buffer, overlapped, or completion routine is passed.
		let result = unsafe {
			WSAIoctl(
				udp.as_raw_socket() as _,
				control,
				(&raw const enabled).cast(),
				size_of_val(&enabled) as u32,
				std::ptr::null_mut(),
				0,
				&mut returned,
				std::ptr::null_mut(),
				None,
			)
		};
		if result == SOCKET_ERROR {
			return Err(std::io::Error::last_os_error());
		}
	}
	Ok(())
}

/// The ICE host candidates to advertise for a socket bound at `local`, validated.
pub(crate) fn advertised_candidates(advertise: &[SocketAddr], local: SocketAddr) -> Result<Vec<SocketAddr>> {
	let port = local.port();
	let candidates = if advertise.is_empty() {
		let ip = match local.ip() {
			IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
			IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
			ip => ip,
		};

		let candidate = SocketAddr::new(ip, port);
		if candidate != local {
			tracing::info!(bound = %local, advertised = %candidate, "webrtc udp bind is unspecified, advertising loopback ICE candidate");
		}
		vec![candidate]
	} else {
		// Sent as given: a NAT or load balancer may forward another public port to
		// the bound one. Port 0 asks for the bound port.
		advertise
			.iter()
			.map(|addr| match addr.port() {
				0 => SocketAddr::new(addr.ip(), port),
				_ => *addr,
			})
			.collect()
	};

	for addr in &candidates {
		Candidate::host(*addr, "udp").map_err(Error::rtc)?;
	}
	Ok(candidates)
}

#[cfg(test)]
mod tests {
	use std::time::{Duration, UNIX_EPOCH};

	use str0m::media::Mid;
	use str0m::rtp::Ssrc;
	use str0m::rtp::rtcp::SenderInfo;

	use super::*;

	/// A video line drops its frames until its first keyframe, asking for one at once and then
	/// at most once an interval, and forwards everything after it; a line without PLI waits
	/// without asking.
	#[test]
	fn video_waits_for_its_first_keyframe() {
		let mut order = IngestOrder::default();
		let (video, silent) = (Mid::from("1"), Mid::from("2"));
		let t0 = Instant::now();
		order.open(video, true, true, t0);
		order.open(silent, true, false, t0);

		assert_eq!(order.admit(video, false, 0, t0), Admit::Request);
		let early = t0.saturating_add(KEYFRAME_REQUEST_INTERVAL - Duration::from_millis(1));
		assert_eq!(order.admit(video, false, 33_000, early), Admit::Drop);
		let due = t0.saturating_add(KEYFRAME_REQUEST_INTERVAL);
		assert_eq!(order.admit(video, false, 66_000, due), Admit::Request);
		assert_eq!(order.admit(video, true, 100_000, due), Admit::Forward);
		assert_eq!(order.admit(video, false, 133_000, due), Admit::Forward);

		let late = t0.saturating_add(KEYFRAME_REQUEST_INTERVAL * 5);
		assert_eq!(order.admit(silent, false, 0, late), Admit::Drop);
		assert_eq!(order.admit(silent, true, 33_000, late), Admit::Forward);
	}

	/// A late frame is dropped where it would rewind a published group: audio anything not
	/// after its last frame, video anything before its last keyframe. A video delta may still
	/// dip below another delta, as a reordered picture does.
	#[test]
	fn late_frames_are_dropped() {
		let mut order = IngestOrder::default();
		let (audio, video) = (Mid::from("0"), Mid::from("1"));
		let t0 = Instant::now();
		order.open(audio, false, false, t0);
		order.open(video, true, false, t0);

		assert_eq!(order.admit(audio, false, 40_000, t0), Admit::Forward);
		assert_eq!(order.admit(audio, false, 20_000, t0), Admit::Drop);
		assert_eq!(order.admit(audio, false, 40_000, t0), Admit::Drop);
		assert_eq!(order.admit(audio, false, 60_000, t0), Admit::Forward);

		assert_eq!(order.admit(video, true, 100_000, t0), Admit::Forward);
		assert_eq!(order.admit(video, false, 166_000, t0), Admit::Forward);
		assert_eq!(order.admit(video, false, 133_000, t0), Admit::Forward);
		assert_eq!(order.admit(video, false, 66_000, t0), Admit::Drop);
		assert_eq!(order.admit(video, true, 66_000, t0), Admit::Drop);
		assert_eq!(order.admit(video, true, 200_000, t0), Admit::Forward);
		assert_eq!(order.admit(video, false, 166_000, t0), Admit::Drop);
	}

	#[test]
	fn sender_reports_outside_the_wall_range_are_ignored() {
		let mut clock = IngestClock::default();
		let audio = Mid::from("0");
		let video = Mid::from("1");
		let t0 = Instant::now();
		assert_eq!(normalize(&mut clock, audio, t0, 0), 0);
		assert_eq!(
			normalize(&mut clock, video, t0.saturating_add(Duration::from_millis(50)), 0),
			50_000
		);

		// NTP time zero (1900), which a sender without a wall clock may report, and past 2554.
		let ntp_zero = UNIX_EPOCH - Duration::from_secs(2_208_988_800);
		clock.observe(audio, sender_info(1, ntp_zero, 0));
		clock.observe(
			video,
			sender_info(2, UNIX_EPOCH + Duration::from_secs(18_446_744_074), 0),
		);
		assert!(clock.tracks.values().all(|track| track.sender.is_none()));

		// Both tracks stay on arrival time.
		assert_eq!(
			normalize(&mut clock, audio, t0.saturating_add(Duration::from_secs(1)), 1_000_000),
			1_000_000
		);
		assert_eq!(
			normalize(
				&mut clock,
				video,
				t0.saturating_add(Duration::from_millis(1_050)),
				1_000_000
			),
			1_050_000
		);
		assert!(SenderAnchor::new(sender_info(1, UNIX_EPOCH, 0)).is_ok());
	}

	#[test]
	fn media_flow_respects_negotiated_direction() {
		use str0m::media::Direction::{Inactive, RecvOnly, SendOnly, SendRecv};

		assert!(MediaFlow::Ingest.accepts(RecvOnly));
		assert!(MediaFlow::Ingest.accepts(SendRecv));
		assert!(!MediaFlow::Ingest.accepts(SendOnly));
		assert!(!MediaFlow::Ingest.accepts(Inactive));

		assert!(MediaFlow::Egress.accepts(SendOnly));
		assert!(MediaFlow::Egress.accepts(SendRecv));
		assert!(!MediaFlow::Egress.accepts(RecvOnly));
		assert!(!MediaFlow::Egress.accepts(Inactive));
	}

	#[test]
	fn advertised_candidates_use_loopback_for_unspecified_ipv4() {
		let local: SocketAddr = "0.0.0.0:4444".parse().unwrap();
		let candidates = advertised_candidates(&[], local).unwrap();
		assert_eq!(candidates, vec!["127.0.0.1:4444".parse().unwrap()]);
	}

	#[test]
	fn advertised_candidates_use_loopback_for_unspecified_ipv6() {
		let local: SocketAddr = "[::]:4444".parse().unwrap();
		let candidates = advertised_candidates(&[], local).unwrap();
		assert_eq!(candidates, vec!["[::1]:4444".parse().unwrap()]);
	}

	#[test]
	fn advertised_candidates_keep_bound_address_when_specific() {
		let local: SocketAddr = "127.0.0.1:4444".parse().unwrap();
		assert_eq!(advertised_candidates(&[], local).unwrap(), vec![local]);
	}

	#[test]
	fn advertised_candidates_reject_configured_unspecified_addresses() {
		let local: SocketAddr = "127.0.0.1:4444".parse().unwrap();
		let advertised = vec!["0.0.0.0:1000".parse().unwrap()];
		assert!(advertised_candidates(&advertised, local).is_err());
	}

	#[test]
	fn ingest_clock_tracks_rtp_delta_within_track() {
		let mut clock = IngestClock::default();
		let mid = Mid::from("0");
		let t0 = Instant::now();
		// Raw RTP base is a large random value; the first frame must map to 0.
		assert_eq!(normalize(&mut clock, mid, t0, 5_000_000_000), 0);
		// A later frame advances by the RTP delta, not by arrival jitter.
		let arrival = t0.saturating_add(Duration::from_millis(17)); // jittered arrival, ignored after anchor
		assert_eq!(normalize(&mut clock, mid, arrival, 5_000_020_000), 20_000);
	}

	#[test]
	fn ingest_clock_keeps_tracks_in_sync_via_arrival() {
		let mut clock = IngestClock::default();
		let audio = Mid::from("0");
		let video = Mid::from("1");
		let t0 = Instant::now();
		// Audio anchors the session at 0 with its own random RTP base.
		assert_eq!(normalize(&mut clock, audio, t0, 1_000_000_000), 0);
		// Video's first frame arrives 5 ms later with an unrelated RTP base; it
		// must land at +5 ms on the shared timeline, not at video's raw base.
		let video_arrival = t0.saturating_add(Duration::from_millis(5));
		assert_eq!(normalize(&mut clock, video, video_arrival, 8_000_000_000), 5_000);
		// And then track its own RTP delta.
		assert_eq!(
			normalize(
				&mut clock,
				video,
				video_arrival.saturating_add(Duration::from_millis(33)),
				8_000_033_000
			),
			38_000
		);
	}

	#[test]
	fn ingest_clock_handles_track_arriving_before_epoch() {
		let mut clock = IngestClock::default();
		let audio = Mid::from("0");
		let video = Mid::from("1");
		let t0 = Instant::now();
		// Audio's MediaData is dequeued first and sets the epoch at t0.
		assert_eq!(normalize(&mut clock, audio, t0, 1_000_000), 0);
		// Video's first frame actually arrived 5 ms *before* the epoch. Its lead
		// pulls the start below zero (clamped to 0), and a frame 33 ms into video
		// lands 28 ms onto the shared timeline (33 ms - the 5 ms head start).
		let video_arrival = t0.saturating_sub(Duration::from_millis(5));
		assert_eq!(normalize(&mut clock, video, video_arrival, 8_000_000), 0);
		assert_eq!(
			normalize(
				&mut clock,
				video,
				video_arrival.saturating_add(Duration::from_millis(33)),
				8_033_000
			),
			28_000
		);
	}

	#[test]
	fn ingest_clock_replaces_arrival_jitter_with_sender_report_sync() {
		let mut clock = IngestClock::default();
		let audio = Mid::from("0");
		let video = Mid::from("1");
		let t0 = Instant::now();
		let audio_base = 1_000_000_000;
		let video_base = 8_000_000_000;

		assert_eq!(normalize(&mut clock, audio, t0, audio_base), 0);
		assert_eq!(
			normalize(
				&mut clock,
				video,
				t0.saturating_add(Duration::from_millis(50)),
				video_base
			),
			50_000
		);
		assert_eq!(
			normalize(
				&mut clock,
				audio,
				t0.saturating_add(Duration::from_secs(1)),
				audio_base + 1_000_000
			),
			1_000_000
		);
		assert_eq!(
			normalize(
				&mut clock,
				video,
				t0.saturating_add(Duration::from_millis(1_050)),
				video_base + 1_000_000,
			),
			1_050_000
		);

		// Both reports identify the same capture instant despite unrelated RTP
		// bases. The 50 ms first-packet arrival skew must disappear permanently.
		let report_time = UNIX_EPOCH + Duration::from_secs(1_700_000_001);
		clock.observe(audio, sender_info(1, report_time, audio_base + 1_000_000));
		clock.observe(video, sender_info(2, report_time, video_base + 1_000_000));

		let audio_time = normalize(
			&mut clock,
			audio,
			t0.saturating_add(Duration::from_millis(1_020)),
			audio_base + 1_020_000,
		);
		let video_time = normalize(
			&mut clock,
			video,
			t0.saturating_add(Duration::from_millis(1_070)),
			video_base + 1_020_000,
		);
		assert_eq!(audio_time, video_time);
		assert_eq!(audio_time, 1_070_000);
	}

	/// `mid`'s frame as the timeline maps it, every frame opening a group.
	fn normalize(clock: &mut IngestClock, mid: Mid, arrival: Instant, media_us: u64) -> u64 {
		clock.normalize(mid, arrival, media_us, true).timestamp_us
	}

	/// The sender reports step the track that arrived earlier than the other forward, once, by the
	/// arrival skew they replace: audio, whose every frame opens a group, takes the step and says
	/// so, and video keeps its timeline through its deltas and takes it at its next keyframe.
	#[test]
	fn the_sender_reports_step_a_track_where_a_group_opens() {
		let mut clock = IngestClock::default();
		let audio = Mid::from("0");
		let video = Mid::from("1");
		let t0 = Instant::now();
		let (audio_base, video_base) = (1_000_000_000, 8_000_000_000);
		// A frame of media time `ms` that arrived `late` ms after it was captured.
		let frame = |clock: &mut IngestClock, mid, ms: u64, late: u64, base: u64, opens_group| {
			let arrival = t0.saturating_add(Duration::from_millis(ms + late));
			clock.normalize(mid, arrival, base + ms * 1_000, opens_group)
		};

		// Video arrives 300 ms behind audio, though both were captured at the same instant.
		for ms in (0..1_000).step_by(20) {
			assert!(!frame(&mut clock, audio, ms, 0, audio_base, true).stepped);
			assert!(!frame(&mut clock, video, ms, 300, video_base, ms == 0).stepped);
		}

		// Both reports name one capture instant for media time 1 s.
		let report_time = UNIX_EPOCH + Duration::from_secs(1_700_000_001);
		clock.observe(audio, sender_info(1, report_time, audio_base + 1_000_000));
		clock.observe(video, sender_info(2, report_time, video_base + 1_000_000));

		// Audio was placed 300 ms ahead of where it belongs next to video, and no track may
		// rewind, so audio moves forward and video stays.
		let audio_next = frame(&mut clock, audio, 1_000, 0, audio_base, true);
		assert!(audio_next.stepped, "audio takes the step");
		assert_eq!(audio_next.timestamp_us, 1_300_000);
		let delta = frame(&mut clock, video, 1_000, 300, video_base, false);
		assert!(!delta.stepped, "a video delta continues its group");
		assert_eq!(delta.timestamp_us, 1_300_000);
		// Neither steps again.
		for ms in (1_020..2_000).step_by(20) {
			assert!(!frame(&mut clock, audio, ms, 0, audio_base, true).stepped);
			assert!(!frame(&mut clock, video, ms, 300, video_base, false).stepped);
		}
	}

	/// FFmpeg reports before its first packet, when str0m still counts the RTP ticks as seconds.
	/// Reading those would put the tracks years apart.
	#[test]
	fn a_report_ahead_of_its_media_is_ignored() {
		let mut clock = IngestClock::default();
		let (audio, video) = (Mid::from("0"), Mid::from("1"));
		let t0 = Instant::now();
		let start = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
		// (track, RTP clock rate, first RTP timestamp).
		let tracks = [(audio, 48_000, 1_152_523_129), (video, 90_000, 4_000_000_000)];
		for (mid, _, ticks) in tracks {
			let mut early = sender_info(1, start, 0);
			early.rtp_time = str0m::media::MediaTime::from_secs(ticks);
			clock.observe(mid, early);
		}
		for second in 0..3 {
			for (mid, rate, ticks) in tracks {
				let media_us = ticks * 1_000_000 / rate + second * 1_000_000;
				let arrival = t0.saturating_add(Duration::from_secs(second));
				assert_eq!(normalize(&mut clock, mid, arrival, media_us), second * 1_000_000);
				let report = sender_info(1, start + Duration::from_secs(second), media_us);
				clock.observe(mid, report);
			}
		}
	}

	/// A video line with its timeline stepping forward keeps it through the deltas of its group and
	/// takes it, saying so, at the keyframe that opens the next.
	#[test]
	fn video_takes_a_step_at_its_next_keyframe() {
		let mut clock = IngestClock::default();
		let audio = Mid::from("0");
		let video = Mid::from("1");
		let t0 = Instant::now();
		let (audio_base, video_base) = (1_000_000_000, 8_000_000_000);
		let frame = |clock: &mut IngestClock, mid, ms: u64, late: u64, base: u64, opens_group| {
			let arrival = t0.saturating_add(Duration::from_millis(ms + late));
			clock.normalize(mid, arrival, base + ms * 1_000, opens_group)
		};

		// Audio arrives 300 ms behind video, so video steps forward once the reports arrive.
		for ms in (0..1_000).step_by(40) {
			assert!(!frame(&mut clock, video, ms, 0, video_base, ms == 0).stepped);
			assert!(!frame(&mut clock, audio, ms, 300, audio_base, true).stepped);
		}
		let report_time = UNIX_EPOCH + Duration::from_secs(1_700_000_001);
		clock.observe(audio, sender_info(1, report_time, audio_base + 1_000_000));
		clock.observe(video, sender_info(2, report_time, video_base + 1_000_000));

		for ms in (1_000..1_200).step_by(40) {
			let delta = frame(&mut clock, video, ms, 0, video_base, false);
			assert!(!delta.stepped, "{ms}");
			assert!(delta.deferred, "{ms}: a deferred step asks for a keyframe");
			assert_eq!(delta.timestamp_us, ms * 1_000, "a delta continues its group");
		}
		let key = frame(&mut clock, video, 1_200, 0, video_base, true);
		assert!(key.stepped, "the keyframe takes the step");
		assert!(!key.deferred);
		assert_eq!(key.timestamp_us, 1_500_000);
		let after = frame(&mut clock, video, 1_240, 0, video_base, false);
		assert!(!after.stepped && !after.deferred);
	}

	/// A video line that deferred a step asks for a keyframe at once and then at most once an
	/// interval, as long as it negotiated PLI.
	#[test]
	fn a_deferred_step_asks_for_a_keyframe() {
		let mut order = IngestOrder::default();
		let (video, silent, audio) = (Mid::from("1"), Mid::from("2"), Mid::from("0"));
		let t0 = Instant::now();
		order.open(video, true, true, t0);
		order.open(silent, true, false, t0);
		order.open(audio, false, true, t0);
		for mid in [video, silent] {
			assert_eq!(order.admit(mid, true, 0, t0), Admit::Forward);
		}

		assert!(order.keyframe_due(video, t0));
		let early = t0.saturating_add(KEYFRAME_REQUEST_INTERVAL - Duration::from_millis(1));
		assert!(!order.keyframe_due(video, early));
		assert!(order.keyframe_due(video, t0.saturating_add(KEYFRAME_REQUEST_INTERVAL)));

		let late = t0.saturating_add(KEYFRAME_REQUEST_INTERVAL * 5);
		assert!(!order.keyframe_due(silent, late), "no PLI, no request");
		assert!(!order.keyframe_due(audio, late), "audio opens a group on every frame");
	}

	/// A reordered picture, which decodes before the one sent ahead of it, lands where its own media
	/// time puts it before the reports, and is no step after them.
	#[test]
	fn a_reordered_picture_is_no_step() {
		let mut clock = IngestClock::default();
		let video = Mid::from("1");
		let t0 = Instant::now();
		let at = |ms: u64| t0.saturating_add(Duration::from_millis(ms));
		let base = 8_000_000_000;
		let times = |clock: &mut IngestClock, frames: [u64; 3]| {
			frames.map(|ms| {
				let mapped = clock.normalize(video, at(ms), base + ms * 1_000, ms == 100);
				assert!(!mapped.stepped);
				mapped.timestamp_us
			})
		};
		assert_eq!(times(&mut clock, [100, 166, 133]), [0, 66_000, 33_000]);
		let report_time = UNIX_EPOCH + Duration::from_secs(1_700_000_001);
		clock.observe(video, sender_info(2, report_time, base + 133_000));
		// With one track the reports change nothing, and a delta keeps its place.
		assert_eq!(times(&mut clock, [200, 266, 233]), [100_000, 166_000, 133_000]);
	}

	#[expect(clippy::disallowed_types, reason = "str0m sender reports carry SystemTime")]
	fn sender_info(ssrc: u32, ntp_time: std::time::SystemTime, rtp_us: u64) -> SenderInfo {
		SenderInfo {
			ssrc: Ssrc::from(ssrc),
			ntp_time,
			rtp_time: str0m::media::MediaTime::from_micros(rtp_us),
			sender_packet_count: 0,
			sender_octet_count: 0,
		}
	}

	/// A sink for a session that never negotiates media.
	#[cfg(target_os = "linux")]
	struct Unused;

	#[cfg(target_os = "linux")]
	impl MediaSink for Unused {
		fn on_track(
			&mut self,
			_: Mid,
			_: str0m::media::MediaKind,
			_: str0m::format::Codec,
			_: Option<(u32, u32)>,
		) -> Result<()> {
			unreachable!("no media was negotiated")
		}

		fn on_discontinuity(&mut self, _: Mid) -> Result<()> {
			unreachable!("no media was negotiated")
		}

		fn on_frame(&mut self, _: Mid, _: codec::Frame) -> Result<()> {
			unreachable!("no media was negotiated")
		}

		fn finish(&mut self) -> Result<moq_net::broadcast::Producer> {
			unreachable!("no media was negotiated")
		}
	}

	/// A client session whose socket fails to receive ends with that socket's error,
	/// not as a lost or closed peer connection.
	#[cfg(target_os = "linux")]
	#[tokio::test]
	async fn a_failed_socket_ends_the_session_with_its_error() {
		// Connected to a closed loopback port, its next receive reports the ICMP
		// port unreachable for its one send as `ECONNREFUSED`.
		let closed = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
		let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		udp.connect(closed).await.unwrap();
		udp.send(&[0]).await.unwrap();
		let udp = Arc::new(udp);
		let local = udp.local_addr().unwrap();
		let socket = crate::ice::Socket::new(udp.clone(), vec![local], crate::ice::reader(udp)).unwrap();
		let rtc = rtc_config().build(Instant::now().into_std());
		let mut session = Session::ingest(rtc, socket, Box::new(Unused), false).unwrap();

		let err = session.run().await.unwrap_err();
		let Error::Io(io) = &err else {
			panic!("expected the socket's error, got {err:?}");
		};
		assert_eq!(io.kind(), std::io::ErrorKind::ConnectionRefused, "{io}");
		assert!(io.raw_os_error().is_some(), "{io}");
	}
}
