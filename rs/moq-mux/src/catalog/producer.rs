use moq_net::frame::Frame;
use std::any::TypeId;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use base64::Engine;
use hang::catalog::Reference;

use super::hang::{Catalog, CatalogExt, Extra};
use super::retained::{Ended, Retained};

/// Reports whether the extension lists a track of its own.
type ExtTracks<E> = Box<dyn Fn(&mut E) -> bool + Send + Sync>;

/// The most JSON either catalog may take, in bytes, since every reader refuses more.
pub(super) const MAX_BYTES: usize = 1024 * 1024;

/// The most video, audio, text, and thumbnail renditions a catalog may list, since every reader
/// refuses more.
pub(crate) const MAX_RENDITIONS: usize = 256;

/// Everything a catalog producer shares with its clones, under one lock.
///
/// One lock rather than one per concern. A name check only means anything if the catalog can't
/// change under it: split those and two reservations of the same name both pass, which is the state
/// that let one rendition's entry be written over and deleted by the other. Keeping the publish
/// gate here too means a [`Guard`] never has to take a second lock while holding this one.
struct State<E: CatalogExt> {
	catalog: Catalog<E>,

	/// The names live renditions hold, keyed by section (the [`RenditionConfig`](super::RenditionConfig)
	/// type) and name. The section is part of the key because each writes a disjoint map: `video["v"]`
	/// and `audio["v"]` are different renditions and neither says anything about the other. The
	/// value is whether the rendition's config is listed, since a lazily-configured one holds its
	/// name long before it has an entry.
	owned: BTreeMap<(TypeId, String), bool>,

	/// The finished renditions still listed, whose names stay in `owned` until they are evicted.
	retained: Retained<E>,

	/// Reports whether the extension lists a track of its own, registered by an importer that
	/// records tracks there (see [`Producer::count_ext_tracks`]).
	ext_tracks: Option<ExtTracks<E>>,

	/// Gates the initial catalog publish until all reservations resolve (see
	/// [`reserve`](Producer::reserve)).
	gate: Gate,

	/// The catalog tracks, shared by every clone so a failure ends them for all of them.
	outputs: Outputs<E>,
	/// Set once `outputs` failed, for [`Producer::consume`] to read without the lock.
	failed: Arc<std::sync::atomic::AtomicBool>,

	/// The broadcast's shared clock, advertised as the catalog's `sync.clock`. Every importer on this
	/// catalog reads it (the same timeline), so timestamps they synthesize when a caller has none
	/// land on one timeline and audio/video stay in sync.
	clock: crate::Clock,

	/// Whether the clock's mapping is fixed: by [`Config::with_clock`], by an importer's first
	/// frame placing it, by [`Producer::clock`] handing it out, or by the first publish putting it
	/// on the wire. Until then an importer's first frame may still place it; after, every
	/// importer offsets onto it instead.
	anchored: bool,

	/// Every media track's join interval, declared once as `sync.interval`.
	intervals: super::interval::Intervals,
	/// How many media tracks have joined, so a [`Reserved`](super::Reserved) knows whether any
	/// joined while it was live.
	joins: u64,

	/// The last revision [`Producer::fresh_track`] handed out per base name, so a successor never
	/// reuses a name.
	revisions: std::collections::HashMap<String, u64>,

	/// What the MSF catalog declares.
	msf: Msf,

	/// No less than the larger catalog's JSON, in bytes, or `None` after an edit nothing measured.
	/// Each [write](Guard::write) adds its own entry, so declaring N renditions doesn't serialize the
	/// whole catalog N times.
	bytes: Option<usize>,

	/// The video rotation an imported file declared, while the catalog still holds it: the next
	/// file replaces it, where one the caller set stays for a file that declares none.
	imported_rotation: Option<f64>,
	/// Number of importer decode calls currently staging catalog edits.
	batch: usize,
	/// The timestamp at which the staged catalog should be published, if any edit changed it.
	staged: Option<Option<moq_net::Timestamp>>,
}

/// How many bytes `value` takes as JSON.
fn json_len(value: &impl serde::Serialize) -> crate::Result<usize> {
	struct Count(usize);

	impl std::io::Write for Count {
		fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
			self.0 += bytes.len();
			Ok(bytes.len())
		}

		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	let mut count = Count(0);
	serde_json::to_writer(&mut count, value).map_err(moq_json::Error::from)?;
	Ok(count.0)
}

/// [`json_len`], refusing a value over [`MAX_BYTES`] or one that publishing would refuse, such as an
/// entry whose `extra` repeats a field.
fn check_len(value: &impl serde::Serialize) -> crate::Result<usize> {
	let len = json_len(value)?;
	if len > MAX_BYTES {
		return Err(hang::Error::TooLarge(MAX_BYTES).into());
	}
	moq_json::stream::Encoder::new(Default::default()).encode(value)?;
	Ok(len)
}

impl<E: CatalogExt> State<E> {
	/// Refuse a catalog readers would, in either format, recording the size of one they accept.
	fn check(&mut self) -> crate::Result<()> {
		self.catalog.check_renditions()?;
		let hang = check_len(&self.catalog)?;
		let base = &self.outputs.open()?.msf_track.broadcast().path;
		let (msf, _) = self.msf.serialize(&self.catalog, &self.retained, base)?;
		self.bytes = Some(hang.max(msf.len()));
		Ok(())
	}

	/// Refuse a catalog every hang reader would before it reaches one, measuring it only after an edit
	/// nothing measured. Rendering the MSF catalog checks that one.
	fn acceptable(&self) -> crate::Result<()> {
		self.catalog.check_renditions()?;
		if self.bytes.is_none() {
			check_len(&self.catalog)?;
		}
		Ok(())
	}

	/// Take `name` in `C`'s section, whose names and entries may number up to `limit`.
	fn acquire<C: super::RenditionConfig<E>>(&mut self, name: &str, limit: Option<usize>) -> crate::Result<()> {
		let key = owner_key::<C>(name);
		if C::get_mut(&mut self.catalog, name).is_some() || self.owned.contains_key(&key) {
			return Err(hang::Error::Duplicate(name.to_string()).into());
		}
		if limit.is_some_and(|limit| self.renditions() >= limit) {
			return Err(hang::Error::TooManyRenditions(MAX_RENDITIONS).into());
		}
		self.owned.insert(key, false);
		Ok(())
	}

	/// How many media renditions hold a name or are listed.
	fn renditions(&self) -> usize {
		let unlisted = media_sections().into_iter().flat_map(|section| {
			self.owned
				.range((section, String::new())..)
				.take_while(move |((ty, _), _)| *ty == section)
				.filter(|(_, listed)| !**listed)
		});
		self.catalog.video.renditions.len()
			+ self.catalog.audio.renditions.len()
			+ self.catalog.text.renditions.len()
			+ self.catalog.thumbnail.renditions.len()
			+ unlisted.count()
	}

	/// Drop open tracks after `err`, and flag it for readers opened later.
	fn fail(&mut self, err: crate::Error) {
		self.outputs.fail(err);
		if matches!(self.outputs, Outputs::Failed(_)) {
			self.failed.store(true, std::sync::atomic::Ordering::Release);
		}
	}

	/// Whether a buffering gate opens now: no reservation is outstanding, no listed rendition is
	/// still being measured, and the catalog lists a track. The track scan runs last, so releasing each
	/// of many reservations stays linear.
	fn gate_opens(&mut self) -> bool {
		matches!(&self.gate, Gate::Buffering { reservers: 0, wait, .. } if wait.as_ref().is_none_or(|wait| wait.settled()))
			&& self.lists_track()
	}

	/// The initial publish's wait for estimates, while it is still on.
	fn wait(&mut self) -> Option<&mut super::wait::Wait> {
		match &mut self.gate {
			Gate::Buffering { wait, .. } => wait.as_deref_mut(),
			Gate::Unreserved | Gate::Published => None,
		}
	}

	/// Stop waiting for estimates, returning whether the initial publish still was.
	fn end_wait(&mut self) -> bool {
		match &mut self.gate {
			Gate::Buffering { wait, .. } => wait.take().is_some(),
			Gate::Unreserved | Gate::Published => false,
		}
	}

	/// Emit the catalog stamped `at`, opening the gate if this is the initial publish.
	///
	/// A refused one reached no reader, so the gate, its wait, and the join interval stay as they were
	/// for the publish that corrects it.
	fn emit(&mut self, at: Option<moq_net::Timestamp>) -> crate::Result<()> {
		let before = match self.gate {
			Gate::Buffering { .. } | Gate::Unreserved => {
				let before = (self.intervals.opening(), self.catalog.sync.interval);
				self.settle();
				Some(before)
			}
			Gate::Published if self.intervals.declared().is_none() => {
				let before = (self.intervals.opening(), self.catalog.sync.interval);
				self.settle();
				Some(before)
			}
			Gate::Published => None,
		};
		let emitted = self.acceptable().and_then(|()| {
			let tracks = self.outputs.open_mut()?;
			tracks.emit(&self.catalog, &self.retained, &mut self.msf, &self.clock, at)
		});
		match emitted {
			Ok(()) => {
				self.gate = Gate::Published;
				// A snapshot on the wire is a mapping a reader may have copied.
				self.anchored = true;
			}
			Err(_) => {
				if let Some((opening, interval)) = before {
					self.intervals.reclose(opening);
					self.catalog.sync.interval = interval;
				}
			}
		}
		emitted
	}

	/// Raise an explicit interval to cover every known GOP at the first publish. Without
	/// one, a reservation gate can declare the interval once the track set is complete.
	fn settle(&mut self) {
		let interval = match self.catalog.sync.interval {
			Some(explicit) => Some(self.intervals.declare(explicit)),
			None => self.intervals.declared().or_else(|| match self.gate {
				Gate::Buffering { batch, .. } => self.intervals.open(batch),
				Gate::Unreserved | Gate::Published => None,
			}),
		};
		if self.catalog.sync.interval != interval {
			self.catalog.sync.interval = interval;
			self.bytes = None;
		}
	}

	/// Whether the catalog names anything this broadcast can serve, which the initial publish
	/// waits for.
	///
	/// Root metadata and application sections can describe a stream before its media config is
	/// known, and must not make an empty broadcast discoverable. A disabled video or audio rendition
	/// promises no frames, so it doesn't count. A listed rendition covers application-defined
	/// sections the base fields can't see, and an importer that lists tracks in the extension
	/// reports them through [`ext_tracks`](Self::ext_tracks).
	fn lists_track(&mut self) -> bool {
		// Video and audio carry `enabled`, which only the base check reads.
		let base = [
			TypeId::of::<hang::catalog::VideoConfig>(),
			TypeId::of::<hang::catalog::AudioConfig>(),
		];
		let catalog = &mut self.catalog;
		catalog.video.enabled().next().is_some()
			|| catalog.audio.enabled().next().is_some()
			|| !catalog.text.renditions.is_empty()
			|| !catalog.thumbnail.is_empty()
			|| !catalog.json.tracks.is_empty()
			|| !catalog.binary.tracks.is_empty()
			|| self.ext_tracks.as_ref().is_some_and(|lists| lists(&mut catalog.ext))
			|| self.owned.iter().any(|((ty, _), &listed)| listed && !base.contains(ty))
	}
}

/// The MSF catalog's publish state.
///
/// MSF-01 §5.3 fixes a declared track's attributes, so each track keeps the estimates (`bitrate`,
/// `framerate`, `jitter`, `delay`) it was first declared with, and the MSF catalog changes only when
/// the track list or a track's identity does. The hang catalog carries an explicit edit to them in
/// place.
#[derive(Default)]
struct Msf {
	/// The whole-multiplex track, whose MSFTS fields do not belong to the Hang catalog.
	mpeg2ts: Option<moq_msf::Track>,
	/// The estimates each MSF track was first declared with, by namespace and name.
	declared: Declarations,
	/// The last MSF catalog written, so an identical one isn't written again.
	last: Option<String>,
}

impl Msf {
	/// The MSF catalog to write for `catalog`, or `None` when it matches the last one written.
	///
	/// Nothing is recorded until [`commit`](Self::commit): a publish that fails before the MSF
	/// group finishes must leave a retry to write the same catalog again.
	fn render<E: CatalogExt>(
		&self,
		catalog: &Catalog<E>,
		retained: &Retained<E>,
		base: &moq_net::Path,
	) -> crate::Result<Option<Rendered>> {
		let (json, declared) = self.serialize(catalog, retained, base)?;
		if self.last.as_ref() == Some(&json) {
			return Ok(None);
		}
		Ok(Some(Rendered { json, declared }))
	}

	/// The MSF catalog for `catalog`, and the declarations it makes. Refuses one over the limits
	/// [`moq_msf`] reads.
	fn serialize<E: CatalogExt>(
		&self,
		catalog: &Catalog<E>,
		retained: &Retained<E>,
		base: &moq_net::Path,
	) -> crate::Result<(String, Declarations)> {
		let mut msf = to_msf(catalog, base, &|ty, name| retained.is_whole(ty, name));
		msf.tracks.extend(self.mpeg2ts.iter().cloned());
		// Rebuilt from the listed tracks, so a removed track's declaration goes with it.
		let mut declared = HashMap::with_capacity(msf.tracks.len());
		for track in &mut msf.tracks {
			let key = (track.namespace.clone(), track.name.clone());
			let first = self.declared.get(&key).cloned().unwrap_or_else(|| Declared::of(track));
			first.apply(track);
			declared.insert(key, first);
		}

		// The MSF catalog is derived from our own types, so a serialize failure means an extension
		// broke the shape; report it like any other JSON failure rather than panicking.
		let json = msf.to_json().map_err(moq_json::Error::from)?;
		Ok((json, declared))
	}

	/// Record a [rendered](Self::render) catalog as the one on the wire.
	fn commit(&mut self, rendered: Rendered) {
		self.last = Some(rendered.json);
		self.declared = rendered.declared;
	}
}

/// The estimates each MSF track was first declared with, by namespace and name.
type Declarations = HashMap<(Option<String>, String), Declared>;

/// An MSF catalog [rendered](Msf::render) but not yet on the wire.
struct Rendered {
	json: String,
	/// The declarations it makes, which become [`Msf::declared`] once it is written.
	declared: Declarations,
}

/// The estimated fields an MSF track was first declared with.
#[derive(Clone)]
struct Declared {
	bitrate: Option<u64>,
	framerate: Option<f64>,
	jitter: Option<std::time::Duration>,
	delay: Option<std::time::Duration>,
}

impl Declared {
	fn of(track: &moq_msf::Track) -> Self {
		Self {
			bitrate: track.bitrate,
			framerate: track.framerate,
			jitter: track.jitter,
			delay: track.delay,
		}
	}

	fn apply(&self, track: &mut moq_msf::Track) {
		track.bitrate = self.bitrate;
		track.framerate = self.framerate;
		track.jitter = self.jitter;
		track.delay = self.delay;
	}
}

/// `at` on clock `from` moved onto clock `to`, a re-basing of it: shifted by what separates their
/// readings at one instant, so it names the same moment. Needs no wall mapping, which a clock placed
/// on arrival without a host wall clock lacks.
///
/// A moment before `to`'s PTS zero, such as a change staged before the first frame placed the clock
/// there, lands at zero: the earliest it can name, still in effect from the first frame on.
fn restamp(from: &crate::Clock, to: &crate::Clock, at: moq_net::Timestamp) -> crate::Result<moq_net::Timestamp> {
	Ok(shifted(from, to, at)?.unwrap_or(moq_net::Timestamp::ZERO))
}

/// `at` on clock `from` moved onto clock `to`, or `None` when it lands before `to`'s PTS zero.
fn shifted(
	from: &crate::Clock,
	to: &crate::Clock,
	at: moq_net::Timestamp,
) -> crate::Result<Option<moq_net::Timestamp>> {
	// One timeline reads alike however it is mapped: two readings of it could only add jitter.
	if from == to {
		return Ok(Some(at));
	}
	// The clocks' own source, not the caller's: an anchor may run on another thread or runtime.
	let now = from.instant();
	let shift = to.capture(now)?.as_micros()? as i128 - from.capture(now)?.as_micros()? as i128;
	let micros = at.as_micros()? as i128 + shift;
	if micros < 0 {
		return Ok(None);
	}
	let micros = u64::try_from(micros)
		.map_err(|_| crate::Error::UnmappableTimestamp(format!("{at:?} lands past the re-based clock's range")))?;
	Ok(Some(moq_net::Timestamp::from_micros(micros)?))
}

/// Take the shared state, ignoring a poisoned lock.
///
/// A panic under this lock comes from code we hand the catalog to: a [`RenditionConfig::insert`]
/// implementation, or serializing an extension during a publish. At worst the catalog keeps a
/// partial entry that the next publish sends, while `owned` and `gate` still describe exactly what
/// is live, so poisoning protects nothing here. It would only turn the next
/// [`Rendition`](super::Rendition) drop into a panic during unwinding, which aborts the process.
fn take<E: CatalogExt>(state: &Mutex<State<E>>) -> MutexGuard<'_, State<E>> {
	state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Publish the buffered snapshot once, if buffering has just finished with a change staged.
fn flush<E: CatalogExt>(state: &Mutex<State<E>>) {
	// Declared first so it drops last: the publish, or the failure dropping the tracks, wakes
	// readers only once the lock is released, so one woken inline can reach the catalog.
	let _hold = kio::hold();
	let mut state = take(state);
	if state.batch > 0 {
		return;
	}
	// Nothing was staged (e.g. every stream was ignored): stay unpublished so a later change
	// still triggers the first emit, rather than publishing an empty catalog now.
	let Gate::Buffering { pending: true, at, .. } = state.gate else {
		return;
	};
	if !state.gate_opens() {
		return;
	}
	// A catalog closed before its initial publish has nothing left to publish to.
	if state.outputs.open().is_err() {
		return;
	}
	// Emitted under the lock, as a guard's publish is, since the MSF state belongs to it.
	if let Err(err) = state.emit(at) {
		tracing::error!(%err, "failed to publish the catalog, dropping its tracks");
		state.fail(err);
	}
	state.staged = None;
}

/// Publishes the initial catalog when its wait for estimates times out: a waker, since no task
/// polls a catalog.
struct Expire<E: CatalogExt>(Weak<Mutex<State<E>>>);

impl<E: CatalogExt> std::task::Wake for Expire<E> {
	fn wake(self: Arc<Self>) {
		let Some(current) = self.0.upgrade() else { return };
		{
			let mut state = take(&current);
			// Polled rather than assumed: a wake may be early, and this re-arms it.
			if state.wait().is_none_or(|wait| wait.poll_expired().is_pending()) {
				return;
			}
			state.end_wait();
		}
		flush(&current);
	}
}

/// The sections whose entries are renditions, rather than data tracks or an application's own.
fn media_sections() -> [TypeId; 4] {
	[
		TypeId::of::<hang::catalog::VideoConfig>(),
		TypeId::of::<hang::catalog::AudioConfig>(),
		TypeId::of::<hang::catalog::TextConfig>(),
		TypeId::of::<hang::catalog::ThumbnailConfig>(),
	]
}

/// Whether `C`'s section is a [media](media_sections) one.
fn is_media<C: 'static>() -> bool {
	media_sections().contains(&TypeId::of::<C>())
}

/// The key a rendition name is held under: its section (the config type) plus the name.
fn owner_key<C: 'static>(name: &str) -> (TypeId, String) {
	(TypeId::of::<C>(), name.to_string())
}

/// The initial-publish gate, tracking the [`Reserved`](super::Reserved) handles still outstanding.
///
/// A live `Reserved` counts as one reserver; a [`Rendition`](super::Rendition) holds its own
/// `Reserved` clone until it's fulfilled (or dropped), so an unresolved rendition keeps the gate
/// shut too. See [`Reserved`](super::Reserved).
#[derive(Default)]
enum Gate {
	/// Nothing ever reserved: an incremental producer publishes as it goes.
	#[default]
	Unreserved,
	/// An importer's catalog, or one [waiting for estimates](Config::with_estimate_wait),
	/// withholding its initial snapshot until no reservation is outstanding and it
	/// [lists a track](State::lists_track), so input that declares none never announces.
	Buffering {
		reservers: usize,
		/// A catalog change was made while buffering and is awaiting the initial publish. Without
		/// this we'd emit an empty snapshot when the gate opens on a catalog nobody ever touched.
		pending: bool,
		/// The timestamp the last staged change was given (see [`Producer::modify`]), or `None`
		/// to stamp the initial publish when it goes out.
		at: Option<moq_net::Timestamp>,
		/// An explicit outer reservation held the gate: one that reserved no track or several, so
		/// the tracks present at the opening are the publisher's whole set (see
		/// [`Intervals::open`](super::interval::Intervals::open)).
		batch: bool,
		/// The wait for measured estimates, `None` without one and once it is over (see
		/// [`Config::with_estimate_wait`]).
		wait: Option<Box<super::wait::Wait>>,
	},
	/// The initial snapshot went out: every change publishes.
	Published,
}

/// The catalog tracks and whether they still publish.
enum Outputs<E: CatalogExt> {
	/// Publishing.
	Open(Tracks<E>),
	/// Ended cleanly, the tracks kept so a late reader still finds the final catalog.
	Finished(#[cfg_attr(not(test), expect(dead_code, reason = "held only to be dropped"))] Tracks<E>),
	/// A publish nobody could return the error for, or a finish, failed. The tracks are dropped so
	/// their readers end instead of waiting on a stale catalog while importers keep their clones.
	Failed(crate::Error),
}

impl<E: CatalogExt> Outputs<E> {
	/// The tracks while they still take publishes, or why they don't.
	fn open(&self) -> crate::Result<&Tracks<E>> {
		match self {
			Self::Open(tracks) => Ok(tracks),
			Self::Finished(_) => Err(moq_net::Error::Closed.into()),
			Self::Failed(err) => Err(err.clone()),
		}
	}

	/// [`open`](Self::open), mutably.
	fn open_mut(&mut self) -> crate::Result<&mut Tracks<E>> {
		match self {
			Self::Open(tracks) => Ok(tracks),
			Self::Finished(_) => Err(moq_net::Error::Closed.into()),
			Self::Failed(err) => Err(err.clone()),
		}
	}

	/// The tracks, unless a failure dropped them.
	#[cfg(test)]
	fn tracks(&self) -> Option<&Tracks<E>> {
		match self {
			Self::Open(tracks) | Self::Finished(tracks) => Some(tracks),
			Self::Failed(_) => None,
		}
	}

	/// Why the tracks take no more publishes, or `None` while they do.
	fn closed(&self) -> Option<crate::Error> {
		self.open().err()
	}

	/// Mark open tracks finished.
	fn finish(&mut self) {
		// The placeholder is overwritten before anyone can see it.
		*self = match std::mem::replace(self, Self::Failed(moq_net::Error::Closed.into())) {
			Self::Open(tracks) => Self::Finished(tracks),
			other => other,
		};
	}

	/// Drop open tracks after `err`, ending them for every reader.
	fn fail(&mut self, err: crate::Error) {
		if let Self::Open(_) = self {
			*self = Self::Failed(err);
		}
	}
}

/// The catalog tracks, held once in [`State`] rather than per clone.
struct Tracks<E: CatalogExt> {
	hang: moq_json::snapshot::Producer<Catalog<E>>,
	hang_track: moq_net::track::Producer,
	msf_track: moq_net::track::Producer,
	/// How many groups the hang and MSF tracks each took, for tests to count publishes by: group
	/// starts are timestamps.
	#[cfg(test)]
	published: Arc<[std::sync::atomic::AtomicU64; 2]>,
}

#[cfg(test)]
impl<E: CatalogExt> Clone for Tracks<E> {
	fn clone(&self) -> Self {
		Self {
			hang: self.hang.clone(),
			hang_track: self.hang_track.clone(),
			msf_track: self.msf_track.clone(),
			published: self.published.clone(),
		}
	}
}

impl<E: CatalogExt> Tracks<E> {
	/// `now`, or a unit past the last catalog on either track and past `floor` when it doesn't pass
	/// them, so two changes landing in one unit of the tracks' timescale both publish.
	fn next(&self, now: moq_net::Timestamp, floor: Option<moq_net::Timestamp>) -> crate::Result<moq_net::Timestamp> {
		let mut at = now;
		if let Some(floor) = floor {
			let info = self.hang_track.info();
			let floor = info.rescale(floor)?;
			if info.rescale(at)?.value() <= floor.value() {
				let scale = floor
					.scale()
					.ok_or(moq_net::Error::from(moq_net::TimestampError::Untimed))?;
				let bumped = floor
					.value()
					.checked_add(1)
					.ok_or(moq_net::Error::from(moq_net::TimestampError::Overflow))?;
				at = moq_net::Timestamp::new(bumped, scale)
					.map_err(|_| moq_net::Error::from(moq_net::TimestampError::Overflow))?;
			}
		}
		let (_, at) = crate::start::next(&self.hang_track, at)?;
		Ok(crate::start::next(&self.msf_track, at)?.1)
	}

	/// Emit the catalog to hang and MSF, stamped `at` or else [`next`](Self::next) on `clock`. Neither writes a
	/// catalog identical to its last.
	fn emit(
		&mut self,
		catalog: &Catalog<E>,
		retained: &Retained<E>,
		msf: &mut Msf,
		clock: &crate::Clock,
		at: Option<moq_net::Timestamp>,
	) -> crate::Result<()> {
		// The media timeline, so the catalog in effect at a media timestamp is the one stamped at or
		// before it, whichever thread or runtime publishes. Each catalog starts a group on both
		// tracks.
		let at = match at {
			// A caller's timestamp marks the frame the change takes effect at, so moving it would
			// misplace the change: one that doesn't pass the last publish on either track is refused
			// before either is written.
			Some(at) => {
				crate::start::after(&self.hang_track, at)?;
				crate::start::after(&self.msf_track, at)?;
				at
			}
			// An edit no caller times goes out now.
			None => self.next(clock.now(), None)?,
		};
		// Rendered before either track is written, so a catalog MSF can't carry fails with the hang
		// track still on the previous one.
		let rendered = msf.render(catalog, retained, &self.msf_track.broadcast().path)?;
		// One snapshot per group while deltas are disabled.
		#[cfg(test)]
		let before = self.hang_track.largest();
		self.hang.update(catalog, at)?;
		#[cfg(test)]
		if self.hang_track.largest() != before {
			self.published[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		}

		let Some(rendered) = rendered else {
			return Ok(());
		};
		let group = self.msf_track.append_group(Frame::new(at, rendered.json.clone()))?;
		#[cfg(test)]
		self.published[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		#[expect(
			deprecated,
			reason = "a snapshot closes when written, since a reader takes its group whole and nothing says when the next comes"
		)]
		group.finish()?;
		msf.commit(rendered);

		Ok(())
	}
}

/// Produces both a hang and MSF catalog track for a broadcast.
///
/// Generic over the application extension `E` (defaulting to `()` for none). The catalog is a
/// [`Catalog<E>`](super::hang::Catalog): `video`/`audio` are direct fields (`catalog.video`) and the
/// extension is reachable through `catalog.ext` (for example, `catalog.ext.scte35`). Define an
/// extension with [`CatalogExt`](super::hang::CatalogExt). The MSF track carries the same catalog:
/// the media sections become MSF tracks and the extension's sections ride the MSF root.
///
/// The JSON catalog is updated when tracks are added/removed but is *not* automatically published.
/// You'll have to call [`modify`](Self::modify) to update and publish the catalog.
/// Both the hang (`catalog.json`) and MSF (`catalog`) tracks are published on drop of the guard.
///
/// The hang track is published through [`moq_json`], which currently emits one snapshot per
/// group (deltas disabled). This routes catalog publishing through the JSON merge-patch helper
/// so deltas can be enabled later without changing the wire format used today.
pub struct Producer<E: CatalogExt = ()> {
	report: Option<crate::report::Session>,

	current: Arc<Mutex<State<E>>>,

	/// A passive handle on the hang track, so opening a reader never takes the edit lock (a caller
	/// may do so while it holds a [`Guard`]) and keeps no track producer alive. Once a failure
	/// drops the track, readers opened from it see [`Dropped`](moq_net::Error::Dropped).
	reader: moq_net::track::Consumer,
	/// Whether a failure dropped the catalog tracks: one nobody read then ends cleanly, so a reader
	/// opened afterwards learns of the failure here instead.
	failed: Arc<std::sync::atomic::AtomicBool>,
	/// How many finished renditions are still listed, so media with none to expire never takes the
	/// lock.
	ended: Arc<std::sync::atomic::AtomicUsize>,

	/// Keeps the broadcast open while the catalog is, so a publisher may hand its own handle to a
	/// media producer and drop it. Declared after `current`, so the last clone drops the catalog
	/// tracks before closing the broadcast under them.
	broadcast: moq_net::broadcast::Producer,

	/// The max age of the media tracks minted under this catalog, or `None` for no publisher
	/// limit. Fixed at construction, so every clone and every [`Reserved`](super::Reserved)
	/// mints tracks under one policy. See [`Config::with_max_age`].
	max_age: Option<std::time::Duration>,
	/// Connection allocator passthrough tracks claim their peak-hold bitrate on.
	/// See [`Config::with_bandwidth`].
	bandwidth: moq_net::bandwidth::Allocator,
	/// The write order across this catalog's renditions, which each media track's measured
	/// [`Estimate::delay`](super::Estimate::delay) is read against.
	order: super::estimate::Order,
	/// What each media track minted under this catalog has written. See [`stats`](Self::stats).
	pub(crate) sent: Arc<crate::stats::Registry<crate::stats::Sent>>,
	/// Which importer publishes each CEA-608 caption channel of the broadcast.
	captions: crate::container::captions::Owners,
}

/// An importer-owned catalog batch. Dropping the outermost batch emits at most one snapshot.
pub(crate) struct Batch<E: CatalogExt> {
	current: Arc<Mutex<State<E>>>,
}

impl<E: CatalogExt> Drop for Batch<E> {
	fn drop(&mut self) {
		let _hold = kio::hold();
		let mut state = take(&self.current);
		state.batch = state.batch.saturating_sub(1);
		if state.batch > 0 {
			return;
		}

		let staged = state.staged.take();
		let gate_open = match &state.gate {
			Gate::Buffering { .. } => state.gate_opens(),
			Gate::Unreserved | Gate::Published => true,
		};
		if !gate_open {
			state.staged = staged;
			return;
		}
		let gate_at = if matches!(state.gate, Gate::Buffering { pending: true, .. }) && state.gate_opens() {
			match state.gate {
				Gate::Buffering { at, .. } => Some(at),
				_ => None,
			}
		} else {
			None
		};
		let at = staged.or(gate_at);
		let Some(at) = at else { return };
		if let Err(err) = state.emit(at) {
			tracing::error!(%err, "failed to publish the catalog batch, dropping its tracks");
			state.fail(err);
		}
	}
}

// Manual Clone so a producer is cheaply clonable regardless of whether `E` is.
impl<E: CatalogExt> Clone for Producer<E> {
	fn clone(&self) -> Self {
		Self {
			report: self.report.clone(),
			broadcast: self.broadcast.clone(),
			current: self.current.clone(),
			reader: self.reader.clone(),
			failed: self.failed.clone(),
			ended: self.ended.clone(),
			max_age: self.max_age,
			bandwidth: self.bandwidth.clone(),
			order: self.order.clone(),
			sent: self.sent.clone(),
			captions: self.captions.clone(),
		}
	}
}

/// Everything a catalog [`Producer`] is built from: the initial catalog and any overrides.
///
/// Start from [`default`](Default::default), which is the media-only catalog with hang's own
/// defaults, and chain the setters.
///
/// These are constructor arguments rather than setters on a live producer, so a clone or a
/// [`Reserved`](super::Reserved) taken at any point mints tracks under the same policy.
#[derive(Clone)]
pub struct Config<E: CatalogExt = ()> {
	pub(crate) report: Option<crate::report::Reports>,
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	pub(crate) echo: Option<hang::catalog::Echo>,
	catalog: Catalog<E>,
	max_age: Option<std::time::Duration>,
	bandwidth: moq_net::bandwidth::Allocator,
	clock: Option<crate::Clock>,
	estimate_wait: Option<std::time::Duration>,
}

impl Default for Config<()> {
	fn default() -> Self {
		Self {
			report: None,
			echo: None,
			catalog: Catalog::default(),
			max_age: Some(hang::container::MAX_AGE),
			bandwidth: moq_net::bandwidth::Allocator::unlimited(),
			clock: None,
			estimate_wait: None,
		}
	}
}

impl<E: CatalogExt> Config<E> {
	/// Start from an extended catalog rather than the media-only one, e.g. the untyped
	/// [`Extra`] for the by-name / FFI path. Set application sections through
	/// [`Producer::modify`](Producer::modify) afterwards. A `sync.clock` in it is retained as
	/// informal source metadata.
	pub fn with_catalog<F: CatalogExt>(self, catalog: Catalog<F>) -> Config<F> {
		Config {
			report: self.report,
			echo: self.echo,
			catalog,
			max_age: self.max_age,
			bandwidth: self.bandwidth,
			clock: self.clock,
			estimate_wait: self.estimate_wait,
		}
	}

	/// Publish with this broadcast clock instead of a fresh one.
	///
	/// The clock's wall mapping is advertised as the catalog's `sync.clock` and fixed from the start, so
	/// every container importer (fMP4, MPEG-TS, FLV, MKV) shifts its stream's timestamps onto it,
	/// its first frame landing at the clock's reading on arrival, or at its send time for an MPEG-TS
	/// import told it (see [`ts::Import::decode_at`](crate::container::ts::Import::decode_at)).
	/// Without this, the
	/// catalog starts a fresh clock, and the first importer to receive a frame before anything fixes
	/// the clock places it there instead, keeping its own timestamps verbatim (see
	/// [`Timebase`](super::Timebase)).
	///
	/// The `sync.clock` is this clock: a derivative that only learns its input's mapping later
	/// writes it through [`Producer::modify`] instead, before anything fixes the clock.
	pub fn with_clock(mut self, clock: crate::Clock) -> Self {
		self.clock = Some(clock);
		self
	}

	/// Set how long a superseded group of the media tracks minted under this catalog stays
	/// fresh, or `None` for no publisher limit. Defaults to
	/// [`MAX_AGE`](hang::container::MAX_AGE).
	///
	/// That default suits a segmented egress (HLS/DASH), which may only advertise segments a
	/// FETCH can still reach. Lower it when nothing reads history; raise it for a deeper seek
	/// window. It is a freshness bound, not a delivery one, so it never makes a subscriber play
	/// further behind live -- it caps what one may ask to wait for, and a subscriber's own
	/// budget still defaults to zero.
	///
	/// Applies to the media tracks the catalog mints and to the catalog tracks themselves, so a
	/// reader playing behind the live edge still receives each catalog update it holds until its
	/// timestamp.
	///
	/// It also bounds the history of finished tracks: one that finishes cleanly with a known end stays
	/// listed with its `start` and `end`, and served, until live media passes that end by this much or
	/// it finished this long ago. Checked as media is written and tracks come and go, so an idle
	/// catalog keeps what it lists. A catalog holds at most 64 of them whatever their age, evicting the
	/// oldest first. A name is reserved until its entry is evicted.
	pub fn with_max_age(mut self, max_age: impl Into<Option<std::time::Duration>>) -> Self {
		self.max_age = max_age.into();
		self
	}

	/// Claim each media track's locally measured peak bitrate on `bandwidth`.
	///
	/// A passthrough import has no configured ceiling, so it reserves the
	/// measured maximum instead: taken on the first 1 s window, raised when a
	/// later window exceeds it, never walked back. A co-resident encoder then
	/// targets what is left of the uplink. `unlimited` (the default) claims
	/// nothing a sender can follow.
	pub fn with_bandwidth(mut self, bandwidth: moq_net::bandwidth::Allocator) -> Self {
		self.bandwidth = bandwidth;
		self
	}

	/// Withhold the initial catalog until each video and audio track without a declared `bitrate`
	/// (or, for video, `framerate`) was measured, for at most `timeout`. Defaults to `None`: the
	/// catalog goes out at once with what the source declares.
	///
	/// Each track is measured over its first second or group, whichever is longer. The measurement
	/// fills the `bitrate`, `framerate`, and `delay` its config leaves unset and raises its `jitter`,
	/// in the initial catalog only. This delays every viewer's start by as much, so use it
	/// where a player needs those fields up front and the source can't state them.
	///
	/// A track that ends sooner stops the wait for it, as does finishing the catalog. `timeout`
	/// counts from the first such track, on the clock or in the media of any one track, whichever
	/// passes it first; the catalog then goes out with the tracks measured by then, once no
	/// [`Reserved`](super::Reserved) holds it.
	///
	/// The timeout runs on the [ambient clock](kio::clock)'s timers, so with this set
	/// [`Producer::new`] panics outside a runtime that has any.
	pub fn with_estimate_wait(mut self, timeout: impl Into<Option<std::time::Duration>>) -> Self {
		self.estimate_wait = timeout.into();
		self
	}
}

impl<E: CatalogExt> Producer<E> {
	/// Create a new catalog producer from a full [`Config`].
	///
	/// A `sync.clock` seeded through [`Config::with_catalog`] is retained as informal metadata. The
	/// producer's capture clock is selected independently by [`Config::with_clock`].
	pub fn new(broadcast: &mut moq_net::broadcast::Producer, config: Config<E>) -> crate::Result<Self> {
		// The broadcast clock is advertised as `sync.clock` from the first snapshot. A host with an
		// unset wall clock advertises none.
		// Resolved before any track exists, so a refused seed leaves the broadcast untouched.
		let anchored = config.clock.is_some();
		let mut catalog = config.catalog;
		let sent = Arc::default();
		let report = if let Some(reports) = config.report {
			let stats = crate::report::Stats::create(broadcast, Arc::clone(&sent))?;
			catalog.stats = Some(hang::catalog::Stats::new(hang::stats::TRACK));
			Some(reports.register(stats))
		} else {
			None
		};
		#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
		if let Some(echo) = config.echo {
			catalog.echo = Some(echo);
		}
		// An unseeded catalog runs on the configured clock, or a fresh one.
		let clock = config.clock.unwrap_or_default();
		if catalog.sync.clock.is_none() {
			catalog.sync.clock = clock.wall();
		}

		// Compressed, as `default_track_info` sets: catalog JSON is small and repetitive. Fresh as
		// long as the media, so a reader as far behind holds each update until its timestamp.
		let info = hang::Catalog::default_track_info().with_max_age(config.max_age);
		let hang_track = broadcast
			.create_track(hang::Catalog::DEFAULT_NAME, info.clone())
			.ok_or_else(|| hang::Error::Duplicate(hang::Catalog::DEFAULT_NAME.to_string()))?;
		// The MSF track is the same catalog in another encoding, so it takes the same
		// priority. Leaving it at the default would rank a subscriber reading MSF
		// below every media track on a relay's upstream leg. It stays uncompressed: MSF is
		// read by other implementations, which hang's compression decisions don't cover.
		let msf_info = info.with_compression(moq_net::track::Compression::None);
		let msf_track = broadcast
			.create_track(moq_msf::DEFAULT_NAME, msf_info)
			.ok_or_else(|| hang::Error::Duplicate(moq_msf::DEFAULT_NAME.to_string()))?;

		// Disable deltas for now to stay byte-compatible with consumers that only read snapshots.
		let json_config = moq_json::snapshot::Config::default().with_deltas(false);
		let hang = moq_json::snapshot::Producer::new(hang_track.clone(), json_config);
		let reader = hang_track.consume();
		let failed = Arc::<std::sync::atomic::AtomicBool>::default();

		let intervals = super::interval::Intervals::default();
		let retained = Retained::new(config.max_age);
		let ended = retained.count();
		let current = Arc::new_cyclic(|current| {
			// A wait withholds the initial snapshot as a reservation does, with none outstanding.
			let gate = match config.estimate_wait {
				Some(timeout) => {
					intervals.hold();
					let expire = Arc::new(Expire(current.clone()));
					Gate::Buffering {
						reservers: 0,
						pending: false,
						at: None,
						batch: false,
						wait: Some(Box::new(super::wait::Wait::new(timeout, expire.into()))),
					}
				}
				None => Gate::Unreserved,
			};
			Mutex::new(State {
				catalog,
				owned: BTreeMap::new(),
				retained,
				ext_tracks: None,
				gate,
				outputs: Outputs::Open(Tracks {
					hang,
					hang_track,
					msf_track,
					#[cfg(test)]
					published: Arc::default(),
				}),
				failed: failed.clone(),
				clock,
				anchored,
				intervals,
				joins: 0,
				revisions: Default::default(),
				msf: Msf::default(),
				bytes: None,
				imported_rotation: None,
				batch: 0,
				staged: None,
			})
		});

		Ok(Self {
			report,
			broadcast: broadcast.clone(),
			current,
			reader,
			failed,
			ended,
			max_age: config.max_age,
			bandwidth: config.bandwidth,
			order: Default::default(),
			sent,
			captions: Default::default(),
		})
	}

	/// Track properties for a media track under this catalog: hang's media defaults, with the
	/// [`Config::with_max_age`] policy.
	///
	/// `priority` should come from [`PRIORITY`](hang::catalog::PRIORITY) for the kind of media
	/// the track carries. Chain [`with_timescale`](moq_net::track::Info::with_timescale) for a
	/// container that carries the source's own scale (CMAF and Matroska both do).
	pub fn track_info(&self, priority: i8) -> moq_net::track::Info {
		hang::container::track_info(priority).with_max_age(self.max_age)
	}

	/// Resolve a timestamp, synthesizing one from the broadcast's shared
	/// [`Clock`](crate::Clock) when the caller has none.
	///
	/// Sharing the clock across the catalog's tracks keeps concurrently-produced
	/// audio and video on a single timeline.
	pub fn timestamp(&self, hint: Option<moq_net::Timestamp>) -> crate::Result<moq_net::Timestamp> {
		match hint {
			Some(pts) => Ok(pts),
			None => Ok(self.clock().now()),
		}
	}

	/// Edit the catalog in place and publish the result.
	///
	/// The closure receives the current catalog, composed from every owner so far. Edit it in place;
	/// on return the result is published, a no-op if the closure changed nothing. Independent owners
	/// can each edit only their own sections, so they compose instead of clobbering one another.
	///
	/// On error the edit is discarded before releasing the lock. Use [`modify`](Self::modify)
	/// to keep a failed edit for repair, or to reach a [`Guard`] method like
	/// [`set_section`](Guard::set_section).
	pub fn mutate(
		&mut self,
		f: impl FnOnce(&mut Catalog<E>),
		timestamp: impl Into<Option<moq_net::Timestamp>>,
	) -> crate::Result<()> {
		let mut guard = self.modify(timestamp)?;
		f(&mut guard);
		guard.hold = Some(kio::hold());
		// The gate can defer emission and its validation. Refuse an invalid catalog while the caller
		// can still correct this edit.
		let checked = match guard.state.gate {
			Gate::Buffering { .. } => guard.state.check(),
			Gate::Unreserved | Gate::Published => Ok(()),
		};
		checked.and_then(|()| guard.publish()).inspect_err(|_| guard.restore())
	}

	/// Get mutable access to the catalog, publishing it after any changes stamped at `timestamp`.
	///
	/// A catalog is a timed track like any media track, so the caller says when the change takes
	/// effect on the producer's [`clock`](Self::clock): the timestamp of the frame it happens at, or
	/// `None` for a change no frame times, stamped under the catalog's lock with the clock's reading
	/// now (or a unit past the last catalog, so two changes in one millisecond both publish), so no
	/// other publish can slip between choosing the stamp and using it. Fails with
	/// [`TimestampRewind`](crate::container::TimestampRewind) before any edit unless `timestamp` is
	/// past the last published catalog's, or the stamp of a change still waiting on the initial
	/// publish; batch the edits at one frame into one guard. Catalog `sync.clock` metadata does not
	/// alter the producer's capture clock. A guard with no edit publishes
	/// nothing, so it checks nothing then.
	///
	/// The publish happens when the returned [`Guard`] drops. Use [`mutate`](Self::mutate) for a
	/// single edit, which is this guard opened and committed for you. Fails once the catalog tracks
	/// are closed, the one publication failure that happens in normal operation, so nothing is left
	/// to check after the guard drops. Anything else that stops the drop from publishing (an extension
	/// that won't serialize, a catalog too large for a frame) drops the catalog tracks for every
	/// clone: their readers end with [`Dropped`](moq_net::Error::Dropped) instead of waiting on a
	/// stale catalog, and the next `modify` returns the error here.
	/// Call [`Guard::commit`] to get the error back immediately instead.
	///
	/// A panic that unwinds through the guard while it is held publishes nothing and puts the
	/// catalog back as the guard found it, so a torn edit never reaches the wire. A panic in the
	/// extension's own `Clone` or `Serialize` while the guard publishes on drop is not undone. A
	/// guard opened while already unwinding, such as in a cleanup `Drop`, publishes as usual.
	///
	/// The `sync.clock` is informal wall-clock metadata. Writing it never re-bases the producer's
	/// capture clock, so derivatives can mirror a source mapping even when the local host cannot map
	/// its PTS zero. Writes through
	/// [`Reserved::video`](super::Reserved::video) and the codec producers keep their timestamps
	/// verbatim, so they mean something only under the mapping they were written for.
	pub fn modify(&mut self, timestamp: impl Into<Option<moq_net::Timestamp>>) -> crate::Result<Guard<'_, E>> {
		let mut guard = self.edit()?;
		guard.undo = Undo::Armed;
		if let Some(timestamp) = timestamp.into() {
			guard.stamp(timestamp)?;
		}
		Ok(guard)
	}

	/// A timestamp for a change no frame times: the producer's [`clock`](Self::clock) now, or a unit
	/// past the last catalog when the clock hasn't passed it, so two changes in one millisecond both
	/// publish.
	#[cfg(test)]
	pub(crate) fn next_timestamp(&self) -> moq_net::Timestamp {
		let state = take(&self.current);
		let now = state.clock.now();
		let floor = match state.gate {
			Gate::Buffering { at, .. } => at,
			Gate::Unreserved | Gate::Published => None,
		};
		// Nothing past a scale-less or exhausted track: `modify` refuses it with the reason.
		match state.outputs.tracks() {
			Some(tracks) => tracks.next(now, floor).unwrap_or(now),
			None => now,
		}
	}

	/// The catalog for an edit no caller times, such as a rendition's config or a measured estimate,
	/// published under the lock at the clock's now, or a unit past the last catalog.
	pub(crate) fn edit(&mut self) -> crate::Result<Guard<'_, E>> {
		let state = take(&self.current);
		state.outputs.open()?;

		Ok(Guard {
			state,
			hold: None,
			evicted: Vec::new(),
			updated: false,
			stamp: Stamp::Unstamped,
			undo: Undo::Internal,
			unwinding: std::thread::panicking(),
		})
	}

	/// Stage catalog edits made during one importer decode call and publish the final snapshot when
	/// the scope drops. The scope owns only the shared state handle, so the importer can keep using
	/// its producer and clones while the batch is open.
	pub(crate) fn batch(&self) -> Batch<E> {
		let mut state = take(&self.current);
		state.batch += 1;
		Batch {
			current: self.current.clone(),
		}
	}

	/// [`edit`](Self::edit), published at `change` rather than now: media read faster or slower than
	/// it plays changes at its own times. The initial snapshot still goes out now.
	pub(crate) fn edit_at(&mut self, change: Option<Change>) -> crate::Result<Guard<'_, E>> {
		let mut guard = self.edit()?;
		guard.stamp = change.map_or(Stamp::Unstamped, Stamp::Media);
		Ok(guard)
	}

	/// [`edit_at`](Self::edit_at) `change`, but no later than now, for an edit that leaves the media
	/// as it was described: faster media would otherwise push the catalog past the tracks it lists next, and
	/// slower media would leave it behind them.
	pub(crate) fn edit_by(&mut self, change: Option<Change>) -> crate::Result<Guard<'_, E>> {
		let mut guard = self.edit()?;
		guard.stamp = change.map_or(Stamp::Unstamped, Stamp::By);
		Ok(guard)
	}

	/// [`edit`](Self::edit), published right after the last catalog, for an edit no track starts, ends,
	/// or changes with: a stamp ahead of the media would push back the tracks that media lists next.
	pub(crate) fn edit_aside(&mut self) -> crate::Result<Guard<'_, E>> {
		self.edit_by(Some(Change::From(moq_net::Timestamp::ZERO)))
	}

	/// Declare the rotation an imported file's video has in clockwise degrees, or `None` for upright
	/// video, which clears only a rotation an earlier file declared.
	pub(crate) fn import_rotation(&mut self, rotation: Option<f64>) -> crate::Result<()> {
		let mut guard = self.edit()?;
		let current = guard.state.catalog.video.rotation;
		let imported = guard.state.imported_rotation.is_some() && guard.state.imported_rotation == current;
		if rotation == current || (rotation.is_none() && !imported) {
			return Ok(());
		}
		guard.state.imported_rotation = rotation;
		guard.catalog_mut().video.rotation = rotation;
		guard.commit()
	}

	/// Get a snapshot of the current catalog.
	pub fn snapshot(&self) -> Catalog<E> {
		take(&self.current).catalog.clone()
	}

	/// The broadcast's shared clock: the timeline producers stamp against and the wall mapping
	/// advertised as the catalog's `sync.clock`.
	///
	/// Clones share the timeline, so handing them to concurrent producers keeps every track on
	/// one clock. Taking the clock fixes it: an importer whose first frame arrives later shifts its
	/// timestamps onto this clock rather than moving it, so a clone never goes stale.
	pub fn clock(&self) -> crate::Clock {
		let mut state = take(&self.current);
		state.anchored = true;
		state.clock.clone()
	}

	/// The clock as it stands, without fixing it.
	#[cfg(test)]
	fn current_clock(&self) -> crate::Clock {
		take(&self.current).clock.clone()
	}

	/// The config `name` holds in `C`'s section, cloned without copying the rest of the catalog.
	pub(super) fn config<C: super::RenditionConfig<E>>(&self, name: &str) -> Option<C> {
		C::get_mut(&mut take(&self.current).catalog, name).cloned()
	}

	/// Anchor a timebase on its first timestamp `pts`, which happened at `wall` (or arrived now),
	/// returning the timebase's offset.
	///
	/// A clock nothing has fixed yet is placed so `pts` lands at that instant, and the offset is
	/// zero. A fixed one stays, and the offset shifts `pts` onto it. Either way the timebase keeps the
	/// offset, so every later frame from any of its importers shifts alike.
	pub(super) fn anchor(
		&mut self,
		timebase: &std::sync::OnceLock<super::Offset>,
		pts: moq_net::Timestamp,
		wall: Option<kio::clock::Wall>,
	) -> crate::Result<super::Offset> {
		let mut guard = self.edit()?;
		// Another clone of the timebase may have anchored first; the lock orders them. A placement
		// is refused then, since it would not land where it says.
		if let Some(offset) = timebase.get() {
			if wall.is_some() {
				return Err(crate::Error::UnmappableTimestamp(
					"the timebase already anchored on its first frame".to_string(),
				));
			}
			return Ok(*offset);
		}

		let offset = if guard.state.anchored {
			let clock = &guard.state.clock;
			let at = match wall {
				Some(wall) => clock.reading(wall)?,
				None => clock.now().as_micros().expect("the broadcast clock is scaled") as i128,
			};
			super::Offset::from_micros(at - pts.as_micros()? as i128)?
		} else {
			let since = std::time::Duration::from_micros(u64::try_from(pts.as_micros()?).unwrap_or(u64::MAX));
			// Moved, not replaced: it keeps reading the clock the broadcast was created under.
			let clock = match wall {
				Some(wall) => guard.state.clock.placed(since, wall)?,
				None => guard.state.clock.arrival(since)?,
			};
			let advertised = clock.wall();
			guard.retime(clock)?;
			guard.state.anchored = true;
			match wall {
				// A placement can precede every track. It stages no publish, so the catalog first
				// goes out listing them rather than carrying a clock alone.
				Some(_) => {
					guard.state.catalog.sync.clock = advertised;
					guard.state.bytes = None;
				}
				None => guard.sync.clock = advertised,
			}
			super::Offset::default()
		};

		timebase.set(offset).expect("set under the catalog lock");
		guard.commit()?;
		Ok(offset)
	}

	/// A timestamp base for one source, shared by every importer reading it.
	///
	/// Hand it to each container importer with its `with_timebase`, or shift a source's timestamps
	/// through it directly, so they all shift by one offset. See [`Timebase`](super::Timebase).
	pub fn timebase(&self) -> super::Timebase<E> {
		super::Timebase::new(self.clone())
	}

	/// The broadcast this catalog publishes in, for an importer that mints tracks as it finds them.
	pub(crate) fn broadcast(&self) -> moq_net::broadcast::Producer {
		self.broadcast.clone()
	}

	/// Which importer publishes each CEA-608 caption channel, shared by every clone.
	pub(crate) fn caption_owners(&self) -> crate::container::captions::Owners {
		self.captions.clone()
	}

	/// Begin reserving the initial track set, returning a clonable [`Reserved`](super::Reserved).
	///
	/// Hand it (or clones) to importers, or call its role-specific track constructors. The catalog is
	/// withheld until every reservation is dropped and every created producer either publishes its
	/// config or drops, and after that until the catalog names a track. A one-shot muxer therefore
	/// publishes the complete track list in its first snapshot instead of a half-converged one, and
	/// input that declares no track publishes nothing. An application's extension track counts only
	/// once a track constructor such as [`track`](Self::track) publishes it; one seeded or written
	/// through [`modify`](Self::modify) is invisible to this check. Producers created directly on a
	/// catalog that never reserved publish incrementally.
	///
	/// It only gates: timestamps written through it land verbatim on the catalog's clock (see
	/// [`Timebase`](super::Timebase) for a source on a timeline of its own).
	pub fn reserve(&self) -> super::Reserved<E> {
		super::Reserved::new(self.clone())
	}

	/// Take a rendition name without withholding the catalog's initial snapshot.
	///
	/// Use this for a long-lived incremental producer whose config may arrive
	/// later or never arrive. The returned handle owns the name immediately,
	/// publishes the config on [`set`](super::Rendition::set), and retires it on
	/// drop. Use [`reserve`](Self::reserve) when the initial catalog must wait for
	/// the complete track set instead.
	pub(super) fn rendition<C: super::RenditionConfig<E>>(
		&self,
		name: impl Into<String>,
	) -> crate::Result<super::Rendition<E, C>> {
		super::Rendition::live(self.clone(), name.into())
	}

	/// Publish a video track and own its catalog rendition.
	pub fn video<C: crate::container::Container>(
		&self,
		track: moq_net::track::Producer,
		container: C,
		config: impl Into<Option<hang::catalog::VideoConfig>>,
	) -> crate::Result<crate::container::Producer<C, hang::catalog::VideoConfig>>
	where
		crate::Error: From<C::Error>,
	{
		self.track(track, container, config)
	}

	/// Publish an audio track and own its catalog rendition.
	pub fn audio<C: crate::container::Container>(
		&self,
		track: moq_net::track::Producer,
		container: C,
		config: impl Into<Option<hang::catalog::AudioConfig>>,
	) -> crate::Result<crate::container::Producer<C, hang::catalog::AudioConfig>>
	where
		crate::Error: From<C::Error>,
	{
		self.track(track, container, config)
	}

	/// Publish a text track and own its catalog rendition.
	pub fn text<C: crate::container::Container>(
		&self,
		track: moq_net::track::Producer,
		container: C,
		config: impl Into<Option<hang::catalog::TextConfig>>,
	) -> crate::Result<crate::container::Producer<C, hang::catalog::TextConfig>>
	where
		crate::Error: From<C::Error>,
	{
		self.track(track, container, config)
	}

	/// Publish a track using a custom catalog config.
	pub fn track<C, R>(
		&self,
		track: moq_net::track::Producer,
		container: C,
		config: impl Into<Option<R>>,
	) -> crate::Result<crate::container::Producer<C, R>>
	where
		C: crate::container::Container,
		R: super::RenditionConfig<E>,
		crate::Error: From<C::Error>,
	{
		let rendition = self.rendition(track.name())?;
		self.media(track, container, rendition, config.into(), None)
	}

	/// Count the tracks `lists` finds in the extension toward the initial publish's
	/// [track requirement](State::lists_track), for an importer that records tracks there.
	pub(crate) fn count_ext_tracks(&self, lists: impl Fn(&mut E) -> bool + Send + Sync + 'static) {
		take(&self.current).ext_tracks = Some(Box::new(lists));
	}

	/// Whether a live producer or published config already claims `name` in `R`'s section.
	pub fn is_claimed<R: super::RenditionConfig<E>>(&self, name: &str) -> bool {
		let mut state = take(&self.current);
		R::get_mut(&mut state.catalog, name).is_some() || state.owned.contains_key(&owner_key::<R>(name))
	}

	/// Take `name` in `C`'s section for a new [`Rendition`](super::Rendition), which owns it until
	/// the handle drops.
	///
	/// Errors if a live rendition already holds the name, or if the catalog already carries an entry
	/// under it. That's what makes the rendition the only thing that writes or removes its own slot:
	/// a lazily-configured importer (H.264 before its first SPS) has no catalog entry yet, and
	/// without the name being held an outside write would land in the gap, be overwritten by
	/// [`set`](super::Rendition::set), and then be deleted by the rendition's `Drop`.
	///
	/// Errors too if the catalog would list more renditions than readers accept once every name is
	/// published. A `successor` takes over a rendition already counted.
	pub(super) fn acquire<C: super::RenditionConfig<E>>(&self, name: &str, successor: bool) -> crate::Result<()> {
		let limit = is_media::<C>().then_some(MAX_RENDITIONS + usize::from(successor));
		// Finished renditions make way for a new one. A closed catalog publishes no eviction.
		if let Ok(mut guard) = self.clone().edit_aside() {
			guard.expire(None);
			while limit.is_some_and(|limit| guard.state.renditions() >= limit)
				&& let Some(ended) = guard.state.retained.oldest(Some(&media_sections()))
			{
				guard.evict(ended);
			}
			return guard.state.acquire::<C>(name, limit);
		}
		take(&self.current).acquire::<C>(name, limit)
	}

	/// Evict the finished renditions past the [history cutoff](Config::with_max_age) now that media
	/// reached `edge`.
	pub(crate) fn expire(&self, edge: Option<moq_net::Timestamp>) {
		if self.ended.load(std::sync::atomic::Ordering::Acquire) == 0 {
			return;
		}
		// A closed catalog publishes no eviction.
		if let Ok(mut guard) = self.clone().edit_aside() {
			guard.expire(edge);
		}
	}

	/// How many media tracks have joined so far.
	pub(super) fn joins(&self) -> u64 {
		take(&self.current).joins
	}

	/// Register a live [`Reserved`](super::Reserved) handle.
	pub(super) fn add_reserver(&self) {
		let mut state = take(&self.current);
		match &mut state.gate {
			Gate::Unreserved => {
				state.gate = Gate::Buffering {
					reservers: 1,
					pending: false,
					at: None,
					batch: false,
					wait: None,
				};
				state.intervals.hold();
			}
			Gate::Buffering { reservers, .. } => *reservers += 1,
			// Only the initial publish waits for reservations.
			Gate::Published => {}
		}
	}

	/// Drop a [`Reserved`](super::Reserved) handle, flushing the initial snapshot if that was the
	/// last thing gating it and the catalog names a track.
	/// A `batch` reservation is an explicit outer one, which marks the track set the gate opens
	/// on as the publisher's whole set, if it held anything back: a reservation still outstanding
	/// or a change staged. One released before anything was reserved under it bounds nothing.
	pub(super) fn release_reserver(&mut self, batch: bool) {
		{
			let mut state = take(&self.current);
			if let Gate::Buffering {
				reservers,
				pending,
				batch: batched,
				..
			} = &mut state.gate
			{
				*reservers = reservers.saturating_sub(1);
				*batched |= batch && (*reservers > 0 || *pending);
			}
		}
		self.flush_if_ready();
	}

	/// Whether the initial snapshot is still withheld, so an edit reaches it rather than an update.
	pub(crate) fn buffering(&self) -> bool {
		let mut state = take(&self.current);
		matches!(&state.gate, Gate::Buffering { .. }) && !state.gate_opens()
	}

	/// Publish the buffered snapshot once, if buffering has just finished with a change staged.
	pub(super) fn flush_if_ready(&mut self) {
		flush(&self.current);
	}

	/// Create the successor of track `name` under the next `<name>/<n>` this catalog has not
	/// handed out, for a rendition whose identity changed: a name always means the same content.
	///
	/// A successor's own successor counts on from the same base, so `v/1` is followed by `v/2`.
	pub(crate) fn fresh_track(&self, name: &str, info: moq_net::track::Info) -> moq_net::track::Producer {
		let mut state = take(&self.current);
		let base = match name.rsplit_once('/') {
			Some((base, n)) if n.parse::<u64>().is_ok() && state.revisions.contains_key(base) => base,
			_ => name,
		};
		let revision = state.revisions.entry(base.to_string()).or_default();
		loop {
			*revision += 1;
			// None when someone else published that name explicitly; try the next.
			if let Some(track) = self.broadcast.create_track(format!("{base}/{revision}"), info.clone()) {
				return track;
			}
		}
	}

	/// Build the media [`container::Producer`](crate::container::Producer) for `track`, joining a
	/// video or audio track to the broadcast's join interval with `interval`, its known longest group,
	/// or measuring it without one.
	pub(super) fn media<C, R>(
		&self,
		track: moq_net::track::Producer,
		container: C,
		rendition: super::Rendition<E, R>,
		config: Option<R>,
		interval: Option<std::time::Duration>,
	) -> crate::Result<crate::container::Producer<C, R>>
	where
		C: crate::container::Container,
		R: super::RenditionConfig<E>,
		crate::Error: From<C::Error>,
	{
		// Refused before the rendition publishes a config, so no consumer is told of a track whose
		// first write would fail.
		container.writable()?;
		// Only video and audio promise the interval: a sparse role (text) groups only as often as it
		// has something to say.
		let role = TypeId::of::<R>();
		let member = (role == TypeId::of::<hang::catalog::VideoConfig>()
			|| role == TypeId::of::<hang::catalog::AudioConfig>())
		.then(|| self.join(interval));
		let sent = self.counters(rendition.name());
		let mut producer = crate::container::Producer::with_rendition(track, container, rendition)
			.with_member(member)
			.with_bandwidth(self.bandwidth.clone())
			.with_sent(sent);
		if let Some(config) = config {
			producer.set(config)?;
		}
		Ok(producer)
	}

	/// Build an internal container producer for a non-rendition catalog entry.
	pub(crate) fn media_raw<C>(
		&self,
		track: moq_net::track::Producer,
		container: C,
	) -> crate::Result<crate::container::Producer<C>>
	where
		C: crate::container::Container,
		crate::Error: From<C::Error>,
	{
		let sent = self.counters(track.name());
		Ok(crate::container::Producer::new(track, container)
			.with_bandwidth(self.bandwidth.clone())
			.with_sent(sent))
	}

	/// The counters a track writing under catalog key `name` bumps, for one that writes its groups
	/// by hand rather than through a [`container::Producer`](crate::container::Producer).
	pub(crate) fn counters(&self, name: &str) -> Arc<crate::stats::Sent> {
		self.sent.track(name)
	}

	/// Read the entry for catalog key `name` from [`stats`](Self::stats) without building the map.
	///
	/// Returns `None` if the key is absent. At the 1,024-key limit, new keys can evict ended
	/// tracks. If every entry is live, a new key goes unreported.
	pub fn sent(&self, name: &str) -> Option<hang::stats::Rendition> {
		self.sent.get(name)
	}

	/// What each media track minted under this catalog has written, keyed by its catalog key: the
	/// rendition ID, or the track name for a passthrough or verbatim `mpegts` track.
	///
	/// Counters are cumulative for the life of the catalog, so a track that ended keeps its final
	/// counts and a later track under the same key continues them, until 1,024 keys are held: then
	/// ended tracks make way for new ones. Fold this into a
	/// [`hang::stats::Snapshot`] on the stats interval.
	pub fn stats(&self) -> std::collections::BTreeMap<String, hang::stats::Rendition> {
		self.sent.sent()
	}

	/// A fresh estimator whose `delay` is measured against this catalog's other renditions.
	pub(crate) fn estimator(&self) -> super::Estimator {
		super::Estimator::with_order(self.order.clone())
	}

	/// The allocator passthrough tracks claim on. fMP4 writes groups by hand, so it reads this itself.
	pub(crate) fn bandwidth(&self) -> moq_net::bandwidth::Allocator {
		self.bandwidth.clone()
	}

	/// Join a video or audio track to the broadcast's join interval with `interval`, its known
	/// longest group, or `None` to measure it. Once every member present has one, the largest is
	/// declared as `sync.interval`, unless the catalog already carries one.
	///
	/// The video and audio track constructors call this for you. fMP4 passthrough calls it directly
	/// because it writes groups by hand instead of using a [`container::Producer`](crate::container::Producer).
	pub(crate) fn join(&self, interval: Option<std::time::Duration>) -> super::interval::Member {
		let catalog = self.clone();
		let intervals = {
			let mut state = take(&self.current);
			state.joins += 1;
			state.intervals.clone()
		};
		intervals.join(
			interval,
			Box::new(move |interval| {
				let mut catalog = catalog.clone();
				let Ok(mut guard) = catalog.edit_aside() else {
					return;
				};
				// The publisher's own declaration, seeded or written through `modify`, stands.
				// A failed gate opening may also have rolled back the declaration while this waited on the lock.
				if guard.sync.interval.is_some() || guard.state.intervals.declared() != Some(interval) {
					return;
				}
				guard.sync.interval = Some(interval);
				if let Err(err) = guard.commit() {
					tracing::error!(%err, "failed to publish the join interval");
				}
			}),
		)
	}

	/// The join interval declared from the media tracks, once every one had its own.
	#[cfg(test)]
	pub(crate) fn declared_interval(&self) -> Option<std::time::Duration> {
		take(&self.current).intervals.declared()
	}

	/// Publish `track` as a latest-value JSON track, advertising it in the catalog.
	///
	/// The caller creates the track on the broadcast, as it does for a media track; this writes its
	/// catalog entry and removes the entry when the returned handle drops. The catalog key is
	/// [`track.name()`](moq_net::track::Producer::name) verbatim. Create `track` with a
	/// [`timescale`](moq_net::track::Info::timescale), since every write is stamped on the
	/// broadcast clock, and with [`compression`](moq_net::track::Info::compression) set: JSON is small and
	/// repetitive.
	///
	/// `config` is a [`json::Config`](crate::json::Config) for the `json` section, or an
	/// application's own entry embedding a [`JsonConfig`](hang::catalog::JsonConfig) (see
	/// [`IntoRendition`](super::IntoRendition)). The producer sets its `mode`, and publishes the
	/// rest as declared. With
	/// [`deltas`](crate::json::Config::deltas), create `track` with a
	/// [`refresh`](moq_net::track::Info::refresh) ratio and drive
	/// [`Snapshot::poll_refresh`](crate::json::Snapshot::poll_refresh), so joiners get a fresh group.
	///
	/// Errors if the entry's section already carries that name, for example an entry seeded
	/// through [`Config::with_catalog`] or one pointing at a sibling broadcast, if the entry
	/// references another broadcast, or with [`moq_net::TimestampError::Untimed`] if `track` has no
	/// timescale.
	pub fn json_snapshot<T: serde::Serialize>(
		&self,
		track: moq_net::track::Producer,
		config: impl super::IntoRendition<E, hang::catalog::JsonConfig>,
	) -> crate::Result<crate::json::Snapshot<T>> {
		let rendition = self.data_entry(track.name())?;
		let deltas = config.deltas();
		crate::json::Snapshot::new(track, rendition, config.into_rendition(), deltas)
	}

	/// Publish `track` as an append-log JSON track, advertising it in the catalog.
	///
	/// See [`json_snapshot`](Self::json_snapshot) for the lifecycle; this differs only in that every
	/// record is preserved rather than superseded.
	pub fn json_stream<T: serde::Serialize>(
		&self,
		track: moq_net::track::Producer,
		config: impl super::IntoRendition<E, hang::catalog::JsonConfig>,
	) -> crate::Result<crate::json::Stream<T>> {
		let rendition = self.data_entry(track.name())?;
		crate::json::Stream::new(track, rendition, config.into_rendition())
	}

	/// Reserve the catalog entry a data producer owns, keyed by its track name.
	///
	/// The rendition is reserved but not yet set, so the caller fills it in with the config for the
	/// mode it is about to publish. Reserving is what rejects a name the catalog already carries,
	/// including an entry with no local track behind it (seeded through
	/// [`Config::with_catalog`], or pointing at a sibling broadcast), which publishing over would
	/// silently replace and then retire when this handle drops.
	fn data_entry<C: super::RenditionConfig<E>>(&self, name: &str) -> crate::Result<super::Rendition<E, C>> {
		self.reserve().init(name)
	}

	/// Create a consumer for this catalog, receiving updates as they're published.
	///
	/// Safe to call while a [`Guard`] is held. Once a failed publish dropped the catalog tracks, a
	/// consumer opened before ends with [`Dropped`](moq_net::Error::Dropped), and this returns it.
	pub fn consume(&self) -> Result<super::Consumer<E>, moq_net::Error> {
		if self.failed.load(std::sync::atomic::Ordering::Acquire) {
			return Err(moq_net::Error::Dropped);
		}
		Ok(super::Consumer::hang(self.reader.clone()))
	}

	/// A handle on the catalog tracks, for tests to read them directly.
	#[cfg(test)]
	fn tracks(&self) -> Tracks<E> {
		take(&self.current)
			.outputs
			.tracks()
			.expect("the catalog tracks")
			.clone()
	}

	/// Number of Hang catalog snapshots emitted, for importer batching tests.
	#[cfg(test)]
	pub(crate) fn published(&self) -> u64 {
		self.tracks().published[0].load(std::sync::atomic::Ordering::Relaxed)
	}

	/// The terminal outcome once the catalog tracks are closed.
	pub(crate) fn closed(&self) -> Option<crate::Error> {
		take(&self.current).outputs.closed()
	}

	/// Finish publishing to this catalog.
	///
	/// A failure is final: both catalog tracks are dropped, so their readers end, and every later
	/// call reports it.
	pub fn finish(&mut self) -> crate::Result<()> {
		// No more media comes to measure, so what is listed goes out as it stands.
		let waited = take(&self.current).end_wait();
		if waited {
			self.flush_if_ready();
		}
		let _hold = kio::hold();
		let mut state = take(&self.current);
		let tracks = state.outputs.open()?;
		// Through clones: the tracks stay held for late readers.
		let result = tracks.hang.clone().finish().map_err(crate::Error::from).and_then(|_| {
			let msf = tracks.msf_track.clone().finish();
			msf.map(drop).map_err(crate::Error::from)
		});
		match result {
			Ok(()) => {
				if let Some(report) = &self.report {
					report.finish();
				}
				state.outputs.finish();
				Ok(())
			}
			Err(err) => {
				if let Some(report) = &self.report {
					report.close();
				}
				state.fail(err.clone());
				Err(err)
			}
		}
	}
}

/// RAII guard for modifying a catalog with automatic publishing on drop.
///
/// Obtained via [`Producer::modify`]. Derefs to the [`Catalog<E>`](super::hang::Catalog), so base
/// sections are editable directly and application sections are editable through `ext`.
///
/// On drop, the hang and MSF catalog tracks are updated if the catalog was
/// mutated. That publish cannot return an error, so a failure (an extension that won't serialize,
/// a catalog too large for a frame) drops the catalog tracks instead, for every clone: their readers
/// end with [`Dropped`](moq_net::Error::Dropped) rather than wait on a stale catalog, and the next
/// [`Producer::modify`] returns the error. A stamp [refused](Producer::modify) on publishing is
/// the exception: the edit is undone, so it is logged and the tracks stay open. Call
/// [`commit`](Self::commit) when the caller can act on the failure itself. A panic while the guard
/// is held publishes nothing and puts the catalog back as the guard found it, so a torn edit never
/// reaches the wire. That costs one copy of the catalog on the guard's first edit. A guard opened
/// while the thread is already unwinding publishes as usual.
pub struct Guard<'a, E: CatalogExt = ()> {
	state: MutexGuard<'a, State<E>>,
	/// Holds back the wakes a publish or a failure (dropping the tracks) causes until `state`
	/// unlocks, which it does first as the earlier field: a reader woken inline may reach the
	/// catalog through a clone, which would deadlock on the held lock. Opened only to publish,
	/// so the caller's own edit wakes whatever it signals.
	hold: Option<kio::Hold>,
	/// The tracks of evicted renditions, dropped once `state` unlocks: ending one may run a handler
	/// that reaches the catalog.
	evicted: Vec<moq_net::track::Producer>,
	updated: bool,
	stamp: Stamp,
	/// What an unwinding panic restores.
	undo: Undo<E>,
	/// Whether the guard opened during an unwind, as a cleanup `Drop` does: that edit is whole and
	/// publishes as usual. Only a panic that began while the guard was held tears an edit.
	unwinding: bool,
}

/// What a guard puts back if a panic unwinds it mid-edit.
enum Undo<E> {
	/// A crate-internal edit, which keeps the catalog whole on its own: nothing is copied, and
	/// the edit goes out with the next publish.
	Internal,
	/// A caller's edit that has not begun, so nothing is copied yet.
	Armed,
	/// The catalog as it was before the caller's first edit.
	Saved(Box<Catalog<E>>),
}

/// When a guard's publish lands, and whether that was checked yet.
enum Stamp {
	/// Stamped on publishing.
	Unstamped,
	/// At this media change, or a unit past the last catalog when that passed it.
	Media(Change),
	/// At this media change or now, whichever is earlier, or a unit past the last catalog.
	By(Change),
	/// At the caller's timestamp, checked before the edit.
	Checked(moq_net::Timestamp),
}

impl Stamp {
	/// The caller's timestamp, if it gave one.
	fn at(&self) -> Option<moq_net::Timestamp> {
		match self {
			Self::Checked(at) => Some(*at),
			Self::Unstamped | Self::Media(_) | Self::By(_) => None,
		}
	}
}

/// Where on the media timeline a track's change takes effect.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Change {
	/// From this frame on, the first the change covers.
	From(moq_net::Timestamp),
	/// Past this frame, the last before the change.
	Past(moq_net::Timestamp),
}

impl Change {
	/// The change `next` or this one, whichever is later.
	pub(crate) fn later(self, next: Self) -> Self {
		let (Self::From(at) | Self::Past(at)) = self;
		let (Self::From(other) | Self::Past(other)) = next;
		match crate::container::time(other) < crate::container::time(at) {
			true => self,
			false => next,
		}
	}
}

impl<E: CatalogExt> Guard<'_, E> {
	/// Read under the same lock as a subsequent write, without marking the catalog dirty.
	pub(super) fn config<C: super::RenditionConfig<E>>(&mut self, name: &str) -> Option<C> {
		C::get_mut(&mut self.state.catalog, name).cloned()
	}

	/// The catalog to edit, marked for publishing, and copied first for a caller's guard so an
	/// unwinding panic can put it back.
	fn catalog_mut(&mut self) -> &mut Catalog<E> {
		self.save();
		self.updated = true;
		self.state.bytes = None;
		&mut self.state.catalog
	}

	/// Copy the catalog as a caller's guard found it, once, before its first edit.
	fn save(&mut self) {
		if let Undo::Armed = self.undo {
			self.undo = Undo::Saved(Box::new(self.state.catalog.clone()));
		}
	}

	/// Discard an edit before releasing the catalog lock.
	fn restore(&mut self) {
		if let Undo::Saved(before) = std::mem::replace(&mut self.undo, Undo::Internal) {
			self.state.catalog = *before;
			self.state.bytes = None;
			self.updated = false;
		}
	}

	/// Update the MSFTS track in the same revision as its Hang passthrough entry.
	pub(crate) fn mpeg2ts(&mut self, track: Option<moq_msf::Track>) {
		self.state.msf.mpeg2ts = track;
		self.state.bytes = None;
		self.updated = true;
	}

	/// Publish the edited catalog to every catalog track, returning any error.
	///
	/// Consumes the guard, so the subsequent drop publishes nothing. A no-op if the catalog was never
	/// mutated, and still withheld while a [`Reserved`](super::Reserved) gates the initial snapshot.
	/// Unlike a drop, a failure here leaves the tracks open: the caller has the error and decides
	/// what to do with it, such as undoing the offending edit and committing again. A withheld edit
	/// over the limits readers accept fails here too, not at the publish it would have joined.
	pub fn commit(mut self) -> crate::Result<()> {
		self.hold.get_or_insert_with(kio::hold);
		if self.updated && self.state.bytes.is_none() && matches!(self.state.gate, Gate::Buffering { .. }) {
			// The caller has the error, so dropping the guard has nothing left to report.
			self.state.check().inspect_err(|_| self.updated = false)?;
		}
		self.publish()
	}

	/// [`commit`](Self::commit), putting back the config a [write](Self::write) replaced if the
	/// publish fails: its track is still being written, so it stays listed.
	pub(super) fn commit_or_restore<C: super::RenditionConfig<E>>(
		mut self,
		replaced: Option<(&str, C)>,
	) -> crate::Result<()> {
		self.hold.get_or_insert_with(kio::hold);
		self.publish().inspect_err(|_| {
			if let Some((name, config)) = replaced {
				config.insert(&mut self.state.catalog, name);
				self.state.bytes = None;
			}
		})
	}

	/// Stamp this publish at `timestamp`, refused with
	/// [`TimestampRewind`](crate::container::TimestampRewind) unless it passes the last published
	/// catalog's, or the stamp still waiting on the initial publish.
	///
	/// Checked before any edit against the producer's capture clock.
	fn stamp(&mut self, timestamp: moq_net::Timestamp) -> crate::Result<()> {
		// The guard holds the lock every publish runs under, so nothing lands before this one.
		// Nothing is on the wire yet while buffering, but the initial publish will be stamped at the
		// staged timestamp, which this one must pass.
		self.stamp = match self.state.gate {
			Gate::Buffering { at: floor, .. } => {
				self.passes(timestamp, floor)?;
				Stamp::Checked(timestamp)
			}
			Gate::Unreserved | Gate::Published => {
				let tracks = self.state.outputs.open()?;
				for track in [&tracks.hang_track, &tracks.msf_track] {
					crate::start::after(track, timestamp)?;
				}
				Stamp::Checked(timestamp)
			}
		};
		Ok(())
	}

	/// Whether `timestamp` lands past `floor` on both catalog tracks, or lands on them at all.
	fn passes(&self, timestamp: moq_net::Timestamp, floor: Option<moq_net::Timestamp>) -> crate::Result<()> {
		let start = |track: &moq_net::track::Producer, timestamp| -> crate::Result<u64> {
			Ok(track.info().rescale(timestamp)?.value())
		};
		let tracks = self.state.outputs.open()?;
		for track in [&tracks.hang_track, &tracks.msf_track] {
			let at = start(track, timestamp)?;
			if let Some(floor) = floor
				&& at <= start(track, floor)?
			{
				return Err(crate::container::TimestampRewind { timestamp, floor }.into());
			}
		}
		Ok(())
	}

	/// The stamp staged for the initial publish, moved onto `clock`, or `None` when none is.
	fn staged_on(&self, clock: &crate::Clock) -> crate::Result<Option<moq_net::Timestamp>> {
		match self.state.gate {
			Gate::Buffering { at: Some(staged), .. } => Ok(Some(restamp(&self.state.clock, clock, staged)?)),
			_ => Ok(None),
		}
	}

	/// Move the producer onto `clock` when an importer anchors its media timestamps.
	///
	/// The stamp staged for the initial publish was given on the old clock, so it moves onto the same
	/// moment on the new one, and one that can't is refused, leaving the clock as it was.
	fn retime(&mut self, clock: crate::Clock) -> crate::Result<()> {
		let staged = self.staged_on(&clock)?;
		if let (Gate::Buffering { at, .. }, Some(staged)) = (&mut self.state.gate, staged) {
			*at = Some(staged);
		}
		self.state.clock = clock;
		Ok(())
	}

	/// Write `config` under `name`, refusing it with the catalog unchanged if it redefines the
	/// rendition's identity, won't serialize, or takes the catalog past the size readers accept, so
	/// the reserved snapshot never retains a bad edit.
	///
	/// It takes the place of the `replaces` entry, whose config is returned.
	///
	/// The entry is checked in a catalog holding only it and the extension: the media and data
	/// sections serialize each entry on its own, and the rest was checked when it was written, so
	/// cloning or serializing them would make declaring N renditions cost N². The extension is kept
	/// whole because its serializer may depend on its combined entries.
	pub(super) fn write<C: super::RenditionConfig<E>>(
		&mut self,
		name: &str,
		config: C,
		replaces: Option<&str>,
	) -> crate::Result<Option<C>> {
		let state = &mut *self.state;
		let mut alone = Catalog::default();
		alone.ext = state.catalog.ext.clone();
		config.clone().insert(&mut alone, name);
		super::tracks::check_identity(&state.catalog, &alone, name)?;
		let base = &state.outputs.open()?.msf_track.broadcast().path;
		let added = check_len(&alone)?.max(json_len(&to_msf(&alone, base, &|_, _| true))?);

		let previous = C::get_mut(&mut state.catalog, name).cloned();
		let replaced = replaces.and_then(|name| C::get_mut(&mut state.catalog, name).cloned());
		if let Some(name) = replaces {
			C::remove(&mut state.catalog, name);
		}
		config.insert(&mut state.catalog, name);

		// The entry alone takes at least what it adds, so only a sum past the limit needs the whole
		// catalog measured.
		state.bytes = state.bytes.map(|bytes| bytes + added);
		if state.bytes.is_none_or(|bytes| bytes > MAX_BYTES)
			&& let Err(err) = self.fit()
		{
			let state = &mut *self.state;
			state.bytes = None;
			C::remove(&mut state.catalog, name);
			if let Some(previous) = previous {
				previous.insert(&mut state.catalog, name);
			}
			if let (Some(name), Some(replaced)) = (replaces, replaced) {
				replaced.insert(&mut state.catalog, name);
			}
			return Err(err);
		}
		self.updated = true;
		Ok(replaced)
	}

	/// [`check`](State::check) the catalog, evicting finished renditions while it isn't accepted.
	fn fit(&mut self) -> crate::Result<()> {
		let state = &mut *self.state;
		let Err(err) = state.check() else { return Ok(()) };
		// Keep the history when even dropping all of it wouldn't make room.
		let listed = state.catalog.clone();
		state.retained.strip(&mut state.catalog);
		let fits = state.check();
		state.catalog = listed;
		fits.map_err(|_| err)?;
		while self.state.check().is_err()
			&& let Some(ended) = self.state.retained.oldest(None)
		{
			self.evict(ended);
		}
		Ok(())
	}

	/// Keep the finished rendition `name` listed, along with its `track`, which presented `span` and
	/// closed `window`.
	pub(super) fn retain<C: super::RenditionConfig<E>>(
		&mut self,
		name: &str,
		track: moq_net::track::Producer,
		window: super::Window,
		span: super::Span,
	) {
		self.state.retained.push(Ended {
			key: owner_key::<C>(name),
			remove: C::remove,
			track,
			whole: window.holds(span),
			end: window.closes().and_then(crate::container::time),
			at: kio::clock::now(),
		});
		self.expire(span.end);
	}

	/// Evict the finished renditions past the [history cutoff](Config::with_max_age) now that media
	/// reached `edge`.
	fn expire(&mut self, edge: Option<moq_net::Timestamp>) {
		let edge = edge.and_then(crate::container::time);
		while let Some(ended) = self.state.retained.expired(edge) {
			self.evict(ended);
		}
	}

	/// Drop a finished rendition's entry, name, and track.
	fn evict(&mut self, ended: Ended<E>) {
		// The name first, as in `release`.
		self.state.owned.remove(&ended.key);
		(ended.remove)(&mut self.state.catalog, &ended.key.1);
		self.state.bytes = None;
		self.updated = true;
		self.evicted.push(ended.track);
	}

	/// Publish a mutated catalog once, clearing the flag so it isn't published again.
	fn publish(&mut self) -> crate::Result<()> {
		if !self.updated {
			return Ok(());
		}
		self.updated = false;

		// Withhold every emit while still buffering the initial reserved set, or until a reserved
		// catalog names a track; the mutation stays in `current` and `pending` marks it for the
		// flush once the gate opens.
		let mut at = self.stamp.at();
		let opens = self.state.gate_opens();
		if let Gate::Buffering {
			pending, at: staged, ..
		} = &mut self.state.gate
		{
			// An unstamped change keeps the staged stamp, landing no earlier than its neighbour, as
			// an unstamped publish lands past a stamped one. That holds for the change opening the
			// gate too.
			at = at.or(*staged);
			if !opens {
				*pending = true;
				*staged = at;
				return Ok(());
			}
		} else if let Stamp::Media(change) | Stamp::By(change) = self.stamp {
			let now = match self.stamp {
				Stamp::By(_) => Some(self.state.clock.now()),
				_ => None,
			};
			let tracks = self.state.outputs.open()?;
			at = Some(match change {
				Change::From(at) | Change::Past(at)
					if let Some(now) = now
						&& crate::container::time(now) < crate::container::time(at) =>
				{
					tracks.next(now, None)?
				}
				Change::From(at) => tracks.next(at, None)?,
				Change::Past(at) => tracks.next(at, Some(at))?,
			});
		}
		if self.state.batch > 0 {
			let previous = self.state.staged.take();
			self.state.staged = Some(match (previous, at) {
				(Some(Some(previous)), Some(current)) => {
					Some(if crate::container::time(previous) >= crate::container::time(current) {
						previous
					} else {
						current
					})
				}
				(Some(None), current) => current,
				(Some(previous), None) => previous,
				(None, current) => current,
			});
			return Ok(());
		}
		self.state.emit(at)
	}

	/// Mark the rendition holding `name` in `C`'s section as listed, so it counts toward the
	/// initial publish's [track requirement](State::lists_track).
	pub(super) fn list<C: super::RenditionConfig<E>>(&mut self, name: &str) {
		if let Some(listed) = self.state.owned.get_mut(&owner_key::<C>(name)) {
			*listed = true;
		}
	}

	/// Hold the initial publish for one more rendition's measurement, unless its
	/// [wait](Config::with_estimate_wait) is over.
	pub(super) fn wait(&mut self) {
		if let Some(wait) = self.state.wait() {
			wait.add();
			if wait.poll_expired().is_ready() {
				self.state.end_wait();
			}
		}
	}

	/// The initial publish's [wait](Config::with_estimate_wait), `None` without one or once it is over.
	pub(super) fn waiting(&mut self) -> Option<&super::wait::Wait> {
		self.state.wait().map(|wait| &*wait)
	}

	/// A rendition held through [`wait`](Self::wait) was measured, or is gone. Publishing this
	/// guard opens the gate if it was the last.
	pub(super) fn measured(&mut self) {
		if let Some(wait) = self.state.wait() {
			wait.remove();
			// The gate is read by the publish, which only runs for an edit.
			self.updated = true;
		}
	}

	/// End the wait if it allows no more than the `media` one track has written, publishing with
	/// this guard.
	pub(super) fn outlast(&mut self, media: std::time::Duration) {
		if self.state.wait().is_some_and(|wait| wait.outlasted(media)) {
			self.state.end_wait();
			self.updated = true;
		}
	}

	/// Release a name taken by [`Producer::acquire`], along with the entry it owns.
	///
	/// Both under one lock, so an [`acquire`](Producer::acquire) never sees the rendition half-gone:
	/// name freed with its entry still there (a spurious duplicate), or entry gone with the name
	/// still held (a spurious refusal).
	///
	/// The name goes first, before any caller code. [`RenditionConfig::remove`](super::RenditionConfig::remove)
	/// is a third-party hook that can panic, and a stranded entry is recoverable while a stranded
	/// name is not: nothing would ever reserve it again.
	pub(super) fn release<C: super::RenditionConfig<E>>(&mut self, name: &str, present: bool) {
		self.state.owned.remove(&owner_key::<C>(name));

		if present {
			// Not saved for an unwind to restore: the name is already free, so an entry put back
			// would strand it, while a half-removed entry goes out with the next edit.
			C::remove(&mut self.state.catalog, name);
			self.updated = true;
		}
	}
}

impl<E: CatalogExt> Deref for Guard<'_, E> {
	type Target = Catalog<E>;

	fn deref(&self) -> &Self::Target {
		&self.state.catalog
	}
}

impl<E: CatalogExt> DerefMut for Guard<'_, E> {
	fn deref_mut(&mut self) -> &mut Self::Target {
		self.catalog_mut()
	}
}

impl Guard<'_, Extra> {
	/// Set (or replace) a top-level application catalog section, republished on drop.
	///
	/// [`Extra::set`] rejects reserved Hang and MSF root names, including retired sections.
	pub fn set_section(&mut self, name: impl Into<String>, value: serde_json::Value) -> crate::Result<()> {
		self.save();
		self.state.catalog.ext.set(name, value)?;
		self.state.bytes = None;
		self.updated = true;
		Ok(())
	}

	/// Remove a top-level application catalog section, republished on drop if it existed.
	///
	/// Returns the section's previous value, or `None` if it was absent.
	pub fn remove_section(&mut self, name: &str) -> Option<serde_json::Value> {
		self.state.catalog.ext.get(name)?;
		self.catalog_mut().ext.remove(name)
	}
}

impl<E: CatalogExt> Drop for Guard<'_, E> {
	fn drop(&mut self) {
		self.hold.get_or_insert_with(kio::hold);
		if std::thread::panicking() && !self.unwinding {
			// The edit may be half done: publish nothing, and put back a caller's edit so the next
			// publish doesn't carry it either.
			self.restore();
			return;
		}
		if let Err(err) = self.publish() {
			tracing::error!(%err, "failed to publish the catalog on guard drop, dropping its tracks");
			self.state.fail(err);
		}
	}
}

/// Determine the SAP starting type for a given video codec.
///
/// SAP type 1: closed GOP with no leading pictures (IDR at every SAP).
/// Used for VP8, which has no B-frames.
///
/// SAP type 2: closed GOP with possible leading pictures. Used for codecs
/// that can carry B-frames (H.264, AV1, VP9) since the encoder may emit
/// leading B-frames after an IDR.
///
/// Returns None for unknown codecs (and H.265, which we don't yet validate
/// the SAP behavior of) so the field is omitted from the catalog.
fn video_sap_type(codec: &hang::catalog::VideoCodec) -> Option<u8> {
	use hang::catalog::VideoCodec;
	match codec {
		VideoCodec::VP8 => Some(1),
		VideoCodec::H264(_) | VideoCodec::AV1(_) | VideoCodec::VP9(_) => Some(2),
		_ => None,
	}
}

/// The MSF packaging that announces `container`.
///
/// Name every known container: a catch-all to a known packaging is what announced LOC as legacy. A
/// container this build has no packaging for keeps its wire kind, as hang says an unrecognized one
/// must be ignored (no MSF consumer claims one it does not know).
fn packaging_of(container: &hang::catalog::Container) -> moq_msf::Packaging {
	match container {
		hang::catalog::Container::Cmaf { .. } => moq_msf::Packaging::Cmaf,
		hang::catalog::Container::Loc => moq_msf::Packaging::Loc,
		hang::catalog::Container::Legacy => moq_msf::Packaging::Legacy,
		hang::catalog::Container::Raw => moq_msf::Packaging::Raw,
		hang::catalog::Container::Cts => moq_msf::Packaging::Cts,
		other => moq_msf::Packaging::Unknown(crate::error::container_kind(other)),
	}
}

/// Convert a catalog to its MSF equivalent: the media sections become MSF tracks and the
/// extension rides the MSF root under the same member names it uses in the hang catalog.
///
/// MSF has no windows, so a rendition that declares one is listed only once it finished and `whole`
/// says nothing it presented is left out, by config type and name.
pub(crate) fn to_msf<E: CatalogExt>(
	catalog: &Catalog<E>,
	base: &moq_net::Path,
	whole: &dyn Fn(TypeId, &str) -> bool,
) -> moq_msf::Catalog<E> {
	let mut catalog_media = catalog.without_ext();
	strip_clipped(&mut catalog_media.video.renditions, whole);
	strip_clipped(&mut catalog_media.audio.renditions, whole);
	strip_clipped(&mut catalog_media.text.renditions, whole);
	let mut msf = to_msf_media(&catalog_media, base);
	msf.ext = catalog.ext.clone();
	msf
}

/// Drop the renditions with a window that aren't `whole`.
fn strip_clipped<C: super::RenditionConfig<()>>(
	renditions: &mut std::collections::BTreeMap<String, C>,
	whole: &dyn Fn(TypeId, &str) -> bool,
) {
	let windowed = |config: &C| (config.window()).is_some_and(|window| window.start.is_some() || window.end.is_some());
	renditions.retain(|name, config| !windowed(config) || whole(TypeId::of::<C>(), name));
}

/// Convert the base media sections of a hang catalog into MSF tracks.
///
/// MSF names a track by its absolute namespace and wire name. Refuse a reference whose
/// namespace readers would mistake for the catalog broadcast.
/// A later rendition with the same identity replaces the earlier one.
fn to_msf_media<E: CatalogExt>(catalog: &hang::Catalog, base: &moq_net::Path) -> moq_msf::Catalog<E> {
	let mut tracks = Vec::new();
	let reference = |id: &str, config: &dyn Reference| {
		let name = config.track(id);
		let namespace = match config.broadcast().filter(|rel| !rel.is_empty()) {
			None => None,
			Some(rel) => {
				let Some(target) = base.try_resolve(rel) else {
					tracing::error!(rendition = id, %rel, %base, "MSF broadcast reference escapes the root");
					return None;
				};
				if target == *base {
					None
				} else if super::msf::names_catalog(&target, base) {
					tracing::error!(rendition = id, %rel, %base, "MSF readers would take this namespace as the catalog's own");
					return None;
				} else {
					Some(target.to_string())
				}
			}
		};
		Some((name.to_string(), namespace))
	};

	// MSF has no disabled flag, so listing a disabled rendition would make it selectable.
	// Map order rather than `enabled()`'s ranking, so a later duplicate identity still wins below.
	let unwindowed = super::unwindowed(catalog.video.renditions.values().filter(|config| config.enabled));
	let video = || (catalog.video.renditions.iter()).filter(|(_, config)| config.enabled && unwindowed.lists(*config));
	let has_multiple_video = video().nth(1).is_some();
	for (name, config) in video() {
		let packaging = packaging_of(&config.container);

		let init_data = match &config.container {
			hang::catalog::Container::Cmaf { init, .. } => Some(base64::engine::general_purpose::STANDARD.encode(init)),
			_ => config
				.description
				.as_ref()
				.map(|d| base64::engine::general_purpose::STANDARD.encode(d.as_ref())),
		};

		let sap_type = video_sap_type(&config.codec);
		let Some((wire, namespace)) = reference(name, config) else {
			continue;
		};
		let mut track = moq_msf::Track::new(wire, packaging);
		track.namespace = namespace;
		track.is_live = true;
		track.role = Some(moq_msf::Role::Video);
		track.codec = Some(config.codec.to_string());
		track.width = config.coded_width;
		track.height = config.coded_height;
		track.framerate = config.framerate.filter(|fps| *fps != 0.0);
		track.bitrate = config.bitrate;
		track.init_data = init_data.map(Into::into);
		track.render_group = Some(1);
		track.alt_group = if has_multiple_video { Some(1) } else { None };
		track.max_grp_sap_starting_type = sap_type;
		track.max_obj_sap_starting_type = sap_type;
		track.jitter = config.jitter.filter(|jitter| !jitter.is_zero());
		track.delay = config.delay.filter(|delay| !delay.is_zero());
		tracks.push(track);
	}

	let selectable = |config: &hang::catalog::AudioConfig| config.enabled && config.autoselect;
	let unwindowed = super::unwindowed(catalog.audio.renditions.values().filter(|config| selectable(config)));
	for (name, config) in
		(catalog.audio.renditions.iter()).filter(|(_, config)| selectable(config) && unwindowed.lists(*config))
	{
		let packaging = packaging_of(&config.container);

		let init_data = match &config.container {
			hang::catalog::Container::Cmaf { init, .. } => Some(base64::engine::general_purpose::STANDARD.encode(init)),
			_ => config
				.description
				.as_ref()
				.map(|d| base64::engine::general_purpose::STANDARD.encode(d.as_ref())),
		};

		let Some((wire, namespace)) = reference(name, config) else {
			continue;
		};
		let mut track = moq_msf::Track::new(wire, packaging);
		track.namespace = namespace;
		track.is_live = true;
		track.role = Some(moq_msf::Role::Audio);
		track.lang = config.lang.clone();
		track.codec = Some(config.codec.to_string());
		track.samplerate = Some(config.sample_rate);
		track.channel_config = Some(config.channel_count.to_string());
		track.bitrate = config.bitrate;
		track.init_data = init_data.map(Into::into);
		track.render_group = Some(1);
		track.max_grp_sap_starting_type = Some(1);
		track.max_obj_sap_starting_type = Some(1);
		track.jitter = config.jitter.filter(|jitter| !jitter.is_zero());
		track.delay = config.delay.filter(|delay| !delay.is_zero());
		tracks.push(track);
	}

	let unwindowed = super::unwindowed(catalog.text.renditions.values());
	for (name, config) in (catalog.text.renditions.iter()).filter(|(_, config)| unwindowed.lists(*config)) {
		let packaging = packaging_of(&config.container);
		let Some((wire, namespace)) = reference(name, config) else {
			continue;
		};
		let mut track = moq_msf::Track::new(wire, packaging);
		track.namespace = namespace;
		track.is_live = true;
		track.role = Some(config.role.to_string().parse().unwrap());
		track.codec = Some(config.format.to_string());
		track.lang = config.lang.clone();
		track.label = config.label.clone();
		if let hang::catalog::Container::Cmaf { init, .. } = &config.container {
			track.init_data = Some(base64::engine::general_purpose::STANDARD.encode(init).into());
		}
		track.render_group = Some(1);
		track.jitter = config.jitter.filter(|jitter| !jitter.is_zero());
		track.delay = config.delay.filter(|delay| !delay.is_zero());
		tracks.push(track);
	}

	let mut index = HashMap::new();
	let mut unique: Vec<moq_msf::Track> = Vec::with_capacity(tracks.len());
	for track in tracks {
		match index.entry((track.namespace.clone(), track.name.clone())) {
			Entry::Occupied(entry) => unique[*entry.get()] = track,
			Entry::Vacant(entry) => {
				entry.insert(unique.len());
				unique.push(track);
			}
		}
	}
	if unique
		.iter()
		.filter(|track| track.role == Some(moq_msf::Role::Audio))
		.nth(1)
		.is_some()
	{
		// IDs group tracks within this catalog snapshot. ID 1 is reserved for the video ladder.
		let mut groups = HashMap::new();
		for track in unique
			.iter_mut()
			.filter(|track| track.role == Some(moq_msf::Role::Audio))
		{
			let lang = track.lang.as_ref().map(|lang| lang.to_ascii_lowercase());
			let next = groups.len() as u32 + 2;
			track.alt_group = Some(*groups.entry(lang).or_insert(next));
		}
	}
	moq_msf::Catalog::with_ext(unique, E::default())
}

#[cfg(test)]
mod test;
