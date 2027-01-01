//! Which video rendition plays: ranked by the viewport's shape, then by what the receive
//! estimate funds, as `@moq/watch` selects, except that the rendition playing keeps the
//! whole budget rather than [`MARGIN`] of it (moq-dev/moq#12635).

use std::cmp::Reverse;
use std::task::Poll;

use hang::catalog::{Orientation, Video, VideoConfig};
use moq_net::bandwidth::{Rate, Viewer, Viewers};

use crate::playback::Track;

/// The share of the grant selection spends, so a rendition that just fits does not
/// oscillate with the estimate's noise. `@moq/watch`'s `MARGIN`.
pub(crate) const MARGIN: f64 = 0.8;

/// A video rendition to try: its name, its config, and the track it plays from.
pub(crate) type Candidate = (String, VideoConfig, Track);

/// Whether `config` is shown in the orientation opposite the viewport's. A square or unsized
/// rendition suits either, and every one suits a square viewport or none.
pub(crate) fn opposed(video: &Video, config: &VideoConfig, viewport: Option<Orientation>) -> bool {
	viewport.is_some_and(|viewport| video.orientation(config).is_some_and(|shown| shown != viewport))
}

/// How a rendition's bitrate sits against the budget, best first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
	/// Within it, the highest bitrate first.
	Within(Reverse<u64>),
	/// Over it, the lowest first: what plays when nothing fits.
	Over(u64),
	/// No catalog bitrate to compare.
	Unknown,
}

/// What a grant funds for video, after the audio it covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Budget {
	/// The grant less the audio, in bits per second.
	rate: u64,
}

impl Budget {
	/// Whether a rendition of `bitrate` fits: a rendition not playing may spend only
	/// [`MARGIN`] of the rate, so a switch up has headroom, while the one `playing` keeps
	/// playing until the rate falls below it, so estimate noise under the margin does not
	/// switch it down and straight back up.
	fn fits(self, bitrate: u64, playing: bool) -> bool {
		match playing {
			true => bitrate <= self.rate,
			false => bitrate <= Rate::from_bps(self.rate).scaled(MARGIN).as_bps(),
		}
	}
}

/// The renditions to try, given in rank order: those shaped like the viewport first, then the
/// rest as a decode fallback, so `preference` ranks within an orientation. Within a preference,
/// a `budget` ranks those whose catalog bitrate fits it first, the highest first, then the rest
/// from the lowest; the rendition `playing` fits up to the whole budget. A `turning` pick keeps
/// only those shaped like it.
pub(crate) fn arrange(
	video: &Video,
	mut candidates: Vec<Candidate>,
	viewport: Option<Orientation>,
	turning: bool,
	budget: Option<Budget>,
	playing: Option<&Track>,
) -> Vec<Candidate> {
	if turning {
		candidates.retain(|(_, config, _)| !opposed(video, config, viewport));
	}
	// Stable, so rank order holds wherever the key ties.
	candidates.sort_by_key(|(_, config, track)| {
		let fit = budget.map(|budget| match config.bitrate {
			Some(bitrate) if budget.fits(bitrate, playing == Some(track)) => Fit::Within(Reverse(bitrate)),
			Some(bitrate) => Fit::Over(bitrate),
			None => Fit::Unknown,
		});
		(opposed(video, config, viewport), Reverse(config.preference), fit)
	});
	candidates
}

/// Whether the viewport turned away from the `playing` rendition while one shaped like it, and
/// `available`, is on offer, which now ranks first. `shown` is how the rendition was shown when
/// it started, for a snapshot that no longer lists it.
pub(crate) fn turned_away(
	video: &Video,
	playing: &str,
	shown: Option<Orientation>,
	viewport: Option<Orientation>,
	available: impl Fn(&str, &VideoConfig) -> bool,
) -> bool {
	let shown = video
		.renditions
		.get(playing)
		.map_or(shown, |config| video.orientation(config));
	viewport.is_some_and(|viewport| shown.is_some_and(|shown| shown != viewport))
		&& video
			.enabled()
			.any(|(name, config)| !opposed(video, config, viewport) && available(name, config))
}

/// What the player claims of the connection's receive estimate, and the video budget its
/// grant funds.
///
/// Mirrors `@moq/watch`'s viewer: it claims only for the media downloading, up to what the
/// best rendition it would switch to needs over [`MARGIN`], plus the audio it covers. Video
/// spends what the grant leaves after that audio, and holds its last budget while the
/// estimate is unavailable.
pub(crate) struct Bandwidth {
	viewers: Option<Viewers>,
	claim: Option<Claim>,
	/// The last grant, which the budget holds while the estimate is unavailable or video
	/// downloads nothing.
	grant: Option<Rate>,
}

struct Claim {
	viewer: Viewer,
	ceiling: Rate,
	/// Disarmed once the registry is gone, which a closed one reports at once forever.
	grant: Option<moq_net::bandwidth::Consumer>,
	/// What it is granted now, `None` through a gap in the estimate.
	current: Option<Rate>,
}

impl Bandwidth {
	pub(crate) fn new(viewers: Option<Viewers>) -> Self {
		Self {
			viewers,
			claim: None,
			grant: None,
		}
	}

	/// Claim up to `ceiling`, resize the claim to it, or release it with `None`.
	pub(crate) fn claim(&mut self, ceiling: Option<Rate>) {
		let Some(viewers) = &self.viewers else {
			return;
		};
		let Some(ceiling) = ceiling.filter(|ceiling| *ceiling > Rate::ZERO) else {
			self.claim = None;
			return;
		};
		match &mut self.claim {
			Some(claim) if claim.ceiling == ceiling => return,
			Some(claim) => match claim.viewer.update(ceiling) {
				Ok(()) => claim.ceiling = ceiling,
				Err(err) => {
					// A catalog whose bitrates sum past what PROBE encodes: release the claim until
					// the ceiling changes, rather than stopping playback.
					tracing::warn!(%err, ?ceiling, "viewer ceiling refused; releasing the claim");
					self.claim = None;
				}
			},
			None => match viewers.watch(ceiling) {
				Ok(viewer) => {
					let grant = Some(viewer.consume());
					self.claim = Some(Claim {
						viewer,
						ceiling,
						grant,
						current: None,
					});
				}
				Err(err) => tracing::warn!(%err, ?ceiling, "viewer ceiling refused; claiming nothing"),
			},
		}
		let Some(claim) = &mut self.claim else {
			return;
		};
		// The first pick can open before the next wait on the grant.
		claim.current = claim.viewer.rate();
		self.grant = claim.current.or(self.grant);
		// Align the consumer's change cursor too. Otherwise a return to its previous
		// value before the driver waits would leave selection on the seeded rate.
		let _ = self.poll_changed(&kio::Waiter::noop());
	}

	/// What the claim is granted now: `None` without a claim or through a gap in the
	/// estimate, which the budget holds through.
	pub(crate) fn grant(&self) -> Option<Rate> {
		self.claim.as_ref().and_then(|claim| claim.current)
	}

	/// What the grant funds for video once `audio` bits per second are covered, or `None`
	/// before any grant.
	pub(crate) fn budget(&self, audio: u64) -> Option<Budget> {
		let rate = self.grant?.as_bps().saturating_sub(audio);
		Some(Budget { rate })
	}

	/// Whether a claim can report a new grant.
	pub(crate) fn watching(&self) -> bool {
		self.claim.as_ref().is_some_and(|claim| claim.grant.is_some())
	}

	/// Wait for a grant update, holding the last budget through estimate gaps.
	pub(crate) fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let Some(claim) = &mut self.claim else {
			return Poll::Pending;
		};
		let Some(grant) = &mut claim.grant else {
			return Poll::Pending;
		};
		claim.current = match std::task::ready!(grant.poll_changed(waiter)) {
			Ok(rate) => rate,
			Err(_) => {
				claim.grant = None;
				None
			}
		};
		self.grant = claim.current.or(self.grant);
		Poll::Ready(())
	}
}

/// The ceiling to claim: what the best rendition with a catalog bitrate needs over
/// [`MARGIN`], nothing for video when none has one, plus `audio`. As in `@moq/watch`, an
/// unpriced rendition ranked above it claims nothing for itself.
pub(crate) fn ceiling(arranged: &[Candidate], video: bool, audio: u64) -> Rate {
	let video = arranged
		.iter()
		.filter(|_| video)
		.find_map(|(_, config, _)| config.bitrate)
		.map_or(0, |bitrate| (bitrate as f64 / MARGIN).ceil() as u64);
	Rate::from_bps(video.saturating_add(audio))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A landscape program ranked first, beside a lower-ranked portrait one and a square one.
	fn oriented() -> Video {
		let mut video = Video::default();
		for (name, width, height, preference) in [
			("wide", 1920, 1080, 0),
			("wide/360p", 640, 360, 0),
			("tall", 1080, 1920, -1),
			("square", 720, 720, -2),
		] {
			let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
			config.coded_width = Some(width);
			config.coded_height = Some(height);
			config.preference = preference;
			video.insert(name, config).unwrap();
		}
		video
	}

	fn ranked(video: &Video) -> Vec<Candidate> {
		video
			.enabled()
			.map(|(name, config)| (name.clone(), config.clone(), Track::named(name)))
			.collect()
	}

	fn names(candidates: Vec<Candidate>) -> Vec<String> {
		candidates.into_iter().map(|(name, ..)| name).collect()
	}

	#[test]
	fn renditions_shaped_like_the_viewport_come_first() {
		let video = oriented();
		let arranged = |viewport, turning| names(arrange(&video, ranked(&video), viewport, turning, None, None));
		let names = |viewport| arranged(viewport, false);
		assert_eq!(names(None), ["wide", "wide/360p", "tall", "square"]);
		// A square rendition suits either way, so it passes the opposite one.
		assert_eq!(
			names(Some(Orientation::Landscape)),
			["wide", "wide/360p", "square", "tall"]
		);
		assert_eq!(
			names(Some(Orientation::Portrait)),
			["tall", "square", "wide", "wide/360p"]
		);
		// A turn tries only those shaped like the window.
		assert_eq!(arranged(Some(Orientation::Portrait), true), ["tall", "square"]);
	}

	#[test]
	fn turning_away_picks_again_only_with_a_rendition_to_turn_to() {
		let mut video = oriented();
		let all = |_: &str, _: &VideoConfig| true;
		let wide = Some(Orientation::Landscape);
		assert!(turned_away(&video, "wide", None, Some(Orientation::Portrait), all));
		assert!(!turned_away(&video, "wide", None, Some(Orientation::Landscape), all));
		assert!(!turned_away(&video, "wide", None, None, all));
		// A square rendition suits either way.
		assert!(!turned_away(&video, "square", None, Some(Orientation::Landscape), all));
		// The catalog's entry outranks the shape it started with.
		assert!(!turned_away(&video, "square", wide, Some(Orientation::Portrait), all));
		// One the snapshot no longer lists keeps the shape it started with.
		assert!(turned_away(&video, "gone", wide, Some(Orientation::Portrait), all));
		assert!(!turned_away(&video, "gone", None, Some(Orientation::Portrait), all));

		// Nothing to turn to once the portrait-friendly ones are disabled or unavailable, such as
		// finished or on a broadcast not yet in hand.
		let available = |name: &str, _: &VideoConfig| name != "square";
		video.renditions.get_mut("tall").unwrap().enabled = false;
		assert!(!turned_away(
			&video,
			"wide",
			None,
			Some(Orientation::Portrait),
			available
		));
	}

	/// A landscape ladder: three rungs with catalog bitrates, and one without.
	fn ladder() -> Video {
		let mut video = Video::default();
		for (name, height, bitrate) in [
			("1080p", 1080, Some(6_000_000)),
			("720p", 720, Some(3_000_000)),
			("360p", 360, Some(800_000)),
			("unknown", 240, None),
		] {
			let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
			config.coded_width = Some(height * 16 / 9);
			config.coded_height = Some(height);
			config.bitrate = bitrate;
			video.insert(name, config).unwrap();
		}
		video
	}

	#[test]
	fn a_budget_ranks_the_best_rendition_it_funds_first() {
		let video = ladder();
		let arranged = |rate: Option<u64>| {
			names(arrange(
				&video,
				ranked(&video),
				None,
				false,
				rate.map(|rate| Budget { rate }),
				None,
			))
		};
		// No grant ranks as the catalog does.
		assert_eq!(arranged(None), ["1080p", "720p", "360p", "unknown"]);
		assert_eq!(arranged(Some(7_500_000)), ["1080p", "720p", "360p", "unknown"]);
		// A rendition not playing spends only the margin of the rate.
		assert_eq!(arranged(Some(7_499_999)), ["720p", "360p", "1080p", "unknown"]);
		assert_eq!(arranged(Some(3_750_000)), ["720p", "360p", "1080p", "unknown"]);
		assert_eq!(arranged(Some(1_250_000)), ["360p", "720p", "1080p", "unknown"]);
		// Nothing fits, so the cheapest plays first.
		assert_eq!(arranged(Some(0)), ["360p", "720p", "1080p", "unknown"]);
	}

	/// The rungs `moq-transcode` derives from a 720p camera at 220 kb/s, all cheaper than it: the
	/// camera plays wherever it is funded, and a smaller picture only below that. Rungs costing more
	/// than the camera, as configured, would play instead of it.
	#[test]
	fn a_cheap_source_outranks_its_capped_rungs() {
		let first = |rungs: [u64; 3], rate| {
			let mut video = ladder();
			video.renditions.clear();
			for (height, bitrate) in [(720, 220_000), (480, rungs[2]), (360, rungs[1]), (240, rungs[0])] {
				let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
				config.coded_width = Some(height * 16 / 9);
				config.coded_height = Some(height);
				config.bitrate = Some(bitrate);
				video.insert(&format!("{height}p"), config).unwrap();
			}
			let budget = Some(Budget { rate });
			names(arrange(&video, ranked(&video), None, false, budget, None)).remove(0)
		};
		let capped = [59_323, 123_046, 196_608];
		assert_eq!(first(capped, 10_000_000), "720p");
		assert_eq!(first(capped, 1_000_000), "720p");
		assert_eq!(first(capped, 275_000), "720p");
		assert_eq!(first(capped, 274_000), "480p");
		assert_eq!(first(capped, 100_000), "240p");
		let configured = [684_000, 1_400_000, 2_200_000];
		assert_eq!(first(configured, 1_000_000), "240p");
	}

	/// The rendition playing keeps playing until the rate falls below it, so a grant dipping
	/// under the margin does not switch it down and straight back up.
	#[test]
	fn the_rendition_playing_spends_the_whole_budget() {
		let video = ladder();
		let playing = Track::named("720p");
		let arranged = |rate| {
			names(arrange(
				&video,
				ranked(&video),
				None,
				false,
				Some(Budget { rate }),
				Some(&playing),
			))
		};
		// Up to its full bitrate, where another rendition would need it over the margin.
		assert_eq!(arranged(3_000_000), ["720p", "360p", "1080p", "unknown"]);
		assert_eq!(arranged(2_999_999), ["360p", "720p", "1080p", "unknown"]);
		// A better one still needs its margin to switch up to.
		assert_eq!(arranged(7_499_999), ["720p", "360p", "1080p", "unknown"]);
		assert_eq!(arranged(7_500_000), ["1080p", "720p", "360p", "unknown"]);
	}

	#[test]
	fn shape_and_preference_outrank_the_budget() {
		let mut video = ladder();
		// A portrait rendition the budget funds ranks after every landscape one under a
		// landscape viewport, and a lower preference after every higher one.
		let mut tall = VideoConfig::new(hang::catalog::VideoCodec::VP8);
		tall.coded_width = Some(360);
		tall.coded_height = Some(640);
		tall.bitrate = Some(100_000);
		video.insert("tall", tall).unwrap();
		video.renditions.get_mut("360p").unwrap().preference = -1;
		let arranged = names(arrange(
			&video,
			ranked(&video),
			Some(Orientation::Landscape),
			false,
			Some(Budget { rate: 1_250_000 }),
			None,
		));
		assert_eq!(arranged, ["720p", "1080p", "unknown", "360p", "tall"]);
	}

	#[test]
	fn the_ceiling_funds_the_best_rendition_over_the_margin() {
		let video = ladder();
		let arranged = arrange(&video, ranked(&video), None, false, None, None);
		assert_eq!(ceiling(&arranged, true, 0), Rate::from_bps(7_500_000));
		assert_eq!(ceiling(&arranged, true, 128_000), Rate::from_bps(7_628_000));
		// Video downloading nothing claims only the audio.
		assert_eq!(ceiling(&arranged, false, 128_000), Rate::from_bps(128_000));
		// An unpriced rendition ranked first claims for the best priced one below it.
		let mut unpriced = arranged.clone();
		let top = unpriced.iter().position(|(name, ..)| name == "unknown").unwrap();
		let top = unpriced.remove(top);
		unpriced.insert(0, top);
		assert_eq!(ceiling(&unpriced, true, 0), Rate::from_bps(7_500_000));
		// None has a bitrate to claim for, so only the audio is claimed.
		let unknown: Vec<_> = arranged.into_iter().filter(|(name, ..)| name == "unknown").collect();
		assert_eq!(ceiling(&unknown, true, 128_000), Rate::from_bps(128_000));
		assert_eq!(ceiling(&unknown, true, 0), Rate::ZERO);
	}

	#[test]
	fn the_budget_is_what_audio_leaves() {
		let mut bandwidth = Bandwidth::new(None);
		assert_eq!(bandwidth.budget(128_000), None);
		bandwidth.grant = Some(Rate::from_bps(1_128_000));
		assert_eq!(bandwidth.budget(128_000), Some(Budget { rate: 1_000_000 }));
		assert_eq!(bandwidth.budget(2_000_000), Some(Budget { rate: 0 }));
	}

	#[tokio::test]
	async fn a_claim_follows_its_grant_and_holds_it_through_gaps() {
		let estimate = moq_net::bandwidth::Producer::new();
		let mut bandwidth = Bandwidth::new(Some(Viewers::new(estimate.weak())));
		assert!(!bandwidth.watching());
		bandwidth.claim(Some(Rate::from_mbps(10)));
		assert!(bandwidth.watching());

		estimate.set(Some(Rate::from_mbps(4))).unwrap();
		kio::wait(|waiter| bandwidth.poll_changed(waiter)).await;
		assert_eq!(bandwidth.grant(), Some(Rate::from_mbps(4)));
		let held = Some(Budget { rate: 4_000_000 });
		assert_eq!(bandwidth.budget(0), held);

		// A gap in the estimate grants nothing, and the budget holds the last grant.
		estimate.set(None).unwrap();
		kio::wait(|waiter| bandwidth.poll_changed(waiter)).await;
		assert_eq!(bandwidth.grant(), None);
		assert_eq!(bandwidth.budget(0), held);

		// Releasing the claim stops watching, the budget still holding for the next one.
		estimate.set(Some(Rate::from_mbps(4))).unwrap();
		kio::wait(|waiter| bandwidth.poll_changed(waiter)).await;
		assert_eq!(bandwidth.grant(), Some(Rate::from_mbps(4)));
		bandwidth.claim(None);
		assert!(!bandwidth.watching());
		assert_eq!(bandwidth.grant(), None);
		assert_eq!(bandwidth.budget(0), held);
	}
}
