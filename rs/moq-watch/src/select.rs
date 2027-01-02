//! Which video rendition plays: ranked by the viewport's shape, then by what the receive
//! estimate funds. As in `@moq/watch`, the rendition playing keeps the whole budget and
//! replacements must fit within [`MARGIN`] of it.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::task::Poll;
use std::time::Duration;

use hang::catalog::{Orientation, Video, VideoConfig};
use moq_net::bandwidth::{Rate, Viewer, Viewers};

use crate::playback::Track;

/// The share of the grant selection spends, so a rendition that just fits does not
/// oscillate with the estimate's noise. `@moq/watch`'s `MARGIN`.
pub(crate) const MARGIN: f64 = 0.8;

/// The shared automatic-upgrade backoff policy. Down-switches and explicit picks never use it.
pub(crate) const BACKOFF_INITIAL: Duration = Duration::from_secs(2);
pub(crate) const BACKOFF_MAX: Duration = Duration::from_secs(30);
pub(crate) const BACKOFF_STABLE: Duration = Duration::from_secs(6);
pub(crate) const BACKOFF_RESET: Duration = Duration::from_secs(12);

#[derive(Clone, Debug)]
struct BackoffEntry {
	failures: u8,
	headroom_since: Option<kio::clock::Instant>,
	promoted_at: Option<kio::clock::Instant>,
	/// A lower rendition is replacing this one because of a rapid down-switch.
	descending: bool,
	track: Option<Track>,
}

/// Per-rendition cooldowns for automatic upward bandwidth changes.
///
/// The map is pruned against the current catalog by [`Backoff::retain_tracks`], so catalog-controlled
/// names cannot grow the state indefinitely.
#[derive(Default)]
pub(crate) struct Backoff {
	entries: HashMap<String, BackoffEntry>,
}

impl Backoff {
	fn duration(failures: u8) -> Duration {
		BACKOFF_INITIAL
			.saturating_mul(2u32.saturating_pow(u32::from(failures.saturating_sub(1))))
			.min(BACKOFF_MAX)
	}

	pub(crate) fn fail(&mut self, name: impl Into<String>) {
		let name = name.into();
		let entry = self.entries.entry(name).or_insert(BackoffEntry {
			failures: 0,
			headroom_since: None,
			promoted_at: None,
			descending: false,
			track: None,
		});
		entry.failures = entry.failures.saturating_add(1);
		entry.headroom_since = None;
		entry.promoted_at = None;
		entry.descending = false;
	}

	pub(crate) fn fail_track(&mut self, name: impl Into<String>, track: Track) {
		let name = name.into();
		self.fail(name.clone());
		if let Some(entry) = self.entries.get_mut(&name) {
			entry.track = Some(track);
		}
	}

	pub(crate) fn promoted(&mut self, name: impl Into<String>, now: kio::clock::Instant) {
		let name = name.into();
		let entry = self.entries.entry(name).or_insert(BackoffEntry {
			failures: 0,
			headroom_since: None,
			promoted_at: None,
			descending: false,
			track: None,
		});
		entry.promoted_at = Some(now);
		entry.headroom_since = None;
		entry.descending = false;
	}

	fn is_protected(entry: &BackoffEntry, now: kio::clock::Instant, active: bool) -> bool {
		active
			|| entry
				.promoted_at
				.is_some_and(|at| entry.descending || now.saturating_duration_since(at) < BACKOFF_STABLE)
	}

	fn reset_entry(&mut self, name: &str) {
		let Some(entry) = self.entries.get_mut(name) else {
			return;
		};
		entry.failures = 0;
		entry.headroom_since = None;
		if entry.promoted_at.is_none() {
			self.entries.remove(name);
		}
	}

	pub(crate) fn promoted_track(&mut self, name: impl Into<String>, track: Track, now: kio::clock::Instant) {
		let name = name.into();
		self.promoted(name.clone(), now);
		if let Some(entry) = self.entries.get_mut(&name) {
			entry.track = Some(track);
		}
	}

	pub(crate) fn observe_stable(&mut self, name: &str, now: kio::clock::Instant) {
		if self.entries.get(name).is_some_and(|entry| {
			!entry.descending
				&& entry
					.promoted_at
					.is_some_and(|at| now.saturating_duration_since(at) >= BACKOFF_STABLE)
		}) {
			self.entries.remove(name);
		}
	}

	pub(crate) fn retain_tracks(&mut self, renditions: impl IntoIterator<Item = (String, Track)>) -> bool {
		let tracks: HashMap<_, _> = renditions.into_iter().collect();
		let before = self.entries.len();
		self.entries.retain(|name, entry| {
			tracks
				.get(name)
				.is_some_and(|track| entry.track.as_ref().is_none_or(|old| old == track))
		});
		self.entries.len() != before
	}

	/// Update continuous headroom for a failed rendition, clearing it on any dip.
	/// Returns whether the exponent reset window has elapsed and cleared its failures.
	pub(crate) fn observe_headroom(
		&mut self,
		name: &str,
		now: kio::clock::Instant,
		headroom: bool,
		active: bool,
	) -> bool {
		let Some(entry) = self.entries.get_mut(name) else {
			return false;
		};
		if entry.failures == 0 {
			return false;
		}
		if !headroom {
			entry.headroom_since = None;
			return false;
		}
		if entry
			.promoted_at
			.is_some_and(|at| entry.descending || now.saturating_duration_since(at) < BACKOFF_STABLE)
		{
			return false;
		}
		let since = *entry.headroom_since.get_or_insert(now);
		let should_reset = !Self::is_protected(entry, now, active)
			&& now.saturating_duration_since(since) >= Self::duration(entry.failures).saturating_add(BACKOFF_RESET);
		if should_reset {
			self.reset_entry(name);
			return true;
		}
		false
	}

	/// Whether a candidate may be retried. `headroom` must use the inclusive, margin-adjusted fit.
	pub(crate) fn permits(&mut self, name: &str, now: kio::clock::Instant, headroom: bool, active: bool) -> bool {
		let Some(entry) = self.entries.get_mut(name) else {
			return true;
		};
		// A promotion marker with no failed attempt is only used to detect a rapid
		// down-switch. It must not hold a normal upgrade back.
		if entry.failures == 0 {
			return true;
		}
		if !headroom {
			entry.headroom_since = None;
			return false;
		}
		let since = *entry.headroom_since.get_or_insert(now);
		let cooldown = Self::duration(entry.failures);
		let should_reset = !Self::is_protected(entry, now, active)
			&& now.saturating_duration_since(since) >= cooldown.saturating_add(BACKOFF_RESET);
		let ready = now.saturating_duration_since(since) >= cooldown;
		if should_reset {
			self.reset_entry(name);
			return true;
		}
		// One retry per failure after continuous headroom for the current cooldown.
		ready
	}

	/// Bandwidth is replacing the rendition playing, charged by [`Backoff::leave`] only once it does.
	pub(crate) fn descend(&mut self, name: &str, now: kio::clock::Instant) {
		if let Some(entry) = self.entries.get_mut(name)
			&& entry
				.promoted_at
				.is_some_and(|at| now.saturating_duration_since(at) < BACKOFF_STABLE)
		{
			entry.descending = true;
		}
	}

	/// The rendition playing stays after all.
	pub(crate) fn hold(&mut self, name: &str) {
		if let Some(entry) = self.entries.get_mut(name) {
			entry.descending = false;
		}
	}

	/// Forget the promotion, as a switch bandwidth did not cause says nothing about the rendition.
	pub(crate) fn unmark(&mut self, name: &str) {
		if let Some(entry) = self.entries.get_mut(name) {
			entry.promoted_at = None;
			entry.descending = false;
			if entry.failures == 0 {
				self.entries.remove(name);
			}
		}
	}

	/// Bandwidth replaced the rendition playing with another.
	pub(crate) fn leave(&mut self, name: &str) {
		match self.entries.get(name).is_some_and(|entry| entry.descending) {
			true => self.fail(name),
			false => self.unmark(name),
		}
	}

	/// The next time selection may change, after the one `evaluated` last. One that passed
	/// unevaluated is still due, rather than lost to whatever else the caller was handling.
	pub(crate) fn deadline(&self, evaluated: kio::clock::Instant) -> Option<kio::clock::Instant> {
		self.entries
			.values()
			.filter(|entry| entry.failures > 0)
			.flat_map(|entry| {
				[
					entry
						.headroom_since
						.map(|since| since.saturating_add(Self::duration(entry.failures))),
					entry.headroom_since.map(|since| {
						since.saturating_add(Self::duration(entry.failures).saturating_add(BACKOFF_RESET))
					}),
				]
			})
			.flatten()
			.filter(|at| *at > evaluated)
			.min()
	}
}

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
	pub(crate) fn fits(self, bitrate: u64, playing: bool) -> bool {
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

/// Fund the best priced candidate over [`MARGIN`] and at least the video still playing.
/// Only a replacement needs the margin. Both share the same audio.
pub(crate) fn ceiling(arranged: &[Candidate], running: Option<u64>, audio: u64) -> Rate {
	let video = arranged
		.iter()
		.find_map(|(_, config, _)| config.bitrate)
		.map_or(0, |bitrate| (bitrate as f64 / MARGIN).ceil() as u64);
	Rate::from_bps(video.max(running.unwrap_or(0)).saturating_add(audio))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn backoff_is_exponential_and_requires_continuous_headroom() {
		let now = kio::clock::Instant::ZERO;
		let mut backoff = Backoff::default();
		backoff.fail("720p");
		assert!(!backoff.permits("720p", now, true, false));
		assert!(backoff.permits("720p", now.saturating_add(Duration::from_secs(2)), true, false));
		backoff.fail("720p");
		assert!(!backoff.permits("720p", now.saturating_add(Duration::from_secs(2)), true, false));
		assert!(!backoff.permits("720p", now.saturating_add(Duration::from_secs(4)), true, false));
		assert!(backoff.permits("720p", now.saturating_add(Duration::from_secs(6)), true, false));
		backoff.fail("720p");
		assert!(!backoff.permits("720p", now.saturating_add(Duration::from_secs(6)), true, false));
		assert!(!backoff.permits("720p", now.saturating_add(Duration::from_secs(8)), false, false));
		assert!(!backoff.permits("720p", now.saturating_add(Duration::from_secs(10)), true, false));
		assert!(backoff.permits("720p", now.saturating_add(Duration::from_secs(18)), true, false));
		backoff.fail("720p");
		assert!(!backoff.permits("720p", now.saturating_add(Duration::from_secs(18)), true, false));
		assert!(!backoff.permits("720p", now.saturating_add(Duration::from_secs(32)), true, false));
		assert!(backoff.permits("720p", now.saturating_add(Duration::from_secs(34)), true, false));
	}

	#[test]
	fn stable_promotion_clears_backoff_and_catalog_prunes_it() {
		let now = kio::clock::Instant::ZERO;
		let mut backoff = Backoff::default();
		backoff.fail("720p");
		backoff.promoted("720p", now);
		backoff.observe_stable("720p", now.saturating_add(BACKOFF_STABLE));
		assert!(backoff.permits("720p", now, true, false));
		backoff.fail("1080p");
		backoff.retain_tracks([("720p".to_owned(), Track::named("720p"))]);
		assert!(backoff.permits("1080p", now, true, false));
	}

	#[test]
	fn a_cancelled_down_switch_charges_nothing() {
		let now = kio::clock::Instant::ZERO;
		let at = |secs| now.saturating_add(Duration::from_secs(secs));
		let mut backoff = Backoff::default();
		for _ in 0..3 {
			backoff.fail("1080p");
		}
		backoff.promoted("1080p", now);
		backoff.descend("1080p", at(3));
		backoff.hold("1080p");
		// It never left the screen, so playing past the window still clears its failures.
		backoff.observe_stable("1080p", at(6));
		assert!(backoff.permits("1080p", at(6), true, false));

		backoff.promoted("1080p", at(10));
		backoff.descend("1080p", at(13));
		backoff.leave("1080p");
		assert!(!backoff.permits("1080p", at(13), true, false));
	}

	#[test]
	fn a_deadline_that_passed_unevaluated_stays_due() {
		let now = kio::clock::Instant::ZERO;
		let at = |secs| now.saturating_add(Duration::from_secs(secs));
		let mut backoff = Backoff::default();
		backoff.fail("1080p");
		assert!(!backoff.observe_headroom("1080p", now, true, false));
		assert_eq!(backoff.deadline(now), Some(at(2)));
		assert_eq!(backoff.deadline(at(1)), Some(at(2)));
		// Evaluated at the deadline, only the exponent reset is left.
		assert_eq!(backoff.deadline(at(2)), Some(at(14)));
		assert_eq!(backoff.deadline(at(14)), None);
	}

	#[test]
	fn promoted_preserves_rapid_downswitch_past_backoff_reset() {
		let now = kio::clock::Instant::ZERO;
		let at = |secs| now.saturating_add(Duration::from_secs(secs));
		let mut backoff = Backoff::default();
		backoff.fail("1080p");
		assert!(!backoff.observe_headroom("1080p", now, true, false));
		assert!(backoff.permits("1080p", at(2), true, false));
		// While actively opening past BACKOFF_RESET, failures must not reset.
		assert!(!backoff.observe_headroom("1080p", at(15), true, true));
		assert!(backoff.permits("1080p", at(15), true, true));
		// Promoted at t=13s (just before cooldown + BACKOFF_RESET = 14s).
		backoff.promoted("1080p", at(13));
		// At t=14s, promoted < BACKOFF_STABLE (6s), so headroom checks must not wipe promoted_at or failures.
		assert!(!backoff.observe_headroom("1080p", at(14), true, false));
		backoff.descend("1080p", at(15));
		backoff.leave("1080p");
		// Rapid down-switch must escalate failures to 2 (4s cooldown), not be ignored or reset to 1.
		assert!(!backoff.permits("1080p", at(15), true, false));
		assert!(!backoff.permits("1080p", at(18), true, false));
		assert!(backoff.permits("1080p", at(19), true, false));
	}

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
		assert_eq!(ceiling(&arranged, None, 0), Rate::from_bps(7_500_000));
		assert_eq!(ceiling(&arranged, None, 128_000), Rate::from_bps(7_628_000));
		assert_eq!(ceiling(&arranged, Some(8_000_000), 128_000), Rate::from_bps(8_128_000));
		// Video downloading nothing claims only the audio.
		assert_eq!(ceiling(&[], None, 128_000), Rate::from_bps(128_000));
		// An unpriced rendition ranked first claims for the best priced one below it.
		let mut unpriced = arranged.clone();
		let top = unpriced.iter().position(|(name, ..)| name == "unknown").unwrap();
		let top = unpriced.remove(top);
		unpriced.insert(0, top);
		assert_eq!(ceiling(&unpriced, None, 0), Rate::from_bps(7_500_000));
		// None has a bitrate to claim for, so only the audio is claimed.
		let unknown: Vec<_> = arranged.into_iter().filter(|(name, ..)| name == "unknown").collect();
		assert_eq!(ceiling(&unknown, None, 128_000), Rate::from_bps(128_000));
		assert_eq!(ceiling(&unknown, None, 0), Rate::ZERO);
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
