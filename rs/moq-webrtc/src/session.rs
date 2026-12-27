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

	/// Rebuild the peer's answers to ICE checks, once signed with `password`, its ICE password
	/// from its description.
	pub(crate) fn set_peer_password(&mut self, password: Option<String>) {
		self.agent.set_peer_password(password);
	}

	/// See [`ice::Agent::set_ice_lite`](crate::ice::Agent::set_ice_lite).
	pub(crate) fn set_ice_lite(&mut self, password: String) {
		self.agent.set_ice_lite(password);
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
					Err(crate::ice::Error::Full) => return Err(Error::SessionLimit),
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
		// Nor is one the server had no room for, or a flood of offers would log each it displaces.
		Err(err @ Error::SessionLimit) => tracing::debug!(%err, role, "session ended"),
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
pub fn bind_udp(policy: kuic_sock::DialPolicy) -> Result<crate::ice::Socket> {
	let (_, udp) = client_udp()?;
	// ICE pairs by family. Advertise both loopbacks only if the kernel actually
	// cleared IPV6_V6ONLY on the wildcard socket.
	let advertise = if kuic_sock::bind::udp_is_dual_stack(&udp) {
		&moq_net::loopback::ADDRS[..]
	} else {
		&[]
	};
	let locals = advertised_candidates(advertise, udp.local_addr()?)?;
	udp.set_nonblocking(true)?;
	let udp = UdpSocket::from_std(udp)?;
	#[cfg(windows)]
	ignore_icmp_unreachable(&udp)?;
	let udp = Arc::new(udp);
	let mut socket = crate::ice::Socket::new(udp.clone(), locals, crate::ice::reader(udp))?;
	socket.policy = policy;
	Ok(socket)
}

/// Bind the default client socket, falling back to IPv4 only when IPv6 is
/// unavailable. The selected wildcard family is retained by the caller.
fn client_udp() -> std::io::Result<(SocketAddr, std::net::UdpSocket)> {
	let v6 = SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0));
	match kuic_sock::bind::udp(kuic_sock::bind::Udp::new(v6)) {
		Ok(socket) => Ok((v6, socket)),
		Err(err) if unavailable_family(&err) => {
			tracing::debug!(%err, "IPv6 unavailable, binding the WebRTC client socket on IPv4");
			let v4 = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0));
			Ok((v4, kuic_sock::bind::udp(kuic_sock::bind::Udp::new(v4))?))
		}
		Err(err) => Err(err),
	}
}

fn unavailable_family(err: &std::io::Error) -> bool {
	#[cfg(unix)]
	const UNSUPPORTED: &[i32] = &[libc::EAFNOSUPPORT, libc::EPROTONOSUPPORT];
	#[cfg(windows)]
	const UNSUPPORTED: &[i32] = &[
		windows_sys::Win32::Networking::WinSock::WSAEAFNOSUPPORT,
		windows_sys::Win32::Networking::WinSock::WSAEPROTONOSUPPORT,
	];
	#[cfg(not(any(unix, windows)))]
	const UNSUPPORTED: &[i32] = &[];

	matches!(
		err.kind(),
		std::io::ErrorKind::AddrNotAvailable | std::io::ErrorKind::Unsupported
	) || err.raw_os_error().is_some_and(|code| UNSUPPORTED.contains(&code))
}

/// Windows reports an ICMP port unreachable (`WSAECONNRESET`) or TTL expired
/// (`WSAENETRESET`) on an unconnected UDP socket at its next receive. A single ICE
/// check to a dead candidate would end a client session or disrupt the shared mux. Other platforms
/// report them only when asked (`IP_RECVERR` on Linux), so there a receive error is
/// the socket failing.
#[cfg(windows)]
pub(crate) fn ignore_icmp_unreachable(udp: &UdpSocket) -> std::io::Result<()> {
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
mod test;
