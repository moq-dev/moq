//! Whether the broadcast on hand still produces media.
//!
//! A publisher keeps a broadcast that ended up for a linger, so a play joining then would
//! replay its last group, and a player that reconnects would loop it. A listener play waits
//! past such a broadcast instead.
//!
//! The probe reads only what the model reports of each track's largest and declared end, so
//! it answers alike for a local broadcast and one behind a relay, whatever the wire version.

use std::collections::BTreeMap;
use std::task::{Poll, ready};
use std::time::Duration;

use hang::catalog::Reference;
use moq_mux::Source;
use moq_mux::catalog::{CatalogFormat, Consumer, Stream};
use moq_mux::container::ts;
use moq_net::{Retry, StreamError, broadcast, origin, path, track};

use crate::Result;

/// How long a broadcast whose probe failed has to leave the path before the play fails with
/// that error. One whose publisher left is withdrawn soon after its tracks reset; one that
/// keeps serving broken media must not hold the player. [`ts::Follower`] gives a replacement's
/// catalog as long.
const SETTLE: Duration = Duration::from_secs(5);

/// A broadcast that still produces media.
pub(super) struct Live {
	pub source: Source,
	/// The probe's subscriptions, to hold until the export attaches: it then reads what they
	/// fetched rather than asking upstream again.
	pub probe: Probe,
}

/// What the broadcast on hand turned out to be.
enum Verdict {
	Live(Box<Live>),
	/// It ended, or refused its catalog as a parent's route covering the path does: nothing
	/// serves the path until the next change.
	Absent,
	/// It failed to deliver, as when its publisher is leaving.
	Failed(crate::Error),
}

/// The next broadcast on `following` that still produces media, or `None` once the origin
/// closed. A wait holds no subscription.
pub(super) async fn live(
	origin: &origin::Consumer,
	following: &mut origin::Following,
	passthrough: bool,
) -> Result<Option<Box<Live>>> {
	let mut candidate = None;
	loop {
		let probed = async {
			let Some(broadcast) = candidate.take() else {
				return std::future::pending().await;
			};
			match probe(origin, broadcast, passthrough).await? {
				Verdict::Live(live) => Ok(live),
				Verdict::Absent => std::future::pending().await,
				Verdict::Failed(err) => {
					kio::clock::sleep(SETTLE).await;
					Err(err)
				}
			}
		};
		candidate = tokio::select! {
			biased;
			next = following.available() => match next {
				Ok(next) => next,
				Err(moq_net::Error::Closed) => return Ok(None),
				Err(err) => return Err(err.into()),
			},
			live = probed => return live.map(Some),
		};
	}
}

/// Probe `broadcast`, failing only on what no change of the path would fix.
async fn probe(origin: &origin::Consumer, broadcast: broadcast::Consumer, passthrough: bool) -> Result<Verdict> {
	let source = Source::new(origin.clone(), broadcast);
	let catalog = match source.catalog(CatalogFormat::Hang).await {
		Ok(catalog) => catalog,
		Err(err) => return failed(&source, err, false),
	};
	let mut probe = Probe {
		catalog,
		cataloged: false,
		refused: false,
		tracks: BTreeMap::new(),
	};
	match kio::wait(|waiter| probe.poll_live(&source, passthrough, waiter)).await {
		Ok(true) => Ok(Verdict::Live(Box::new(Live { source, probe }))),
		Ok(false) => Ok(Verdict::Absent),
		Err(err) => failed(&source, err, probe.cataloged),
	}
}

/// What a probe failing with `err` says of its broadcast, `cataloged` once its catalog
/// delivered a snapshot.
fn failed(source: &Source, err: moq_mux::Error, cataloged: bool) -> Result<Verdict> {
	let (moq_mux::Error::Moq(cause) | moq_mux::Error::Hang(hang::Error::Moq(cause))) = &err else {
		return Err(err.into());
	};
	tracing::debug!(%err, cataloged, "SRT play cannot join the broadcast yet");
	// One that closed is on its way out, however long the path takes to say so.
	if source.broadcast().is_closed() {
		return Ok(Verdict::Absent);
	}
	match cause {
		// What a route covering the path answers when nothing is published there.
		moq_net::Error::Stream(StreamError::NotFound | StreamError::Unroutable) if !cataloged => Ok(Verdict::Absent),
		// moq-transport has no code for a lost route, so a publisher leaving may name no cause.
		moq_net::Error::Remote(_) => Ok(Verdict::Failed(err.into())),
		_ if cause.retry() != Retry::Never => Ok(Verdict::Failed(err.into())),
		_ => Err(err.into()),
	}
}

/// The subscriptions reading whether a broadcast is live.
pub(super) struct Probe {
	catalog: Consumer<ts::Ext>,
	/// Whether the catalog delivered a snapshot.
	cataloged: bool,
	/// Whether the last snapshot is one a passthrough export refuses.
	refused: bool,
	/// The tracks the export would select from the last snapshot.
	tracks: BTreeMap<(moq_net::Path, String), Track>,
}

impl Probe {
	/// Whether the broadcast still produces media: `true` once any track the export selects
	/// does, `false` once its catalog and every one of those tracks ended. Pending while
	/// neither is proven. Fails once no track can prove live and one failed.
	fn poll_live(&mut self, source: &Source, passthrough: bool, waiter: &kio::Waiter) -> Poll<moq_mux::Result<bool>> {
		let ended = loop {
			match self.catalog.poll_next(waiter)? {
				Poll::Ready(Some(snapshot)) => {
					self.cataloged = true;
					self.select(source, passthrough, &snapshot.value)?;
				}
				Poll::Ready(None) => break true,
				Poll::Pending => break false,
			}
		};
		// Let the export report it, unless the broadcast is over anyway.
		if self.refused && !ended {
			return Poll::Ready(Ok(true));
		}

		let (mut undecided, mut failure) = (false, None);
		for track in self.tracks.values_mut() {
			match track.poll_live(waiter) {
				Poll::Ready(Ok(true)) => return Poll::Ready(Ok(true)),
				Poll::Ready(Ok(false)) => {}
				Poll::Ready(Err(err)) => failure = Some(err),
				Poll::Pending => undecided = true,
			}
		}
		match failure {
			_ if undecided => Poll::Pending,
			Some(err) => Poll::Ready(Err(err)),
			None if ended => Poll::Ready(Ok(false)),
			// A later snapshot may add a track.
			None => Poll::Pending,
		}
	}

	/// Probe the tracks the export selects from `catalog`, keeping those already probed.
	fn select(
		&mut self,
		source: &Source,
		passthrough: bool,
		catalog: &moq_mux::catalog::hang::Catalog<ts::Ext>,
	) -> moq_mux::Result<()> {
		let mpegts = &catalog.ext.mpegts;
		let mut selected: Vec<(Option<&path::Relative>, &str)> = Vec::new();
		if passthrough {
			selected.extend(mpegts.passthrough.iter().map(|track| (None, track.track.as_str())));
			self.refused = selected.is_empty()
				&& !(catalog.video.renditions.is_empty()
					&& catalog.audio.renditions.is_empty()
					&& catalog.text.renditions.is_empty()
					&& mpegts.tracks.is_empty());
		} else {
			let video = catalog.video.renditions.iter().filter(|(_, config)| config.enabled);
			let audio = catalog.audio.renditions.iter().filter(|(_, config)| config.enabled);
			// Decoded streams have an entry too, but their media is the rendition's.
			let data =
				(mpegts.tracks.iter()).filter(|(_, track)| track.verbatim.is_some() || track.pes_packet.is_some());
			selected.extend(video.map(|(name, config)| (config.broadcast(), config.track(name))));
			selected.extend(audio.map(|(name, config)| (config.broadcast(), config.track(name))));
			selected.extend(data.map(|(name, _)| (None, name.as_str())));
		}

		let mut probed = std::mem::take(&mut self.tracks);
		for (rel, name) in selected {
			// The export drops a rendition whose reference escapes the root.
			let Some(path) = source.resolve_reference(rel) else {
				continue;
			};
			let key = (path, name.to_string());
			let track = match probed.remove(&key) {
				Some(track) => track,
				None => Track::Opening(source.bind(rel)?.subscribe(name, None)),
			};
			self.tracks.insert(key, track);
		}
		Ok(())
	}
}

/// What one track proved so far.
enum Track {
	Opening(kio::Pending<moq_mux::binding::Open<track::Subscribing>>),
	Reading {
		track: track::Subscriber,
		/// The largest group when the probe joined.
		joined: Option<u64>,
	},
	Live(#[expect(dead_code, reason = "held for the export to share its cache")] track::Subscriber),
	Finished,
	Failed(moq_mux::Error),
}

impl Track {
	/// Whether the track still produces media, once either is proven.
	///
	/// Only a group newer than the one joined, or a declared end past it, proves it does: a
	/// relayed copy of a finished track reads as open until its last group and its end have
	/// both arrived. An end alone does not prove it finished, since it may be declared ahead.
	fn poll_live(&mut self, waiter: &kio::Waiter) -> Poll<moq_mux::Result<bool>> {
		loop {
			match self {
				Self::Opening(opening) => match ready!(kio::Task::poll(&mut **opening, waiter)) {
					Ok((_, track)) => *self = Self::Reading { track, joined: None },
					Err(err) => *self = Self::Failed(err),
				},
				Self::Reading { track, joined } => match ready!(Self::poll_edge(track, joined, waiter)) {
					Ok(true) => {
						let Self::Reading { track, .. } = std::mem::replace(self, Self::Finished) else {
							unreachable!("matched above");
						};
						*self = Self::Live(track);
					}
					Ok(false) => *self = Self::Finished,
					Err(err) => *self = Self::Failed(err.into()),
				},
				Self::Live(_) => return Poll::Ready(Ok(true)),
				Self::Finished => return Poll::Ready(Ok(false)),
				Self::Failed(err) => return Poll::Ready(Err(err.clone())),
			}
		}
	}

	fn poll_edge(
		track: &mut track::Subscriber,
		joined: &mut Option<u64>,
		waiter: &kio::Waiter,
	) -> Poll<moq_net::Result<bool>> {
		let settled = loop {
			match track.poll_largest(waiter) {
				Poll::Ready(Some(largest)) if largest.group > *joined.get_or_insert(largest.group) => {
					return Poll::Ready(Ok(true));
				}
				Poll::Ready(Some(_)) => {}
				Poll::Ready(None) => break true,
				Poll::Pending => break false,
			}
		};
		let end = ready!(track.poll_finished(waiter))?;
		if settled {
			return Poll::Ready(Ok(false));
		}
		// Groups still to come below the end, unless the publisher skipped them all.
		if let Some(next) = joined.and_then(|joined| joined.checked_add(1)) {
			let fin = end.group.saturating_add(u64::from(end.frame != 0));
			if next < fin && !track.is_skipped(next..fin) {
				return Poll::Ready(Ok(true));
			}
		}
		Poll::Pending
	}
}

#[cfg(test)]
mod test;
