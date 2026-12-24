use moq_net::frame::Frame;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use base64::Engine;
use hang::catalog::Reference;

use super::hang::{Catalog, CatalogExt, Extra};

/// Reports whether the extension lists a track of its own.
type ExtTracks<E> = Box<dyn Fn(&mut E) -> bool + Send + Sync>;

/// The most JSON either catalog may take, in bytes, since every reader refuses more.
pub(super) const MAX_BYTES: usize = 1024 * 1024;

/// The most video, audio, text, and thumbnail renditions a catalog may list, since every reader
/// refuses more.
pub(super) const MAX_RENDITIONS: usize = 256;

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
	owned: BTreeMap<(std::any::TypeId, String), bool>,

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
		let (msf, _) = self.msf.serialize(&self.catalog, base)?;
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
			Gate::Buffering { batch, .. } => {
				let before = (self.intervals.opening(), self.catalog.sync.interval);
				self.settle(batch);
				Some(before)
			}
			Gate::Unreserved | Gate::Published => None,
		};
		let emitted = self.acceptable().and_then(|()| {
			let tracks = self.outputs.open_mut()?;
			tracks.emit(&self.catalog, &mut self.msf, &self.clock, at)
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

	/// The initial publish is going out as a buffering gate opens: the media tracks reserved by
	/// then may be the publisher's whole set, so it carries their join interval once every one has
	/// its interval (see [`Intervals::open`](super::interval::Intervals::open)). The publisher's own
	/// `sync.interval` stands.
	fn settle(&mut self, batch: bool) {
		if let Some(interval) = self.intervals.open(batch)
			&& self.catalog.sync.interval.is_none()
		{
			self.catalog.sync.interval = Some(interval);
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
		use std::any::TypeId;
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
	fn render<E: CatalogExt>(&self, catalog: &Catalog<E>, base: &moq_net::Path) -> crate::Result<Option<Rendered>> {
		let (json, declared) = self.serialize(catalog, base)?;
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
		base: &moq_net::Path,
	) -> crate::Result<(String, Declarations)> {
		let mut msf = to_msf(catalog, base);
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
fn media_sections() -> [std::any::TypeId; 4] {
	use std::any::TypeId;
	[
		TypeId::of::<hang::catalog::VideoConfig>(),
		TypeId::of::<hang::catalog::AudioConfig>(),
		TypeId::of::<hang::catalog::TextConfig>(),
		TypeId::of::<hang::catalog::ThumbnailConfig>(),
	]
}

/// Whether `C`'s section is a [media](media_sections) one.
fn is_media<C: 'static>() -> bool {
	media_sections().contains(&std::any::TypeId::of::<C>())
}

/// The key a rendition name is held under: its section (the config type) plus the name.
fn owner_key<C: 'static>(name: &str) -> (std::any::TypeId, String) {
	(std::any::TypeId::of::<C>(), name.to_string())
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
					.ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
				let bumped = floor
					.value()
					.checked_add(1)
					.ok_or(moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
				at = moq_net::Timestamp::new(bumped, scale)
					.map_err(|_| moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch))?;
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
		let rendered = msf.render(catalog, &self.msf_track.broadcast().path)?;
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

// Manual Clone so a producer is cheaply clonable regardless of whether `E` is.
impl<E: CatalogExt> Clone for Producer<E> {
	fn clone(&self) -> Self {
		Self {
			report: self.report.clone(),
			broadcast: self.broadcast.clone(),
			current: self.current.clone(),
			reader: self.reader.clone(),
			failed: self.failed.clone(),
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
			})
		});

		Ok(Self {
			report,
			broadcast: broadcast.clone(),
			current,
			reader,
			failed,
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
			updated: false,
			stamp: Stamp::Unstamped,
			undo: Undo::Internal,
			unwinding: std::thread::panicking(),
		})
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
		let mut state = take(&self.current);
		let key = owner_key::<C>(name);
		if C::get_mut(&mut state.catalog, name).is_some() || state.owned.contains_key(&key) {
			return Err(hang::Error::Duplicate(name.to_string()).into());
		}
		let limit = MAX_RENDITIONS + usize::from(successor);
		if is_media::<C>() && state.renditions() >= limit {
			return Err(hang::Error::TooManyRenditions(MAX_RENDITIONS).into());
		}
		state.owned.insert(key, false);
		Ok(())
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
		matches!(take(&self.current).gate, Gate::Buffering { .. })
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
		let role = std::any::TypeId::of::<R>();
		let member = (role == std::any::TypeId::of::<hang::catalog::VideoConfig>()
			|| role == std::any::TypeId::of::<hang::catalog::AudioConfig>())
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
				let Ok(mut guard) = catalog.edit() else {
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
	/// references another broadcast, or with [`moq_net::StreamError::TimestampMismatch`] if `track` has no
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
	/// At the caller's timestamp, checked before the edit.
	Checked(moq_net::Timestamp),
}

impl Stamp {
	/// The caller's timestamp, if it gave one.
	fn at(&self) -> Option<moq_net::Timestamp> {
		match self {
			Self::Checked(at) => Some(*at),
			Self::Unstamped => None,
		}
	}
}

impl<E: CatalogExt> Guard<'_, E> {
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
		let added = check_len(&alone)?.max(json_len(&to_msf(&alone, base))?);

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
			&& let Err(err) = state.check()
		{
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
pub(crate) fn to_msf<E: CatalogExt>(catalog: &Catalog<E>, base: &moq_net::Path) -> moq_msf::Catalog<E> {
	let mut msf = to_msf_media(&catalog.without_ext(), base);
	msf.ext = catalog.ext.clone();
	msf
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
	let video = || catalog.video.renditions.iter().filter(|(_, config)| config.enabled);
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

	for (name, config) in catalog.audio.renditions.iter().filter(|(_, config)| config.enabled) {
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

	for (name, config) in &catalog.text.renditions {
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
mod test {
	mod framerate;

	use std::collections::BTreeMap;

	use super::super::hang::Consumer;
	use crate::catalog::Stream as _;
	use std::str::FromStr;
	use std::task::Poll;

	use bytes::Bytes;
	use hang::catalog::{AudioCodec, AudioConfig, Container, H264, VideoConfig};

	use super::*;

	#[test]
	fn msf_preserves_audio_language_and_groups_only_alternates() {
		let mut catalog = hang::Catalog::default();
		for name in ["video-hd", "video-sd"] {
			let config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
			catalog.video.insert(name, config).unwrap();
		}
		for (name, lang) in [
			("disabled", Some("fr")),
			("english-hd", Some("en-US")),
			("english-sd", Some("EN-us")),
			("spanish", Some("es-419")),
			("untagged", None),
		] {
			let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
			config.lang = lang.map(str::to_owned);
			config.enabled = name != "disabled";
			catalog.audio.insert(name, config).unwrap();
		}
		let base = moq_net::Path::empty();
		let msf = to_msf_media::<()>(&catalog, &base);
		let groups: Vec<_> = msf.tracks.iter().map(|track| track.alt_group.unwrap()).collect();
		assert_eq!(groups, [1, 1, 2, 2, 3, 4]);

		let wire = serde_json::to_vec(&msf).unwrap();
		let decoded: moq_msf::Catalog = serde_json::from_slice(&wire).unwrap();
		let restored = crate::catalog::msf::from_msf(&decoded, &base).unwrap();
		assert!(!restored.audio.renditions.contains_key("disabled"));
		for (name, config) in catalog.audio.enabled() {
			assert_eq!(restored.audio.renditions[name].lang, config.lang);
		}

		catalog.audio.renditions.get_mut("disabled").unwrap().enabled = true;
		let msf = to_msf_media::<()>(&catalog, &base);
		assert!(msf.tracks.iter().any(|track| track.name == "disabled"));
	}

	#[test]
	fn msf_omits_disabled_video_and_its_alternate_group() {
		let mut catalog = hang::Catalog::default();
		for name in ["video-hd", "video-sd"] {
			let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
			config.enabled = name != "video-sd";
			catalog.video.insert(name, config).unwrap();
		}
		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
		let tracks: Vec<_> = msf
			.tracks
			.iter()
			.map(|track| (track.name.as_str(), track.alt_group))
			.collect();
		assert_eq!(tracks, [("video-hd", None)]);

		catalog.video.renditions.get_mut("video-sd").unwrap().enabled = true;
		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
		let tracks: Vec<_> = msf
			.tracks
			.iter()
			.map(|track| (track.name.as_str(), track.alt_group))
			.collect();
		assert_eq!(tracks, [("video-hd", Some(1)), ("video-sd", Some(1))]);
	}

	#[tokio::test(start_paused = true)]
	async fn msf_publishes_the_referenced_namespace() {
		for (path, expected) in [(Some("room/catalog"), "room/left"), (Some(""), "left"), (None, "left")] {
			let (origin, driver) = moq_net::origin::Producer::new(Default::default());
			let driver = tokio::spawn(moq_net::clock::run(driver));
			let mut broadcast = match path {
				Some(path) => origin
					.route(path, moq_net::origin::RouteOptions::hidden())
					.unwrap()
					.broadcast()
					.clone(),
				None => moq_net::broadcast::Info::new().produce(),
			};
			let mut producer = Producer::new(&mut broadcast, Config::default()).unwrap();
			let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
			config.container = Container::Loc;
			config.broadcast = Some(moq_net::path::Relative::new("./left").unwrap());
			producer
				.modify(producer.next_timestamp())
				.unwrap()
				.video
				.renditions
				.insert("video".into(), config);
			let mut track = broadcast
				.consume()
				.track(moq_msf::DEFAULT_NAME)
				.unwrap()
				.subscribe(None)
				.await
				.unwrap()
				.ordered();
			let mut group = track.next_group().await.unwrap().unwrap();
			let frame = group.read_frame().await.unwrap().unwrap();
			let wire: serde_json::Value = serde_json::from_slice(&frame.payload).unwrap();
			assert_eq!(wire["tracks"][0]["namespace"], expected);
			driver.abort();
		}
	}

	#[test]
	fn msf_omits_media_report_discovery() {
		let catalog =
			hang::Catalog::<()>::from_str(include_str!("../../../hang/fixtures/catalog-stats-echo.json")).unwrap();
		let msf = to_msf::<()>(&catalog, &moq_net::Path::empty());
		let value = serde_json::to_value(msf).unwrap();
		assert!(value.get("stats").is_none());
		assert!(value.get("echo").is_none());
		assert!(!value["tracks"].as_array().unwrap().is_empty());
	}

	#[tokio::test(start_paused = true)]
	async fn a_dropped_clone_keeps_a_finished_catalog() {
		let mut broadcast = moq_net::broadcast::Info::default().produce();
		let mut catalog = Producer::<()>::new(&mut broadcast, Config::default()).unwrap();
		let copy = catalog.clone();
		let mut reader = broadcast
			.consume()
			.track(hang::Catalog::DEFAULT_NAME)
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		catalog.finish().unwrap();
		drop(copy);
		while reader.recv_group().await.unwrap().is_some() {}
		assert!(matches!(
			catalog.modify(catalog.next_timestamp()).err(),
			Some(crate::Error::Moq(moq_net::Error::Closed))
		));
	}

	/// `moq fetch` and the relay's `/fetch` read the newest catalog group to its end, however long
	/// the catalog then stays unchanged.
	#[tokio::test(start_paused = true)]
	async fn the_newest_catalog_group_reads_whole_while_live() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::<()>::new(&mut broadcast, Config::default()).unwrap();
		catalog
			.modify(catalog.next_timestamp())
			.unwrap()
			.video
			.insert("video", hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8))
			.unwrap();

		for name in [hang::Catalog::DEFAULT_NAME, moq_msf::DEFAULT_NAME] {
			let track = broadcast.consume().track(name).unwrap();
			let mut reader = track.subscribe(None).await.unwrap();
			let mut group = reader.recv_group().await.unwrap().unwrap();
			assert!(group.read_frame().await.unwrap().is_some(), "{name}");
			let end = kio::clock::timeout(std::time::Duration::from_secs(30), group.read_frame()).await;
			assert!(end.expect(name).unwrap().is_none(), "{name}");
		}
	}

	/// The catalog and its MSF twin both rank above media. They're the index a player reads
	/// before any media is useful, and they're small enough that sitting above media can't starve
	/// it. Regression: the MSF track was minted with no `Info` at all, so one broadcast advertised
	/// its hang catalog at 100 and the same catalog in MSF at 0.
	#[tokio::test(start_paused = true)]
	async fn non_media_tracks_rank_above_media() {
		use hang::catalog::PRIORITY;

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let _catalog = Producer::<()>::new(&mut broadcast, Config::default()).unwrap();

		let consumer = broadcast.consume();
		for name in [hang::Catalog::DEFAULT_NAME, moq_msf::DEFAULT_NAME] {
			let track = consumer.track(name).expect("track");
			let info = track.info().await.expect("info");
			assert_eq!(info.priority, PRIORITY.catalog, "{name} should rank with the catalog");
		}
	}

	#[test]
	fn text_tracks_round_trip_through_msf() {
		for (format, role) in [
			(hang::catalog::TextFormat::Vtt, hang::catalog::TextRole::Caption),
			(hang::catalog::TextFormat::Ttml, hang::catalog::TextRole::Subtitle),
			(
				hang::catalog::TextFormat::Utf8,
				hang::catalog::TextRole::Unknown("commentary".into()),
			),
		] {
			let mut config = hang::catalog::TextConfig::new(format);
			config.role = role;
			config.lang = Some("es-419".into());
			config.label = Some("Español".into());
			config.jitter = Some(std::time::Duration::from_millis(7));
			config.delay = Some(std::time::Duration::from_millis(11));
			config.container = Container::Loc;
			let mut catalog = hang::Catalog::<()>::default();
			catalog.text.insert("text", config.clone()).unwrap();
			let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
			assert_eq!(msf.tracks.len(), 1);
			let wire = msf.to_json().unwrap();
			assert!(wire.contains(r#""lang":"es-419""#));
			assert!(wire.contains(r#""label":"Español""#));
			let msf = moq_msf::Catalog::<()>::from_str(&wire).unwrap();
			let decoded = crate::catalog::msf::from_msf(&msf, &moq_net::Path::empty()).unwrap();
			assert_eq!(decoded.text.renditions["text"], config);
			let mut roundtrip = hang::Catalog::<()>::default();
			roundtrip.text = decoded.text;
			assert_eq!(
				to_msf_media::<()>(&roundtrip, &moq_net::Path::empty()).tracks,
				msf.tracks
			);
		}
	}

	#[test]
	fn msf_names_each_track_by_its_wire_name() {
		let catalog = hang::Catalog::<()>::from_str(
			r#"{"video": {"renditions": {
				"hd": {"codec": "avc1.64001f", "container": {"kind": "legacy"}},
				"left": {"broadcast": "./left", "track": "video", "codec": "avc1.64001f", "container": {"kind": "legacy"}},
				"right": {"broadcast": "./right", "track": "video", "codec": "avc1.64001f", "container": {"kind": "legacy"}}
			}}}"#,
		)
		.unwrap();
		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
		let names: Vec<_> = msf.tracks.iter().map(|track| track.name.as_str()).collect();
		assert_eq!(names, ["hd", "video", "video"]);
		assert_eq!(msf.tracks[1].namespace.as_deref(), Some("left"));
		assert_eq!(msf.tracks[2].namespace.as_deref(), Some("right"));
	}

	#[test]
	fn cross_broadcast_renditions_round_trip_through_msf() {
		let base = moq_net::Path::from_static("room/catalog");
		let catalog = hang::Catalog::<()>::from_str(r#"{
			"video": {"renditions": {"view": {"broadcast": "./left", "track": "video", "codec": "vp8", "container": {"kind": "loc"}}}},
			"audio": {"renditions": {"sound": {"broadcast": "./right", "track": "audio", "codec": "opus", "sampleRate": 48000, "numberOfChannels": 2, "container": {"kind": "loc"}}}},
			"text": {"renditions": {"words": {"broadcast": "../captions", "track": "text", "format": "vtt", "role": "caption", "container": {"kind": "loc"}}}}
		}"#).unwrap();
		let msf = to_msf_media::<()>(&catalog, &base);
		let wire = msf.to_json().unwrap();
		let msf = moq_msf::Catalog::<()>::from_str(&wire).unwrap();
		let restored = crate::catalog::msf::from_msf(&msf, &base).unwrap();
		assert_eq!(
			base.try_resolve(restored.video.renditions["video"].broadcast.as_ref().unwrap()),
			Some(moq_net::Path::from_static("room/left"))
		);
		assert_eq!(
			base.try_resolve(restored.audio.renditions["audio"].broadcast.as_ref().unwrap()),
			Some(moq_net::Path::from_static("room/right"))
		);
		assert_eq!(
			base.try_resolve(restored.text.renditions["text"].broadcast.as_ref().unwrap()),
			Some(moq_net::Path::from_static("captions"))
		);
	}

	#[test]
	fn msf_refuses_unresolvable_broadcast_references() {
		let base = moq_net::Path::from_static("room/catalog");
		for reference in ["../../left", "../../../left"] {
			let mut catalog = hang::Catalog::<()>::default();
			let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
			config.broadcast = Some(moq_net::path::Relative::new(reference).unwrap());
			catalog.video.renditions.insert("video".into(), config);
			assert!(to_msf_media::<()>(&catalog, &base).tracks.is_empty());
			assert!(to_msf_media::<()>(&catalog, &moq_net::Path::empty()).tracks.is_empty());
		}
	}

	#[test]
	fn msf_names_a_parent_omits_self_and_refuses_longer_suffixes() {
		let base = moq_net::Path::from_static("composition/composition");
		let mut catalog = hang::Catalog::<()>::default();
		for (id, reference) in [
			("self", "composition"),
			("parent", "."),
			("longer", "guest/composition/composition"),
		] {
			let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
			config.container = Container::Loc;
			config.broadcast = Some(moq_net::path::Relative::new(reference).unwrap());
			catalog.video.renditions.insert(id.into(), config);
		}
		let wire = to_msf_media::<()>(&catalog, &base).to_json().unwrap();
		// `@moq/watch` reads the same fixture.
		let fixture = include_str!("../../fixtures/msf-parent.json");
		assert_eq!(
			serde_json::from_str::<serde_json::Value>(&wire).unwrap(),
			serde_json::from_str::<serde_json::Value>(fixture).unwrap()
		);

		let msf = moq_msf::Catalog::<()>::from_str(&wire).unwrap();
		let restored = crate::catalog::msf::from_msf(&msf, &base).unwrap().video.renditions;
		assert_eq!(restored.len(), 2);
		assert_eq!(restored["self"].broadcast, None);
		assert_eq!(
			base.try_resolve(restored["parent"].broadcast.as_ref().unwrap()),
			Some(moq_net::Path::from_static("composition"))
		);
	}

	/// MSF names a track by namespace and name, but a reader keys renditions by name alone, so
	/// the later of two same-named tracks wins there.
	#[test]
	fn msf_names_are_unique_per_namespace_and_the_last_wins_a_hang_id() {
		let base = moq_net::Path::from_static("room/catalog");
		let mut catalog = hang::Catalog::<()>::default();
		for (id, broadcast) in [("left", "./left"), ("right", "./right")] {
			let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
			config.track = Some("video".into());
			config.broadcast = Some(moq_net::path::Relative::new(broadcast).unwrap());
			catalog.video.renditions.insert(id.into(), config);
		}
		let msf = to_msf_media::<()>(&catalog, &base);
		assert_eq!(msf.tracks.len(), 2);
		assert_eq!(msf.tracks[0].namespace.as_deref(), Some("room/left"));
		assert_eq!(msf.tracks[1].namespace.as_deref(), Some("room/right"));
		let restored = crate::catalog::msf::from_msf(&msf, &base).unwrap();
		assert_eq!(restored.video.renditions.len(), 1);
		assert_eq!(
			base.try_resolve(restored.video.renditions["video"].broadcast.as_ref().unwrap()),
			Some(moq_net::Path::from_static("room/right"))
		);
	}

	/// Two renditions naming one track in one broadcast advertise it once, as the later one.
	#[test]
	fn msf_repeated_identity_keeps_the_last() {
		let mut catalog = hang::Catalog::<()>::default();
		for (id, width) in [("a", 640), ("b", 1280)] {
			let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
			config.container = Container::Loc;
			config.track = Some("video".into());
			config.coded_width = Some(width);
			catalog.video.renditions.insert(id.into(), config);
		}
		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
		assert_eq!(msf.tracks.len(), 1);
		assert_eq!(msf.tracks[0].name, "video");
		assert_eq!(msf.tracks[0].width, Some(1280));
	}

	#[test]
	fn media_tracks_take_the_catalogs_max_age() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();

		// Unset, a catalog mints hang's media max age, sized so a segmented egress can serve a
		// full playlist window.
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		assert_eq!(
			catalog.track_info(hang::catalog::PRIORITY.video).max_age,
			Some(hang::container::MAX_AGE)
		);

		// `None` is an explicit unlimited, not a request for the default.
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default().with_max_age(None)).unwrap();
		assert_eq!(catalog.track_info(hang::catalog::PRIORITY.video).max_age, None);

		// An override reaches every media track this catalog mints, and does NOT disturb the
		// timescale hang pins (or survive a retimescale for a source-scale container).
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = Config::default().with_max_age(std::time::Duration::from_secs(3));
		let catalog = Producer::new(&mut broadcast, config).unwrap();

		let info = catalog.track_info(hang::catalog::PRIORITY.video);
		assert_eq!(info.max_age, Some(std::time::Duration::from_secs(3)));
		assert_eq!(info.timescale, Some(hang::container::TIMESCALE));
		// The catalog tracks stay fresh as long, for a reader holding each update until its timestamp.
		for track in [&catalog.tracks().hang_track, &catalog.tracks().msf_track] {
			assert_eq!(track.info().max_age, Some(std::time::Duration::from_secs(3)));
		}

		let at = info.with_timescale(moq_net::Timescale::MILLI);
		assert_eq!(at.max_age, Some(std::time::Duration::from_secs(3)));
		assert_eq!(at.timescale, Some(moq_net::Timescale::MILLI));

		// Every handle mints under the same policy, whatever order it was taken in: the codec
		// paths hold a reservation and the container paths hold a clone.
		assert_eq!(
			catalog.reserve().track_info(hang::catalog::PRIORITY.video).max_age,
			Some(std::time::Duration::from_secs(3))
		);
		assert_eq!(
			catalog.clone().track_info(hang::catalog::PRIORITY.video).max_age,
			Some(std::time::Duration::from_secs(3))
		);
	}

	#[test]
	fn publishes_one_compressed_catalog_track() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();

		let track = catalog.tracks().hang_track.consume();
		assert_eq!(
			catalog.tracks().hang_track.info().compression,
			moq_net::track::Compression::Deflate,
			"catalog.json is compressed"
		);
		assert_eq!(
			catalog.tracks().msf_track.info().compression,
			moq_net::track::Compression::None,
			"the MSF catalog is not"
		);
		let mut consumer = Consumer::new(track);

		{
			let mut guard = catalog.modify(catalog.next_timestamp()).unwrap();
			guard
				.audio
				.renditions
				.insert("audio0".to_string(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
		}
		let expected = catalog.snapshot();

		let waiter = kio::Waiter::noop();
		let got = match consumer.poll_next(&waiter) {
			Poll::Ready(Ok(Some(c))) => c.value,
			other => panic!("expected a catalog, got {other:?}"),
		};
		assert_eq!(got, expected);
	}

	/// A panic while the guard is held publishes nothing, and puts back what it had edited so the
	/// next edit doesn't publish the torn half either.
	#[test]
	fn a_panicking_edit_is_discarded() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		catalog
			.mutate(
				|c| {
					c.video.renditions.insert("video0".to_string(), h264_config());
				},
				catalog.next_timestamp(),
			)
			.unwrap();
		let published = catalog.snapshot();
		assert_eq!(sent(&catalog), Some(0));

		let at = catalog.next_timestamp();
		let mut edited = catalog.clone();
		let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			let mut guard = edited.modify(at).unwrap();
			guard.video.renditions.clear();
			panic!("half way through an edit");
		}));
		assert!(panicked.is_err());
		assert_eq!(sent(&catalog), Some(0), "the torn edit never published");
		assert_eq!(catalog.snapshot(), published, "the torn edit was put back");

		catalog.mutate(|_| {}, catalog.next_timestamp()).unwrap();
		assert_eq!(sent(&catalog), Some(0), "nothing left over to publish");
	}

	/// A guard a cleanup `Drop` opens while a panic unwinds holds a whole edit, so it publishes.
	#[test]
	fn an_edit_opened_while_unwinding_publishes() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		catalog
			.mutate(
				|c| {
					c.video.renditions.insert("video0".to_string(), h264_config());
				},
				catalog.next_timestamp(),
			)
			.unwrap();
		assert_eq!(sent(&catalog), Some(0));

		struct Cleanup(Producer);
		impl Drop for Cleanup {
			fn drop(&mut self) {
				let at = self.0.next_timestamp();
				self.0.mutate(|c| c.video.renditions.clear(), at).unwrap();
			}
		}
		let cleanup = Cleanup(catalog.clone());
		let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
			let _cleanup = cleanup;
			panic!("the task failed");
		}));
		assert!(panicked.is_err());
		assert_eq!(sent(&catalog), Some(1), "the cleanup published");
		assert!(catalog.snapshot().video.renditions.is_empty());
	}

	#[test]
	fn mutate_composes_independent_owners() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let mut plain = Consumer::new(catalog.tracks().hang_track.consume());

		catalog
			.mutate(
				|c| {
					c.audio
						.renditions
						.insert("audio0".to_string(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
				},
				catalog.next_timestamp(),
			)
			.unwrap();

		// The second owner starts from the published catalog and adds its own section.
		catalog
			.mutate(
				|c| {
					c.video.renditions.insert("video0".to_string(), h264_config());
				},
				catalog.next_timestamp(),
			)
			.unwrap();

		// A closure that changes nothing publishes nothing: the catalog track runs one snapshot per
		// group, so a third publish would open a third group.
		catalog.mutate(|_| {}, catalog.next_timestamp()).unwrap();
		assert_eq!(sent(&catalog), Some(1));

		let expected = catalog.snapshot();
		let waiter = kio::Waiter::noop();
		let mut last = None;
		while let Poll::Ready(Ok(Some(c))) = plain.poll_next(&waiter) {
			last = Some(c.value);
		}
		assert_eq!(last.unwrap(), expected);
		assert!(expected.audio.renditions.contains_key("audio0"));
		assert!(expected.video.renditions.contains_key("video0"));
	}

	/// A clock reading between the newest group's start and its latest frame, as one behind media
	/// written ahead of it is, would land inside the open group, so it moves past that frame.
	#[test]
	fn a_clock_reading_passes_the_newest_groups_latest_frame() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::<()>::new(&mut broadcast, Config::default()).unwrap();
		let net = broadcast
			.create_track("video0", catalog.track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let wire = crate::catalog::hang::Wire::legacy(crate::container::Kind::Video);
		let mut video = catalog.video(net, wire, h264_config()).unwrap();
		let now = catalog.timestamp(None).unwrap().as_micros().unwrap() as u64;
		let write = |video: &mut crate::container::Producer<_, _>, micros, keyframe| {
			let timestamp = moq_net::Timestamp::from_micros(micros).unwrap();
			video.write(crate::container::Frame {
				timestamp,
				decode: None,
				duration: None,
				payload: Bytes::from_static(b"frame"),
				keyframe,
			})
		};
		write(&mut video, now, true).unwrap();
		write(&mut video, now + 5_000_000, false).unwrap();

		let next = video.timestamp(None).unwrap().as_micros().unwrap() as u64;
		assert!(next > now + 5_000_000, "{next} is inside the group from {now}");
		write(&mut video, next, true).unwrap();
	}

	/// An untimed edit stamps under the lock, so it never publishes behind a stamped one that went
	/// first: there is no window between reading a timestamp and taking the lock.
	#[test]
	fn an_untimed_edit_never_rewinds_past_a_stamped_one() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let mut plain: Consumer = Consumer::new(catalog.tracks().hang_track.consume());

		let ahead = catalog.next_timestamp().as_micros().unwrap() + 10_000_000;
		let ahead = moq_net::Timestamp::from_micros(ahead.try_into().unwrap()).unwrap();
		catalog
			.mutate(
				|c| {
					c.audio
						.renditions
						.insert("audio0".to_string(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
				},
				ahead,
			)
			.unwrap();
		catalog
			.mutate(
				|c| {
					c.video.renditions.insert("video0".to_string(), h264_config());
				},
				None,
			)
			.unwrap();

		// The reader skips to the newest snapshot: the untimed one.
		let waiter = kio::Waiter::noop();
		let mut last = None;
		while let Poll::Ready(Ok(Some(c))) = plain.poll_next(&waiter) {
			last = Some(c);
		}
		let untimed = last.expect("a catalog");
		assert!(untimed.value.video.renditions.contains_key("video0"));
		assert!(untimed.at > ahead, "{:?} rewound past {ahead:?}", untimed.at);
	}

	#[test]
	fn modify_refuses_a_finished_catalog() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();

		catalog
			.modify(catalog.next_timestamp())
			.unwrap()
			.audio
			.renditions
			.insert("audio0".to_string(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
		catalog.finish().unwrap();

		assert!(matches!(
			catalog.modify(catalog.next_timestamp()),
			Err(crate::Error::Moq(moq_net::Error::Closed))
		));
	}

	/// A publish nobody can return the error for drops both catalog tracks at once, while the
	/// importers' clones still live, so readers end instead of waiting on a stale catalog.
	#[test]
	fn a_dropped_failed_edit_drops_every_catalog_track() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = Config::default().with_catalog(Catalog::<Extra>::default());
		let mut catalog = Producer::<Extra>::new(&mut broadcast, config).unwrap();
		let mut copy = catalog.clone();
		let mut hang = catalog.tracks().hang.consume().ordered();
		let mut msf = catalog.tracks().msf_track.subscribe(None).ordered();

		// Something the hang track rejects, so the publish fails before the MSF track is reached.
		catalog
			.modify(catalog.next_timestamp())
			.unwrap()
			.set_section("big", "x".repeat(crate::jitter::MAX_BYTES + 1).into())
			.unwrap();

		let waiter = kio::Waiter::noop();
		assert!(matches!(
			hang.poll_next_group(&waiter),
			Poll::Ready(Err(moq_net::Error::Dropped))
		));
		assert!(
			matches!(msf.poll_next_group(&waiter), Poll::Ready(Err(moq_net::Error::Dropped))),
			"a track the publish never reached must not outlive the others"
		);
		for handle in [&mut catalog, &mut copy] {
			assert!(matches!(
				handle.modify(handle.next_timestamp()),
				Err(crate::Error::Hang(hang::Error::TooLarge(MAX_BYTES)))
			));
			assert!(matches!(handle.consume(), Err(moq_net::Error::Dropped)));
		}
		assert!(matches!(
			copy.finish(),
			Err(crate::Error::Hang(hang::Error::TooLarge(MAX_BYTES)))
		));
	}

	/// A waker that, like a reader polled inline, reaches the catalog through a clone when woken,
	/// recording whether the catalog lock was free so a regression fails instead of deadlocking.
	struct Reentrant {
		catalog: Producer<Extra>,
		woken: Mutex<Vec<bool>>,
	}

	impl std::task::Wake for Reentrant {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}

		fn wake_by_ref(self: &Arc<Self>) {
			let free = self.catalog.current.try_lock().is_ok();
			if free {
				self.catalog.snapshot();
				// Refused once failed; it must only not block.
				let _ = self.catalog.consume();
			}
			// Not `unwrap`: a panic in a wake running from a destructor would abort the test.
			self.woken.lock().unwrap_or_else(|p| p.into_inner()).push(free);
		}
	}

	impl Reentrant {
		fn assert_woken_unlocked(&self) {
			let woken = self.woken.lock().unwrap();
			assert!(!woken.is_empty(), "the reader was never woken");
			assert!(woken.iter().all(|&free| free), "woken under the catalog lock");
		}
	}

	/// A catalog reader parked on a waker that re-enters the catalog when woken.
	fn reentrant(catalog: &Producer<Extra>) -> (Arc<Reentrant>, crate::catalog::Consumer<Extra>, kio::Waiter) {
		let wake = Arc::new(Reentrant {
			catalog: catalog.clone(),
			woken: Mutex::default(),
		});
		let waiter = kio::Waiter::new(std::task::Waker::from(wake.clone()));
		let mut reader = catalog.consume().unwrap();
		assert!(reader.poll_next(&waiter).is_pending());
		(wake, reader, waiter)
	}

	/// A failure nobody was reading still reaches a reader opened afterwards, though the dropped
	/// track, unread, ended cleanly.
	#[test]
	fn a_reader_opened_after_an_unread_failure_sees_it() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = Config::default().with_catalog(Catalog::<Extra>::default());
		let mut catalog = Producer::<Extra>::new(&mut broadcast, config).unwrap();
		catalog
			.modify(catalog.next_timestamp())
			.unwrap()
			.set_section("big", "x".repeat(crate::jitter::MAX_BYTES + 1).into())
			.unwrap();
		assert!(matches!(catalog.consume(), Err(moq_net::Error::Dropped)));
	}

	/// An open guard holds back only its own publish's wakes: one the caller's edit causes elsewhere
	/// lands at once, so a caller waiting on its acknowledgement doesn't stall.
	#[test]
	fn an_open_guard_lets_other_wakes_through() {
		let _clock = crate::clock::mock();
		struct Flag(std::sync::atomic::AtomicBool);
		impl std::task::Wake for Flag {
			fn wake(self: Arc<Self>) {
				self.wake_by_ref();
			}
			fn wake_by_ref(self: &Arc<Self>) {
				self.0.store(true, std::sync::atomic::Ordering::SeqCst);
			}
		}

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = Config::default().with_catalog(Catalog::<Extra>::default());
		let mut catalog = Producer::<Extra>::new(&mut broadcast, config).unwrap();
		let other = kio::Shared::new(0u8);
		let flag = Arc::new(Flag(Default::default()));
		let waiter = kio::Waiter::new(std::task::Waker::from(flag.clone()));
		let ready = |value: &kio::Ref<'_, u8>| match **value {
			0 => Poll::Pending,
			_ => Poll::Ready(()),
		};
		assert!(other.poll(&waiter, ready).is_pending());

		let mut guard = catalog.modify(catalog.next_timestamp()).unwrap();
		guard.set_section("note", "x".into()).unwrap();
		*other.lock() = 1;
		assert!(
			flag.0.load(std::sync::atomic::Ordering::SeqCst),
			"held back by the guard"
		);
		guard.commit().unwrap();
	}

	/// The failure dropping the catalog tracks wakes their readers only after the guard unlocks, so a
	/// reader woken inline can reach the catalog through a clone.
	#[test]
	fn a_failed_edit_wakes_readers_after_unlocking() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = Config::default().with_catalog(Catalog::<Extra>::default());
		let mut catalog = Producer::<Extra>::new(&mut broadcast, config).unwrap();
		let (wake, mut reader, waiter) = reentrant(&catalog);

		catalog
			.modify(catalog.next_timestamp())
			.unwrap()
			.set_section("big", "x".repeat(crate::jitter::MAX_BYTES + 1).into())
			.unwrap();

		wake.assert_woken_unlocked();
		assert!(matches!(
			reader.poll_next(&waiter),
			Poll::Ready(Err(crate::Error::Moq(moq_net::Error::Dropped)))
		));
	}

	/// The same for a buffered initial publish that fails when its last reservation resolves.
	#[test]
	fn a_failed_initial_publish_wakes_readers_after_unlocking() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = Config::default().with_catalog(Catalog::<Extra>::default());
		let mut catalog = Producer::<Extra>::new(&mut broadcast, config).unwrap();
		let (wake, mut reader, waiter) = reentrant(&catalog);

		let reserved = catalog.reserve();
		let mut guard = catalog.modify(catalog.next_timestamp()).unwrap();
		guard.video.renditions.insert("video0".to_string(), h264_config());
		guard
			.set_section("big", "x".repeat(crate::jitter::MAX_BYTES + 1).into())
			.unwrap();
		// Dropped, since a commit would refuse the edit now.
		drop(guard);
		assert!(wake.woken.lock().unwrap().is_empty(), "buffered, so nothing published");

		drop(reserved);
		wake.assert_woken_unlocked();
		assert!(matches!(
			reader.poll_next(&waiter),
			Poll::Ready(Err(crate::Error::Moq(moq_net::Error::Dropped)))
		));
	}

	/// A reader opened through a clone while a guard is held needs no lock, and sees the edit.
	#[test]
	fn a_reader_opens_while_a_guard_is_held() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let copy = catalog.clone();

		let mut reader = None;
		catalog
			.mutate(
				|c| {
					c.audio
						.renditions
						.insert("audio0".to_string(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
					reader = Some(copy.consume().unwrap());
				},
				catalog.next_timestamp(),
			)
			.unwrap();

		let next = reader.unwrap().poll_next(&kio::Waiter::noop());
		let Poll::Ready(Ok(Some(published))) = next else {
			panic!("expected the published catalog, got {next:?}");
		};
		assert!(published.value.audio.renditions.contains_key("audio0"));
	}

	/// A commit the hang track refuses leaves MSF to publish on the retry, even when the MSF
	/// catalog it rendered is the one the retry renders: the refused edit was Hang-only metadata.
	#[test]
	fn a_retried_commit_publishes_the_msf_catalog_the_failure_skipped() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();

		let mut guard = catalog.modify(catalog.next_timestamp()).unwrap();
		guard
			.video
			.renditions
			.insert("video0".to_string(), VideoConfig::new(hang::catalog::VideoCodec::VP8));
		let mut binary = hang::catalog::BinaryConfig::new(hang::catalog::Mode::Snapshot);
		binary.mime = Some("x".repeat(crate::jitter::MAX_BYTES + 1));
		guard.binary.insert("blob", binary).unwrap();
		assert!(matches!(
			guard.commit(),
			Err(crate::Error::Hang(hang::Error::TooLarge(MAX_BYTES)))
		));
		assert_eq!(msf_sent(&catalog), None);

		let mut guard = catalog.modify(catalog.next_timestamp()).unwrap();
		guard.binary.tracks.remove("blob");
		guard.commit().unwrap();
		assert_eq!(sent(&catalog), Some(0));
		assert_eq!(msf_sent(&catalog), Some(0));
		let tracks = msf_wire(&catalog).tracks;
		assert_eq!(tracks.len(), 1);
		assert_eq!(tracks[0].name, "video0");
	}

	#[test]
	fn a_failed_commit_leaves_the_catalog_open() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = Config::default().with_catalog(Catalog::<Extra>::default());
		let mut catalog = Producer::<Extra>::new(&mut broadcast, config).unwrap();

		let mut guard = catalog.modify(catalog.next_timestamp()).unwrap();
		guard
			.set_section("big", "x".repeat(crate::jitter::MAX_BYTES + 1).into())
			.unwrap();
		assert!(matches!(
			guard.commit(),
			Err(crate::Error::Hang(hang::Error::TooLarge(MAX_BYTES)))
		));

		// The caller got the error, so the tracks stay usable once the catalog fits again.
		catalog
			.modify(catalog.next_timestamp())
			.unwrap()
			.remove_section("big")
			.unwrap();
		catalog.finish().unwrap();
		assert_eq!(sent(&catalog), Some(0));
	}

	/// Every consumer refuses an ID naming both a video and an audio rendition, so the producer
	/// refuses to publish one.
	#[test]
	fn a_cross_kind_duplicate_id_is_refused() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();

		for buffered in [false, true] {
			let reservation = buffered.then(|| catalog.reserve());
			let before = catalog.snapshot();
			let result = catalog.mutate(
				|catalog| {
					catalog.video.renditions.insert(
						"main".to_string(),
						hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8),
					);
					catalog.audio.renditions.insert(
						"main".to_string(),
						hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
					);
				},
				catalog.next_timestamp(),
			);
			assert!(matches!(
				result,
				Err(crate::Error::Hang(hang::Error::DuplicateRendition(id))) if id == "main"
			));
			assert!(
				catalog.tracks().hang_track.largest().is_none(),
				"the refused catalog reached the wire"
			);
			assert_eq!(catalog.snapshot(), before);
			drop(reservation);
		}
	}

	/// A refused edit stages nothing, so the corrected one may take the same timestamp.
	#[test]
	fn a_refused_buffered_edit_keeps_no_timestamp() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let _reservation = catalog.reserve();
		let duplicate = |catalog: &mut Catalog| {
			catalog.video.renditions.insert("main".to_string(), vp8());
			catalog.audio.renditions.insert("main".to_string(), opus_config());
		};
		assert!(catalog.mutate(duplicate, ms(1_000)).is_err());
		let corrected = |catalog: &mut Catalog| drop(catalog.video.renditions.insert("main".to_string(), vp8()));
		catalog.mutate(corrected, ms(1_000)).unwrap();
	}

	#[test]
	fn commit_publishes_once() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();

		let mut guard = catalog.modify(catalog.next_timestamp()).unwrap();
		guard
			.audio
			.renditions
			.insert("audio0".to_string(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
		guard.commit().unwrap();

		// The drop that follows `commit` must not publish a second snapshot.
		catalog.finish().unwrap();
		assert_eq!(sent(&catalog), Some(0));
	}

	/// The newest group start on the hang and MSF catalog tracks, in their timescale.
	fn starts(catalog: &Producer) -> [Option<u64>; 2] {
		let outputs = catalog.tracks();
		[&outputs.hang_track, &outputs.msf_track].map(|track| track.largest().map(|largest| largest.group))
	}

	/// `ms` in the catalog tracks' timescale.
	fn start(catalog: &Producer, ms: u64) -> u64 {
		let at = moq_net::Timestamp::from_millis(ms).unwrap();
		catalog.tracks().hang_track.info().rescale(at).unwrap().value()
	}

	fn ms(ms: u64) -> moq_net::Timestamp {
		moq_net::Timestamp::from_millis(ms).unwrap()
	}

	/// Publish an Opus rendition `name` stamped at `at`.
	fn opus(catalog: &mut Producer, name: &str, at: moq_net::Timestamp) -> crate::Result<()> {
		let mut guard = catalog.modify(at)?;
		guard
			.audio
			.renditions
			.insert(name.to_string(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
		guard.commit()
	}

	/// The audio renditions the catalog holds, by name.
	fn audio(catalog: &Producer) -> Vec<String> {
		catalog.snapshot().audio.renditions.into_keys().collect()
	}

	/// A container this build only decodes is refused before its rendition is advertised, and the
	/// name stays free for a container it can write.
	#[test]
	fn a_decode_only_container_publishes_no_rendition() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let mut config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		config.container = Container::Cts;
		let info = catalog.track_info(hang::catalog::PRIORITY.audio);

		let net = broadcast.create_track("audio0", info.clone()).unwrap();
		let wire = crate::catalog::hang::Wire::try_from(&config).unwrap();
		let err = catalog.audio(net, wire, config.clone()).err();
		assert!(
			matches!(
				err,
				Some(crate::Error::Moq(moq_net::Error::Stream(
					moq_net::StreamError::NotSupported
				)))
			),
			"{err:?}"
		);
		assert!(audio(&catalog).is_empty());

		config.container = Container::Raw;
		let net = broadcast.create_track("audio0", info).unwrap();
		let wire = crate::catalog::hang::Wire::try_from(&config).unwrap();
		let _audio = catalog.audio(net, wire, config).unwrap();
		assert_eq!(audio(&catalog), ["audio0"]);
	}

	#[tokio::test(start_paused = true)]
	async fn a_timestamp_stamps_both_tracks() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();

		// Ahead of the clock, as a frame a pipeline composes early.
		opus(&mut catalog, "a", ms(60_000)).unwrap();
		let at = start(&catalog, 60_000);
		assert_eq!(starts(&catalog), [Some(at); 2]);

		// The next timestamp lands after it, though the clock reads earlier.
		let next = catalog.next_timestamp();
		opus(&mut catalog, "b", next).unwrap();
		assert_eq!(starts(&catalog), [Some(at + 1); 2]);

		opus(&mut catalog, "c", ms(90_000)).unwrap();
		assert_eq!(starts(&catalog), [Some(start(&catalog, 90_000)); 2]);
	}

	#[tokio::test(start_paused = true)]
	async fn a_timestamp_that_does_not_advance_is_refused_before_any_edit() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();

		opus(&mut catalog, "a", ms(60_000)).unwrap();
		let published = starts(&catalog);
		for at in [60_000, 59_000] {
			let result = opus(&mut catalog, &format!("b{at}"), ms(at));
			assert!(
				matches!(result, Err(crate::Error::TimestampRewind(_))),
				"{at}: {result:?}"
			);
			assert_eq!(starts(&catalog), published, "a refused catalog reached the wire");
		}
		// The refusal leaves the tracks open: the next change goes out at its own timestamp, without
		// the refused ones.
		opus(&mut catalog, "c", ms(61_000)).unwrap();
		assert_eq!(starts(&catalog), [Some(start(&catalog, 61_000)); 2]);
		assert_eq!(audio(&catalog), ["a", "c"]);
	}

	#[tokio::test(start_paused = true)]
	async fn a_buffered_timestamp_stamps_the_initial_publish() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();

		let reserved = catalog.reserve();
		opus(&mut catalog, "a", ms(60_000)).unwrap();
		assert_eq!(starts(&catalog), [None; 2], "published before the reservation resolved");
		// A staged stamp is the floor for the next, which the next timestamp passes.
		let result = opus(&mut catalog, "b", ms(59_000));
		assert!(matches!(result, Err(crate::Error::TimestampRewind(_))), "{result:?}");
		let next = catalog.next_timestamp();
		opus(&mut catalog, "c", next).unwrap();
		drop(reserved);
		assert_eq!(starts(&catalog), [Some(start(&catalog, 60_000) + 1); 2]);
		assert_eq!(audio(&catalog), ["a", "c"]);
	}

	/// An importer's first frame re-bases the clock after a change was staged: the staged stamp moves
	/// with it, so the initial publish lands at the same moment on the clock the media runs on.
	#[tokio::test(start_paused = true)]
	async fn a_staged_timestamp_moves_with_the_clock_an_importer_anchors() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();

		let timebase = catalog.timebase();
		let reserved = catalog.reserve();
		// Staged on the fresh clock, which reads ten seconds.
		let staged = catalog.next_timestamp();
		opus(&mut catalog, "a", staged).unwrap();

		// The first frame, at PTS 1.4s, places the clock so it reads 1.4s now.
		timebase.anchor(ms(1_400)).unwrap();
		drop(reserved);
		assert_eq!(starts(&catalog), [Some(start(&catalog, 1_400)); 2]);
	}

	/// A change staged before a zero-based input's first frame lands at PTS zero, the earliest moment
	/// the clock placed at that frame can name, rather than failing the import.
	#[tokio::test(start_paused = true)]
	async fn a_timestamp_staged_before_a_zero_based_first_frame_lands_at_zero() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();

		let timebase = catalog.timebase();
		let reserved = catalog.reserve();
		let staged = catalog.next_timestamp();
		opus(&mut catalog, "a", staged).unwrap();

		// The input takes a while to deliver its first frame, at PTS zero.
		tokio::time::advance(std::time::Duration::from_secs(2)).await;
		timebase.anchor(ms(0)).unwrap();
		drop(reserved);
		assert_eq!(starts(&catalog), [Some(0); 2]);
	}

	/// The anchor may come from a thread outside the runtime the producer was made in: the stamp still
	/// moves by the clocks' own readings, not that thread's.
	#[tokio::test(start_paused = true)]
	async fn a_staged_timestamp_moves_with_an_anchor_from_another_thread() {
		// The runtime's time runs a minute ahead of the host's, more than the fresh clock reads.
		tokio::time::advance(std::time::Duration::from_secs(60)).await;
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();

		let timebase = catalog.timebase();
		let reserved = catalog.reserve();
		let staged = catalog.next_timestamp();
		opus(&mut catalog, "a", staged).unwrap();

		std::thread::spawn(move || timebase.anchor(ms(1_400)).map(drop))
			.join()
			.unwrap()
			.unwrap();
		drop(reserved);
		assert_eq!(starts(&catalog), [Some(start(&catalog, 1_400)); 2]);
	}

	#[tokio::test(start_paused = true)]
	async fn a_staged_timestamp_stamps_the_internal_edit_opening_the_gate() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();

		// A disabled rendition lists no track, so the gate stays shut past the reservation.
		drop(catalog.reserve());
		let mut guard = catalog.modify(ms(60_000)).unwrap();
		let mut disabled = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		disabled.enabled = false;
		guard.audio.renditions.insert("a".to_string(), disabled);
		guard.commit().unwrap();
		assert_eq!(
			starts(&catalog),
			[None; 2],
			"published before the catalog listed a track"
		);

		// An edit no caller times, such as a rendition's config, that lists one goes out at the
		// staged stamp.
		let mut guard = catalog.edit().unwrap();
		guard
			.audio
			.renditions
			.insert("b".to_string(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
		guard.commit().unwrap();
		assert_eq!(starts(&catalog), [Some(start(&catalog, 60_000)); 2]);
	}

	/// A video rendition `video0` on `catalog`, with a keyframe group at each of `starts` (ms).
	fn video0(
		broadcast: &mut moq_net::broadcast::Producer,
		catalog: &Producer,
		starts: &[u64],
	) -> crate::container::Producer<crate::catalog::hang::Wire, VideoConfig> {
		let net = broadcast
			.create_track("video0", catalog.track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let mut video = catalog
			.video(
				net,
				crate::catalog::hang::Wire::legacy(crate::container::Kind::Video),
				VideoConfig::new(hang::catalog::VideoCodec::VP8),
			)
			.unwrap();
		for start in starts {
			video
				.write(crate::container::Frame {
					timestamp: moq_net::Timestamp::from_millis(*start).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::from_static(b"keyframe"),
					keyframe: true,
				})
				.unwrap();
		}
		video
	}

	/// `sent` reads one track's counters as `stats` reports them, and enrolls no unknown key.
	#[tokio::test(start_paused = true)]
	async fn sent_reads_one_tracks_stats() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let _video = video0(&mut broadcast, &catalog, &[0, 2_000]);

		let sent = catalog.sent("video0").unwrap();
		assert_eq!((sent.frames, sent.bytes), (2, 2 * b"keyframe".len() as u64));
		assert_eq!(Some(sent), catalog.stats().remove("video0"));
		assert_eq!(catalog.sent("audio0"), None);
		assert!(!catalog.stats().contains_key("audio0"));
	}

	/// A hinted track declares its hint, not what it measured, once a window has closed.
	#[test]
	fn a_hint_declares_the_join_interval() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let net = broadcast
			.create_track("video0", catalog.track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let mut video = catalog
			.reserve()
			.with_interval(std::time::Duration::from_secs(4))
			.video(
				net,
				crate::catalog::hang::Wire::legacy(crate::container::Kind::Video),
				VideoConfig::new(hang::catalog::VideoCodec::VP8),
			)
			.unwrap();
		for start in [0, 1_000, 2_000] {
			assert_eq!(
				catalog.snapshot().sync.interval,
				None,
				"nothing has measured a window yet"
			);
			video
				.write(crate::container::Frame {
					timestamp: moq_net::Timestamp::from_millis(start).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::from_static(b"keyframe"),
					keyframe: true,
				})
				.unwrap();
		}
		assert_eq!(
			catalog.snapshot().sync.interval,
			Some(std::time::Duration::from_secs(4))
		);
	}

	/// A media track reserved under `catalog` with `interval` as its hint: video0 or audio0.
	fn hinted<R: super::super::RenditionConfig<()>>(
		broadcast: &mut moq_net::broadcast::Producer,
		catalog: &Producer,
		interval: Option<std::time::Duration>,
		config: R,
	) -> crate::container::Producer<crate::catalog::hang::Wire, R> {
		let video = std::any::TypeId::of::<R>() == std::any::TypeId::of::<VideoConfig>();
		let (name, priority, kind) = match video {
			true => ("video0", hang::catalog::PRIORITY.video, crate::container::Kind::Video),
			false => ("audio0", hang::catalog::PRIORITY.audio, crate::container::Kind::Audio),
		};
		let net = broadcast.create_track(name, catalog.track_info(priority)).unwrap();
		catalog
			.reserve()
			.with_interval(interval)
			.track(net, crate::catalog::hang::Wire::legacy(kind), config)
			.unwrap()
	}

	fn opus_config() -> AudioConfig {
		AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2)
	}

	fn vp8() -> VideoConfig {
		VideoConfig::new(hang::catalog::VideoCodec::VP8)
	}

	/// Write `secs` of media to both tracks: audio a group every 20ms, video a group every 2s, with
	/// frame sizes and spacing varying as a live encoder's do.
	fn play<A: crate::container::Container, V: crate::container::Container>(
		audio: &mut crate::container::Producer<A, AudioConfig>,
		video: &mut crate::container::Producer<V, VideoConfig>,
		secs: u64,
	) where
		crate::Error: From<A::Error> + From<V::Error>,
	{
		let frame = |ms: u64, size: usize, keyframe| crate::container::Frame {
			timestamp: moq_net::Timestamp::from_millis(ms).unwrap(),
			decode: None,
			duration: None,
			payload: Bytes::from(vec![0u8; size]),
			keyframe,
		};
		for tick in 0..secs * 50 {
			let ms = tick * 20;
			audio.write(frame(ms, 100 + (tick as usize % 7) * 40, true)).unwrap();
			// A stalled encoder now and then: a frame late and twice as large.
			if tick % 2 == 0 && tick % 37 != 1 {
				video
					.write(frame(ms, 2_000 + (tick as usize % 11) * 900, tick % 100 == 0))
					.unwrap();
			}
		}
	}

	/// Hinted audio and video reserved together declare the larger hint in the very first catalog,
	/// and media written afterwards, however its rate and spacing vary, republishes nothing.
	#[test]
	fn a_batched_hinted_set_declares_in_the_first_catalog() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let gate = catalog.reserve();
		let mut audio = hinted(
			&mut broadcast,
			&catalog,
			Some(std::time::Duration::from_millis(100)),
			opus_config(),
		);
		let mut video = hinted(&mut broadcast, &catalog, Some(std::time::Duration::from_secs(2)), vp8());
		assert_eq!(sent(&catalog), None, "the gate holds the catalog");
		drop(gate);

		assert_eq!(sent(&catalog), Some(0));
		let first = wire(&catalog);
		assert_eq!(first.sync.interval, Some(std::time::Duration::from_secs(2)));
		play(&mut audio, &mut video, 5);
		assert_eq!(sent(&catalog), Some(0), "writes republished the catalog");
		assert_eq!(msf_sent(&catalog), Some(0), "writes republished MSF");
		assert_eq!(wire(&catalog), first);
		let video = &first.video.renditions["video0"];
		let audio = &first.audio.renditions["audio0"];
		assert_eq!(
			(video.bitrate, video.framerate, video.jitter, video.delay),
			(None, None, None, None)
		);
		assert_eq!((audio.bitrate, audio.jitter, audio.delay), (None, None, None));
	}

	/// Tracks added one at a time open the gate on the first alone, so its short hint must not lock
	/// the interval ahead of a longer one added next: it waits for a window as before.
	#[test]
	fn sequential_reservations_do_not_lock_the_first_hint() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let mut audio = hinted(
			&mut broadcast,
			&catalog,
			Some(std::time::Duration::from_millis(100)),
			opus_config(),
		);
		assert_eq!(sent(&catalog), Some(0), "the audio alone opened the gate");
		let mut video = hinted(&mut broadcast, &catalog, Some(std::time::Duration::from_secs(2)), vp8());
		assert_eq!(
			catalog.snapshot().sync.interval,
			None,
			"nothing has measured a window yet"
		);

		play(&mut audio, &mut video, 3);
		assert_eq!(
			catalog.snapshot().sync.interval,
			Some(std::time::Duration::from_secs(2)),
			"not the audio's 100ms"
		);
	}

	/// A short track that writes a whole window while a longer one is still reserved declares
	/// nothing: the gate opening declares the largest of the batch.
	#[test]
	fn a_window_written_behind_the_gate_waits_for_the_batch() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let gate = catalog.reserve();
		let mut audio = hinted(
			&mut broadcast,
			&catalog,
			Some(std::time::Duration::from_millis(100)),
			opus_config(),
		);
		for tick in 0..100 {
			audio
				.write(crate::container::Frame {
					timestamp: moq_net::Timestamp::from_millis(tick * 20).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::from_static(b"opus"),
					keyframe: true,
				})
				.unwrap();
		}
		assert_eq!(catalog.declared_interval(), None, "the gate holds the declaration");
		let _video = hinted(&mut broadcast, &catalog, Some(std::time::Duration::from_secs(2)), vp8());
		drop(gate);

		assert_eq!(sent(&catalog), Some(0));
		assert_eq!(wire(&catalog).sync.interval, Some(std::time::Duration::from_secs(2)));
	}

	/// An initial publish refused at the gate opening forgets the interval it declared, so the
	/// corrected publish declares it again.
	#[test]
	fn a_refused_opening_declares_again() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let reservation = catalog.reserve();
		let _audio = catalog.join(Some(std::time::Duration::from_millis(100)));
		let _video = catalog.join(Some(std::time::Duration::from_secs(2)));
		drop(reservation);
		assert_eq!(sent(&catalog), None, "nothing staged, so the gate stays closed");

		let result = catalog.mutate(
			|catalog| {
				catalog.video.renditions.insert("main".to_string(), vp8());
				catalog.audio.renditions.insert("main".to_string(), opus_config());
			},
			catalog.next_timestamp(),
		);
		assert!(result.is_err(), "a cross-kind duplicate ID is refused");
		assert_eq!(catalog.snapshot().sync.interval, None);
		assert_eq!(catalog.declared_interval(), None, "the refused opening still declared");

		catalog
			.mutate(
				|catalog| {
					catalog.video.renditions.insert("video".to_string(), vp8());
					catalog.audio.renditions.insert("audio".to_string(), opus_config());
				},
				catalog.next_timestamp(),
			)
			.unwrap();
		assert_eq!(sent(&catalog), Some(0));
		assert_eq!(wire(&catalog).sync.interval, Some(std::time::Duration::from_secs(2)));
		assert_eq!(catalog.declared_interval(), Some(std::time::Duration::from_secs(2)));
	}

	/// A lone hinted track behind an explicit outer reservation is the publisher's whole set, so
	/// its hint goes out in the first catalog.
	#[test]
	fn a_lone_hinted_track_behind_an_outer_reservation_declares_at_once() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let gate = catalog.reserve();
		let _video = hinted(&mut broadcast, &catalog, Some(std::time::Duration::from_secs(2)), vp8());
		assert_eq!(sent(&catalog), None, "the gate holds the catalog");
		drop(gate);
		assert_eq!(sent(&catalog), Some(0));
		assert_eq!(wire(&catalog).sync.interval, Some(std::time::Duration::from_secs(2)));
	}

	/// An outer reservation released before anything reserved under it bounds no batch: the
	/// lone track reserved after it may be the first of several.
	#[test]
	fn an_empty_outer_reservation_bounds_nothing() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		drop(catalog.reserve());
		let _video = hinted(&mut broadcast, &catalog, Some(std::time::Duration::from_secs(2)), vp8());
		assert_eq!(sent(&catalog), Some(0));
		assert_eq!(wire(&catalog).sync.interval, None, "waits for a window");
	}

	/// Clones of an outer reservation released before any track joined bound nothing either, even
	/// one released while another was still live: sequential 100 ms audio then 2 s video still wait
	/// for a window rather than locking the audio's hint.
	#[test]
	fn released_clones_of_an_empty_reservation_bound_nothing() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let gate = catalog.reserve();
		drop(gate.clone());
		drop(gate);
		let mut audio = hinted(
			&mut broadcast,
			&catalog,
			Some(std::time::Duration::from_millis(100)),
			opus_config(),
		);
		assert_eq!(sent(&catalog), Some(0), "the audio alone opened the gate");
		assert_eq!(
			wire(&catalog).sync.interval,
			None,
			"the audio may be the first of several"
		);
		let mut video = hinted(&mut broadcast, &catalog, Some(std::time::Duration::from_secs(2)), vp8());
		play(&mut audio, &mut video, 3);
		assert_eq!(
			catalog.snapshot().sync.interval,
			Some(std::time::Duration::from_secs(2)),
			"not the audio's 100ms"
		);
	}

	/// A batch with an unhinted track probes it before declaring, then declares the largest.
	#[test]
	fn a_batch_with_an_unhinted_track_probes_it_first() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let gate = catalog.reserve();
		let mut audio = hinted(
			&mut broadcast,
			&catalog,
			Some(std::time::Duration::from_millis(100)),
			opus_config(),
		);
		let mut video = hinted(&mut broadcast, &catalog, None, vp8());
		drop(gate);
		assert_eq!(wire(&catalog).sync.interval, None, "the video has not been probed");

		play(&mut audio, &mut video, 5);
		assert_eq!(
			catalog.snapshot().sync.interval,
			Some(std::time::Duration::from_secs(2))
		);
		assert_eq!(sent(&catalog), Some(1), "one republish, for the interval");
	}

	/// Without a hint, the interval is measured over a second or a group, whichever is longer,
	/// then declared and never changed.
	#[tokio::test(start_paused = true)]
	async fn an_unhinted_track_declares_its_measured_interval() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let mut video = video0(&mut broadcast, &catalog, &[0, 2_000]);
		assert_eq!(catalog.snapshot().sync.interval, None, "still measuring");

		for start in [4_000, 9_000, 10_000] {
			video
				.write(crate::container::Frame {
					timestamp: moq_net::Timestamp::from_millis(start).unwrap(),
					decode: None,
					duration: None,
					payload: Bytes::from_static(b"keyframe"),
					keyframe: true,
				})
				.unwrap();
		}
		// The second group closed the window at two seconds; the five-second group after it overruns.
		assert_eq!(
			catalog.snapshot().sync.interval,
			Some(std::time::Duration::from_secs(2))
		);
		assert_eq!(catalog.declared_interval(), Some(std::time::Duration::from_secs(2)));
	}

	/// A track that finishes before its first window closes declares what it saw, so a short
	/// publication is still HLS-renderable.
	#[test]
	fn a_short_track_declares_its_interval_when_it_finishes() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let video = video0(&mut broadcast, &catalog, &[0, 500]);
		assert_eq!(catalog.snapshot().sync.interval, None, "still measuring");
		let _finished = video.finish().unwrap();
		assert_eq!(
			catalog.snapshot().sync.interval,
			Some(std::time::Duration::from_millis(500))
		);
	}

	/// A text track groups only when it has something to say, so it never holds the interval back.
	#[test]
	fn a_text_track_does_not_join_the_interval() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let net = broadcast
			.create_track("text0", catalog.track_info(hang::catalog::PRIORITY.text))
			.unwrap();
		let _text = catalog
			.text(
				net,
				crate::catalog::hang::Wire::legacy(crate::container::Kind::Data),
				hang::catalog::TextConfig::new(hang::catalog::TextFormat::Vtt),
			)
			.unwrap();
		let _video = video0(&mut broadcast, &catalog, &[0, 2_000, 4_000]);
		assert_eq!(
			catalog.snapshot().sync.interval,
			Some(std::time::Duration::from_secs(2))
		);
	}

	#[kio::test]
	async fn text_identity_edits_are_refused_without_changing_the_catalog() {
		use hang::catalog::{Container, TextConfig, TextFormat};

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let track = broadcast
			.create_track("captions", catalog.track_info(hang::catalog::PRIORITY.text))
			.unwrap();
		let original = TextConfig::new(TextFormat::Vtt);
		let mut text = catalog
			.text(
				track,
				crate::catalog::hang::Wire::legacy(crate::container::Kind::Data),
				original.clone(),
			)
			.unwrap();

		let format = TextConfig::new(TextFormat::Utf8);
		let mut container = original.clone();
		container.container = Container::Loc;
		for changed in [format, container] {
			assert!(text.set(changed.clone()).is_err(), "accepted {changed:?}");
			assert_eq!(catalog.snapshot().text.renditions["captions"], original);
		}

		let mut metadata = original;
		metadata.label = Some("English".to_string());
		text.set(metadata.clone()).unwrap();
		assert_eq!(catalog.snapshot().text.renditions["captions"], metadata);
	}

	/// A publisher that declares `sync.interval` itself keeps it.
	#[test]
	fn a_seeded_interval_stands() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut seeded = Catalog::<()>::default();
		seeded.sync.interval = Some(std::time::Duration::from_secs(6));
		let catalog = Producer::new(&mut broadcast, Config::default().with_catalog(seeded)).unwrap();
		let _video = video0(&mut broadcast, &catalog, &[0, 2_000, 4_000]);
		assert_eq!(
			catalog.snapshot().sync.interval,
			Some(std::time::Duration::from_secs(6))
		);
	}

	#[test]
	fn clock_is_advertised_under_media() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::<()>::new(&mut broadcast, Config::default()).unwrap();

		let snapshot = catalog.snapshot();
		assert_eq!(snapshot.sync.clock, catalog.clock().wall());
	}

	#[test]
	fn sibling_broadcasts_share_a_clock_and_capture_time() {
		let _clock = crate::clock::mock();
		use std::time::Duration;

		let captured = kio::clock::now();
		let wall = moq_net::clock::EPOCH + Duration::from_millis(60_000);
		let clock = crate::Clock::at(captured, wall).unwrap();
		let (origin, _driver) = moq_net::origin::Producer::new(Default::default());
		let front = origin
			.route("robot/front.hang", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let rear = origin
			.route("robot/rear.hang", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let catalogs = [
			Producer::new(
				&mut front.broadcast().clone(),
				Config::default().with_clock(clock.clone()),
			)
			.unwrap(),
			Producer::new(
				&mut rear.broadcast().clone(),
				Config::default().with_clock(clock.clone()),
			)
			.unwrap(),
		];
		let mut broadcasts = [front, rear];
		for (catalog, broadcast) in catalogs.iter().zip(&mut broadcasts) {
			assert_eq!(catalog.snapshot().sync.clock, clock.wall());
			let timestamp = catalog.clock().capture(captured).unwrap();
			let track = broadcast
				.broadcast()
				.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
				.unwrap();
			let mut video = catalog
				.video(
					track,
					crate::catalog::hang::Wire::legacy(crate::container::Kind::Video),
					VideoConfig::new(hang::catalog::VideoCodec::VP8),
				)
				.unwrap();
			let mut consumer = video.consume();
			video
				.write(crate::container::Frame {
					timestamp,
					decode: None,
					duration: None,
					payload: Bytes::from_static(b"keyframe"),
					keyframe: true,
				})
				.unwrap();
			let waiter = kio::Waiter::noop();
			let Poll::Ready(Ok(Some(mut group))) = consumer.poll_recv_group(&waiter) else {
				panic!("captured group is published");
			};
			let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
				panic!("captured frame is published");
			};
			let timestamp = frame.timestamp;
			assert_eq!(catalog.clock().wall_clock(timestamp).unwrap(), wall);
			assert_eq!(
				catalog.snapshot().sync.clock.unwrap().wall_clock(timestamp).unwrap(),
				wall
			);
		}
	}

	/// A broadcast built under one clock and written from others, a paused runtime a minute behind
	/// it and a plain thread on the host's, stamps every track on the clock it was built under, so
	/// none of them goes back: media and both catalogs.
	#[test]
	fn a_broadcast_written_from_two_clock_contexts_never_rewinds() {
		use hang::catalog::{JsonConfig, Mode};
		use std::time::Duration;

		let paused = || {
			tokio::runtime::Builder::new_current_thread()
				.enable_time()
				.start_paused(true)
				.build()
				.unwrap()
		};
		let (home, away) = (paused(), paused());
		let mut broadcast = moq_net::broadcast::Info::default().produce();
		let (mut catalog, mut video, readers) = home.block_on(async {
			tokio::time::advance(Duration::from_secs(60)).await;
			let catalog = Producer::new(
				&mut broadcast,
				Config::default().with_max_age(Duration::from_secs(3600)),
			)
			.unwrap();
			let video = video0(&mut broadcast, &catalog, &[]);
			let consumer = broadcast.consume();
			let mut readers = Vec::new();
			for name in [hang::Catalog::DEFAULT_NAME, moq_msf::DEFAULT_NAME, "video0"] {
				let all = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
				let track = consumer.track(name).unwrap().subscribe(all).await.unwrap();
				readers.push((name, track.ordered()));
			}
			(catalog, video, readers)
		});

		// One keyframe group, and one catalog change, so one hang catalog group.
		let write = |catalog: &mut Producer, video: &mut crate::container::Producer<_, VideoConfig>, n: u64| {
			let timestamp = catalog.timestamp(None).unwrap();
			video
				.write(crate::container::Frame {
					timestamp,
					decode: None,
					duration: None,
					payload: Bytes::from_static(b"keyframe"),
					keyframe: true,
				})
				.unwrap();
			catalog
				.mutate(
					|catalog| {
						catalog
							.json
							.tracks
							.insert(format!("json{n}"), JsonConfig::new(Mode::Snapshot));
					},
					catalog.next_timestamp(),
				)
				.unwrap();
		};
		for n in 0..4 {
			// Only the clock the broadcast was built under moves it.
			home.block_on(tokio::time::advance(Duration::from_secs(4)));
			match n % 2 {
				0 => away.block_on(async { write(&mut catalog, &mut video, n) }),
				_ => std::thread::scope(|scope| {
					scope.spawn(|| write(&mut catalog, &mut video, n));
				}),
			}
		}
		away.block_on(async {
			let _finished = video.finish().unwrap();
			catalog.finish().unwrap();
		});

		home.block_on(async {
			for (name, mut track) in readers {
				let (mut stamps, mut starts) = (Vec::new(), Vec::<u128>::new());
				while let Some(mut group) = track.next_group().await.unwrap() {
					let first = stamps.len();
					while let Some(frame) = group.read_frame().await.unwrap() {
						stamps.push(frame.timestamp.as_micros().unwrap());
					}
					starts.extend(stamps.get(first).copied());
				}
				assert!(stamps.is_sorted(), "{name} went back: {stamps:?}");
				// The clock read ten seconds when built, and only `home` advanced it, to 26.
				let timeline = 10_000_000..=26_000_000;
				assert!(
					stamps.iter().all(|stamp| timeline.contains(stamp)),
					"{name}: {stamps:?}"
				);
				if name == "video0" {
					assert_eq!(starts, [14, 18, 22, 26].map(|secs| secs * 1_000_000), "{name}");
				}
			}
		});
	}

	/// How far `pts` lands from `clock`'s reading now, which is zero for a frame live on arrival.
	fn lateness(clock: &crate::Clock, pts: moq_net::Timestamp) -> std::time::Duration {
		let now = clock.now().as_micros().unwrap();
		std::time::Duration::from_micros(now.abs_diff(pts.as_micros().unwrap()) as u64)
	}

	/// A `with_clock` catalog is fixed from the start: even the first importer shifts onto it,
	/// landing at the clock's reading on arrival, and the advertised mapping never moves.
	#[kio::test]
	async fn with_clock_shifts_the_first_importer() {
		use std::time::Duration;

		kio::clock::sleep(Duration::from_secs(5)).await;
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let wall = moq_net::clock::EPOCH + Duration::from_millis(60_000);
		let start = kio::clock::now().saturating_sub(Duration::from_secs(5));
		let config = Config::default().with_clock(crate::Clock::at(start, wall).expect("a representable wall"));
		let catalog = Producer::new(&mut broadcast, config).unwrap();

		let advertised = Some(moq_net::Timestamp::from_micros(60_000_000).unwrap());
		assert_eq!(catalog.snapshot().sync.clock.map(|clock| clock.wall()), advertised);

		// The stream starts an hour in; the clock reads five seconds.
		let first = moq_net::Timestamp::from_micros(3_600_000_000).unwrap();
		let shifted = catalog.timebase().shift(first).unwrap();
		assert!(
			lateness(&catalog.clock(), shifted) < Duration::from_secs(1),
			"{shifted:?}"
		);
		assert_eq!(catalog.snapshot().sync.clock.map(|clock| clock.wall()), advertised);
	}

	/// The first timebase to anchor on a clock nothing fixed places it, keeping its timestamps
	/// verbatim; its clones share that, while another timebase offsets onto the placed clock.
	#[test]
	fn the_first_input_places_the_clock() {
		let _clock = crate::clock::mock();
		use std::time::Duration;

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let timebase = catalog.timebase();

		let first = moq_net::Timestamp::from_micros(3_600_000_000).unwrap();
		assert_eq!(
			timebase.clone().shift(first).unwrap(),
			first,
			"the first timebase stays verbatim"
		);
		let clock = catalog.clock();
		assert_eq!(catalog.snapshot().sync.clock, clock.wall(), "the anchor is advertised");
		let actual = clock.wall_clock(first).unwrap();
		let now = kio::clock::wall();
		let drift = actual.max(now).saturating_duration_since(actual.min(now));
		assert!(drift < Duration::from_secs(1), "the first timestamp is live on arrival");

		// Its clones keep the offset, whatever they see first.
		let later = moq_net::Timestamp::from_micros(3_601_000_000).unwrap();
		assert_eq!(timebase.shift(later).unwrap(), later);

		// A separate timebase starting at zero lands at now, and the clock stays.
		let other = catalog
			.timebase()
			.shift(moq_net::Timestamp::from_micros(0).unwrap())
			.unwrap();
		assert!(lateness(&clock, other) < Duration::from_secs(1), "{other:?}");
		assert_eq!(
			catalog.clock().wall(),
			clock.wall(),
			"a second timebase never moves the clock"
		);
	}

	/// Taking the clock fixes it, so a copy handed to a capture never goes stale.
	#[test]
	fn taking_the_clock_fixes_it() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let clock = catalog.clock();

		let shifted = catalog
			.timebase()
			.shift(moq_net::Timestamp::from_micros(3_600_000_000).unwrap())
			.unwrap();
		assert_eq!(catalog.clock().wall(), clock.wall());
		assert!(
			lateness(&clock, shifted) < std::time::Duration::from_secs(1),
			"{shifted:?}"
		);
	}

	/// The first publish fixes the clock too: a snapshot on the wire is a mapping a reader may have
	/// copied. A stream at PTS zero would otherwise step it back ten seconds.
	#[test]
	fn the_first_publish_fixes_the_clock() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		catalog
			.mutate(
				|c| {
					c.audio
						.renditions
						.insert("audio0".to_string(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
				},
				catalog.next_timestamp(),
			)
			.unwrap();
		let published = catalog.snapshot().sync.clock;

		let shifted = catalog
			.timebase()
			.shift(moq_net::Timestamp::from_micros(0).unwrap())
			.unwrap();
		assert_eq!(catalog.snapshot().sync.clock, published);
		assert!(
			shifted.as_micros().unwrap() >= 10_000_000,
			"{shifted:?} lands at the clock's reading"
		);
	}

	/// A timebase that knows when its timestamps happened places them there, on a clock it places
	/// or one already fixed alike, so two importers of one stream publish identical timestamps.
	#[test]
	fn a_placed_input_lands_where_it_says() {
		let _clock = crate::clock::mock();
		use std::time::Duration;

		let wall = kio::clock::Wall::now() - Duration::from_secs(2);
		let pts = moq_net::Timestamp::from_micros(100_000_000).unwrap();
		let later = moq_net::Timestamp::from_micros(101_000_000).unwrap();

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let timebase = catalog.timebase();
		timebase.place(pts, wall).unwrap();
		assert_eq!(
			timebase.shift(later).unwrap(),
			later,
			"it placed the clock, so it stays verbatim"
		);
		let placed = catalog.clock();
		assert_eq!(placed.reading(wall).unwrap(), pts.as_micros().unwrap() as i128);

		// Placed again on the now fixed clock, the same mapping shifts by nothing.
		let again = catalog.timebase();
		again.place(pts, wall).unwrap();
		assert_eq!(again.shift(later).unwrap(), later);
		assert_eq!(catalog.clock().wall(), placed.wall());

		// A timebase that already anchored keeps its offset.
		assert!(matches!(
			timebase.place(pts, wall),
			Err(crate::Error::UnmappableTimestamp(_))
		));
	}

	/// A placement lists no track, so alone it publishes nothing: an importer placed before its
	/// input declares a track has no catalog to announce until it does, and that catalog carries
	/// the placed clock.
	#[test]
	fn a_placement_alone_publishes_nothing() {
		let _clock = crate::clock::mock();
		use std::time::Duration;

		let wall = kio::clock::Wall::now() - Duration::from_secs(2);
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		catalog.timebase().place(moq_net::Timestamp::ZERO, wall).unwrap();
		assert_eq!(sent(&catalog), None, "a clock alone reached the wire");

		catalog
			.mutate(
				|catalog| {
					catalog
						.audio
						.renditions
						.insert("audio0".to_string(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
				},
				catalog.next_timestamp(),
			)
			.unwrap();
		assert_eq!(sent(&catalog), Some(0));
		assert_eq!(catalog.clock().reading(wall).unwrap(), 0);
		assert_eq!(wire(&catalog).sync.clock, catalog.clock().wall());
	}

	/// Step the simulated host wall clock to a day past the moq epoch, returning a `sync.clock` an
	/// hour before it in `scale` units.
	fn an_hour_ago(scale: moq_net::Timescale) -> hang::catalog::Clock {
		use std::time::Duration;

		let now = Duration::from_secs(86_400);
		kio::clock::sim::step_wall(moq_net::clock::EPOCH + now);
		let zero = moq_net::Timestamp::from_secs(now.as_secs() - 3600).unwrap();
		hang::catalog::Clock::new(zero.convert(scale).unwrap()).unwrap()
	}

	/// A derivative writes its input's mapping through `modify()` without re-basing the capture clock.
	#[kio::test]
	async fn a_root_clock_written_before_the_clock_is_fixed_keeps_capture_clock() {
		let input = an_hour_ago(moq_net::Timescale::MICRO);
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		// The catalog edit remains on the producer's local capture timeline.
		let at = moq_net::Timestamp::from_secs(3_590).unwrap();
		catalog.mutate(|c| c.sync.clock = Some(input), at).unwrap();
		assert_eq!(starts(&catalog), [Some(start(&catalog, 3_590_000)); 2]);

		assert_eq!(catalog.snapshot().sync.clock, Some(input), "advertised unchanged");
		let clock = catalog.clock();
		assert_ne!(clock.wall(), Some(input));

		// The simulated host wall clock moves with time, as a real one does.
		kio::clock::sleep(std::time::Duration::from_secs(3)).await;
		assert_eq!(
			catalog.timestamp(None).unwrap(),
			moq_net::Timestamp::from_micros(13_000_000).unwrap()
		);

		// Re-applying the same mapping once fixed changes nothing.
		catalog
			.mutate(|c| c.sync.clock = Some(input), catalog.next_timestamp())
			.unwrap();
		assert_eq!(catalog.clock(), clock);
	}

	/// A seeded `sync.clock` is retained independently from the producer's capture clock.
	#[kio::test]
	async fn a_seeded_root_clock_is_informal_metadata() {
		use std::time::Duration;

		let input = an_hour_ago(moq_net::Timescale::MICRO);
		let mut seed = Catalog::<()>::default();
		seed.sync.clock = Some(input);
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default().with_catalog(seed.clone())).unwrap();
		assert_eq!(catalog.snapshot().sync.clock, Some(input));
		assert_ne!(catalog.clock().wall(), Some(input));

		// The same mapping from `with_clock` agrees in any units, without reading the host's wall
		// clock, which may be unset.
		let zero = moq_net::clock::EPOCH + Duration::from_micros(input.wall().as_micros().unwrap() as u64);
		let fixed = crate::Clock::at(kio::clock::now(), zero).unwrap();
		seed.sync.clock = Some(an_hour_ago(moq_net::Timescale::MILLI));
		kio::clock::sim::step_wall(kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(86_400));
		let config = Config::default().with_catalog(seed.clone()).with_clock(fixed.clone());
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, config).unwrap();
		assert_eq!(catalog.clock(), fixed);
		catalog
			.mutate(|c| c.sync.clock = seed.sync.clock, catalog.next_timestamp())
			.unwrap();
		assert_eq!(catalog.snapshot().sync.clock, seed.sync.clock);

		// A different metadata value is accepted before any catalog track exists.
		let other = crate::Clock::at(kio::clock::now(), zero + Duration::from_secs(1)).unwrap();
		let metadata = seed.sync.clock;
		let config = Config::default().with_catalog(seed).with_clock(other);
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, config).unwrap();
		assert_eq!(catalog.snapshot().sync.clock, metadata);
	}

	/// Catalog metadata keeps the source's original timescale and does not move the capture clock.
	#[kio::test]
	async fn a_millisecond_root_clock_converts() {
		let input = an_hour_ago(moq_net::Timescale::MILLI);
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		catalog
			.mutate(|c| c.sync.clock = Some(input), catalog.next_timestamp())
			.unwrap();
		assert_eq!(catalog.snapshot().sync.clock, Some(input));
		assert_ne!(catalog.clock().wall(), Some(input));

		// The millisecond spelling of the fixed mapping is no change.
		catalog
			.mutate(|c| c.sync.clock = Some(input), catalog.next_timestamp())
			.unwrap();
		assert_eq!(catalog.snapshot().sync.clock, Some(input));
	}

	/// Any structurally valid root `clock` is accepted as informal metadata, including an inexact
	/// timescale and a PTS zero ahead of the host.
	#[kio::test]
	async fn an_informal_root_clock_is_accepted() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let own = catalog.current_clock();
		let accepted = |catalog: &mut Producer, clock: Option<hang::catalog::Clock>| {
			catalog
				.mutate(|c| c.sync.clock = clock, catalog.next_timestamp())
				.unwrap();
			assert_eq!(catalog.snapshot().sync.clock, clock);
			assert_eq!(catalog.current_clock(), own);
		};

		// One 90 kHz tick is no whole microsecond.
		let inexact = an_hour_ago(moq_net::Timescale::MICRO)
			.wall()
			.convert(moq_net::Timescale::new(90_000).unwrap());
		let inexact = moq_net::Timestamp::new(inexact.unwrap().value() + 1, moq_net::Timescale::new(90_000).unwrap());
		accepted(&mut catalog, Some(hang::catalog::Clock::new(inexact.unwrap()).unwrap()));

		// PTS zero a minute after this host's now.
		let future = an_hour_ago(moq_net::Timescale::SECOND).wall().value() + 3660;
		let future = hang::catalog::Clock::new(moq_net::Timestamp::from_secs(future).unwrap()).unwrap();
		accepted(&mut catalog, Some(future));

		// A change once the clock is handed out, clearing it included.
		let taken = catalog.clock();
		accepted(&mut catalog, Some(an_hour_ago(moq_net::Timescale::MICRO)));
		accepted(&mut catalog, None);
		assert_eq!(catalog.clock(), taken);
	}

	/// A derivative of a source with no `sync.clock` clears the producer's host wall clock before
	/// anything fixes it, and advertises none, on the same timeline. Once fixed, a mapping is refused.
	#[kio::test]
	async fn a_cleared_root_clock_before_the_clock_is_fixed_advertises_none() {
		let _ = an_hour_ago(moq_net::Timescale::MICRO);
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		assert!(catalog.snapshot().sync.clock.is_some());
		let before = catalog.current_clock();

		catalog
			.mutate(|c| c.sync.clock = None, catalog.next_timestamp())
			.unwrap();
		assert_eq!(catalog.snapshot().sync.clock, None, "no wall is invented");
		let clock = catalog.clock();
		assert!(clock.wall().is_some());
		assert_eq!(clock, before, "the timeline is unchanged");

		// Clearing it again is no change; metadata can be restored without moving the clock.
		catalog
			.mutate(|c| c.sync.clock = None, catalog.next_timestamp())
			.unwrap();
		catalog
			.mutate(
				|c| c.sync.clock = Some(an_hour_ago(moq_net::Timescale::MICRO)),
				catalog.next_timestamp(),
			)
			.unwrap();
	}

	/// A host whose wall clock reads before 2020 (booted before NTP sync) publishes its media on the
	/// monotonic timeline with no root `clock`, rather than advertise a false one. Placing a source's
	/// wall time is refused, whether it would place the clock or offset onto it.
	#[kio::test]
	async fn an_unset_host_clock_publishes_without_a_wall() {
		use std::time::Duration;

		kio::clock::sim::step_wall(kio::clock::Wall::UNIX_EPOCH + Duration::from_secs(86_400));
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		assert_eq!(catalog.snapshot().sync.clock, None);

		let wall = moq_net::clock::EPOCH;
		let pts = moq_net::Timestamp::from_micros(1_000_000).unwrap();
		assert!(matches!(
			catalog.timebase().place(pts, wall),
			Err(crate::Error::UnmappableTimestamp(_))
		));

		let net = broadcast
			.create_track("video0", catalog.track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let mut video = catalog
			.video(
				net,
				crate::catalog::hang::Wire::legacy(crate::container::Kind::Video),
				VideoConfig::new(hang::catalog::VideoCodec::VP8),
			)
			.unwrap();
		let mut subscriber = video.consume();
		let timestamp = catalog.timestamp(None).unwrap();
		video
			.write(crate::container::Frame {
				timestamp,
				decode: None,
				duration: None,
				payload: Bytes::from_static(b"keyframe"),
				keyframe: true,
			})
			.unwrap();

		let snapshot = catalog.snapshot();
		assert!(snapshot.video.renditions.contains_key("video0"));
		assert_eq!(snapshot.sync.clock, None, "publishing never invents a wall");
		let waiter = kio::Waiter::noop();
		let Poll::Ready(Ok(Some(mut group))) = subscriber.poll_recv_group(&waiter) else {
			panic!("the frame's group is published");
		};
		let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
			panic!("the frame is published");
		};
		assert_eq!(frame.timestamp, timestamp);

		// The catalog clock is fixed now, and has no wall to offset a placement onto.
		assert!(matches!(
			catalog.timebase().place(pts, wall),
			Err(crate::Error::UnmappableTimestamp(_))
		));
	}

	fn h264_config() -> VideoConfig {
		let mut config = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0x00,
			level: 0x1f,
			in_band: true,
		});
		config.container = Container::Legacy;
		config
	}

	// A reserved audio rendition that resolves before a reserved video rendition must not publish an
	// audio-only catalog; the first snapshot a consumer sees carries the complete track set. This is
	// the moq-dev/moq#1979 convergence race.
	#[test]
	fn reservation_gates_until_all_renditions_resolve() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let mut consumer: Consumer = Consumer::new(catalog.tracks().hang_track.consume());
		let waiter = kio::Waiter::noop();

		let reserved = catalog.reserve();
		let mut audio = reserved.init::<AudioConfig>("audio0").unwrap();
		let mut video = reserved.init::<VideoConfig>("video0").unwrap();
		drop(reserved); // done reserving; both renditions still outstanding

		// Audio resolves first: withheld, because video is still outstanding.
		audio.set(AudioConfig::new(AudioCodec::Opus, 48_000, 2)).unwrap();
		assert!(
			matches!(consumer.poll_next(&waiter), Poll::Pending),
			"an audio-only catalog must not publish while video is unresolved"
		);

		// Video resolves: the complete catalog publishes now, in one snapshot.
		video.set(h264_config()).unwrap();
		let snapshot = match consumer.poll_next(&waiter) {
			Poll::Ready(Ok(Some(c))) => c.value,
			other => panic!("expected the complete catalog, got {other:?}"),
		};
		assert!(snapshot.audio.renditions.contains_key("audio0"));
		assert!(snapshot.video.renditions.contains_key("video0"));
		assert!(
			matches!(consumer.poll_next(&waiter), Poll::Pending),
			"only the one complete snapshot should be published"
		);
	}

	#[test]
	fn live_rendition_owns_its_name_without_gating_the_catalog() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let mut consumer: Consumer = Consumer::new(catalog.tracks().hang_track.consume());
		let waiter = kio::Waiter::noop();

		let _unresolved = catalog.rendition::<VideoConfig>("video0").unwrap();
		assert!(
			catalog.rendition::<VideoConfig>("video0").is_err(),
			"the unresolved live rendition owns its name"
		);
		let mut audio = catalog.rendition::<AudioConfig>("audio0").unwrap();
		audio.set(AudioConfig::new(AudioCodec::Opus, 48_000, 2)).unwrap();

		let snapshot = match consumer.poll_next(&waiter) {
			Poll::Ready(Ok(Some(c))) => c.value,
			other => panic!("expected the incremental audio catalog, got {other:?}"),
		};
		assert!(snapshot.audio.renditions.contains_key("audio0"));
		assert!(!snapshot.video.renditions.contains_key("video0"));
	}

	#[test]
	fn metadata_alone_does_not_publish_the_initial_catalog() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = Config::default().with_catalog(Catalog::<Extra>::default());
		let mut catalog = Producer::new(&mut broadcast, config).unwrap();
		let mut consumer: Consumer<Extra> = Consumer::new(catalog.tracks().hang_track.consume());
		let waiter = kio::Waiter::noop();
		let reserved = catalog.reserve();

		catalog
			.modify(catalog.next_timestamp())
			.unwrap()
			.set_section("mpegts", serde_json::json!({ "programs": [1] }))
			.unwrap();
		assert!(
			matches!(consumer.poll_next(&waiter), Poll::Pending),
			"extension metadata must not publish an empty broadcast"
		);
		drop(reserved);
		assert!(
			matches!(consumer.poll_next(&waiter), Poll::Pending),
			"releasing the importer must not publish metadata without a track"
		);
		catalog
			.modify(catalog.next_timestamp())
			.unwrap()
			.set_section("mpegts", serde_json::json!({ "programs": [1], "muxRate": 1 }))
			.unwrap();
		assert!(
			matches!(consumer.poll_next(&waiter), Poll::Pending),
			"a metadata edit after release must not publish an empty broadcast"
		);

		catalog
			.modify(catalog.next_timestamp())
			.unwrap()
			.audio
			.renditions
			.insert("audio0".to_string(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
		let snapshot = match consumer.poll_next(&waiter) {
			Poll::Ready(Ok(Some(c))) => c.value,
			other => panic!("expected a catalog naming the track, got {other:?}"),
		};
		assert!(snapshot.audio.renditions.contains_key("audio0"));
		assert!(snapshot.ext.get("mpegts").is_some());
	}

	/// A live rendition holds its name before its config arrives, which lists no track yet.
	#[test]
	fn an_unconfigured_rendition_does_not_publish_the_initial_catalog() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = Config::default().with_catalog(Catalog::<Extra>::default());
		let mut catalog = Producer::new(&mut broadcast, config).unwrap();
		let mut consumer: Consumer<Extra> = Consumer::new(catalog.tracks().hang_track.consume());
		let waiter = kio::Waiter::noop();

		let net = broadcast
			.create_track("video0", catalog.track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		let mut video = catalog
			.video(
				net,
				crate::catalog::hang::Wire::legacy(crate::container::Kind::Video),
				None,
			)
			.unwrap();
		let reserved = catalog.reserve();
		catalog
			.modify(catalog.next_timestamp())
			.unwrap()
			.set_section("mpegts", serde_json::json!({ "programs": [1] }))
			.unwrap();
		drop(reserved);
		assert!(
			matches!(consumer.poll_next(&waiter), Poll::Pending),
			"an unconfigured rendition is not a listed track"
		);

		video.set(VideoConfig::new(hang::catalog::VideoCodec::VP8)).unwrap();
		let snapshot = match consumer.poll_next(&waiter) {
			Poll::Ready(Ok(Some(c))) => c.value,
			other => panic!("expected a catalog naming the track, got {other:?}"),
		};
		assert!(snapshot.video.renditions.contains_key("video0"));
	}

	/// A disabled rendition promises no frames, so it lists no track until it is enabled.
	#[test]
	fn a_disabled_rendition_does_not_publish_the_initial_catalog() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = Config::default().with_catalog(Catalog::<Extra>::default());
		let catalog = Producer::new(&mut broadcast, config).unwrap();
		let mut consumer: Consumer<Extra> = Consumer::new(catalog.tracks().hang_track.consume());
		let waiter = kio::Waiter::noop();

		let net = broadcast
			.create_track("audio0", catalog.track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut audio = catalog
			.audio(
				net,
				crate::catalog::hang::Wire::legacy(crate::container::Kind::Audio),
				None,
			)
			.unwrap();
		let reserved = catalog.reserve();
		let mut disabled = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		disabled.enabled = false;
		audio.set(disabled.clone()).unwrap();
		drop(reserved);
		assert!(
			matches!(consumer.poll_next(&waiter), Poll::Pending),
			"a disabled rendition is not a servable track"
		);

		disabled.enabled = true;
		audio.set(disabled).unwrap();
		let snapshot = match consumer.poll_next(&waiter) {
			Poll::Ready(Ok(Some(c))) => c.value,
			other => panic!("expected a catalog naming the track, got {other:?}"),
		};
		assert!(snapshot.audio.renditions["audio0"].enabled);
	}

	// Dropping a reservation without fulfilling it (a stream that never produced a config) still opens
	// the gate, publishing whatever did resolve.
	#[test]
	fn reservation_gate_opens_when_unresolved_reservation_is_dropped() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let mut consumer: Consumer = Consumer::new(catalog.tracks().hang_track.consume());
		let waiter = kio::Waiter::noop();

		let reserved = catalog.reserve();
		let mut audio = reserved.init::<AudioConfig>("audio0").unwrap();
		let video = reserved.init::<VideoConfig>("video0").unwrap();
		drop(reserved);

		audio.set(AudioConfig::new(AudioCodec::Opus, 48_000, 2)).unwrap();
		assert!(matches!(consumer.poll_next(&waiter), Poll::Pending));

		// The video stream never resolves and is cancelled; the audio-only catalog publishes.
		drop(video);
		let snapshot = match consumer.poll_next(&waiter) {
			Poll::Ready(Ok(Some(c))) => c.value,
			other => panic!("expected the audio catalog, got {other:?}"),
		};
		assert!(snapshot.audio.renditions.contains_key("audio0"));
		assert!(!snapshot.video.renditions.contains_key("video0"));
	}

	// A change staged while a deferred importer still holds a reservation (mimicking a TS stream whose
	// config resolves late, e.g. AAC) must not publish until that rendition resolves, so no incomplete
	// intermediate snapshot leaks out.
	#[test]
	fn staged_change_waits_for_a_held_reservation() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let mut consumer: Consumer = Consumer::new(catalog.tracks().hang_track.consume());
		let waiter = kio::Waiter::noop();

		// A deferred importer grabs a reservation up front and holds it until it can resolve.
		let deferred = catalog.reserve();

		// Meanwhile an eager rendition resolves and stages a catalog change. The importer keeps its
		// rendition alive (dropping it would retire the track), so bind it.
		let early = catalog.reserve();
		let mut a0 = early.init::<AudioConfig>("audio0").unwrap();
		a0.set(AudioConfig::new(AudioCodec::Opus, 48_000, 2)).unwrap();
		drop(early);
		assert!(
			matches!(consumer.poll_next(&waiter), Poll::Pending),
			"the staged rendition must wait for the deferred importer's held reservation"
		);

		// The deferred importer finally builds its rendition and resolves it.
		let mut late = deferred.init::<AudioConfig>("audio1").unwrap();
		drop(deferred); // the importer releases its own hold; only the rendition's remains
		assert!(matches!(consumer.poll_next(&waiter), Poll::Pending));
		late.set(AudioConfig::new(AudioCodec::Opus, 48_000, 1)).unwrap();

		let snapshot = match consumer.poll_next(&waiter) {
			Poll::Ready(Ok(Some(c))) => c.value,
			other => panic!("expected one complete catalog, got {other:?}"),
		};
		assert!(snapshot.audio.renditions.contains_key("audio0"));
		assert!(snapshot.audio.renditions.contains_key("audio1"));
		assert!(
			matches!(consumer.poll_next(&waiter), Poll::Pending),
			"only the one complete snapshot should be published"
		);
	}

	#[test]
	fn convert_simple() {
		let mut video_config = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0x00,
			level: 0x1f,
			in_band: true,
		});
		video_config.coded_width = Some(1280);
		video_config.coded_height = Some(720);
		video_config.bitrate = Some(6_000_000);
		video_config.framerate = Some(30.0);
		video_config.container = Container::Legacy;

		let mut video_renditions = BTreeMap::new();
		video_renditions.insert("video0.avc3".to_string(), video_config);

		let mut audio_config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		audio_config.bitrate = Some(128_000);
		audio_config.container = Container::Legacy;

		let mut audio_renditions = BTreeMap::new();
		audio_renditions.insert("audio0".to_string(), audio_config);

		let mut catalog = hang::Catalog::default();
		catalog.video.renditions = video_renditions;
		catalog.audio.renditions = audio_renditions;

		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());

		assert_eq!(msf.tracks.len(), 2);

		let video = &msf.tracks[0];
		assert_eq!(video.name, "video0.avc3");
		assert_eq!(video.role, Some(moq_msf::Role::Video));
		assert_eq!(video.packaging, moq_msf::Packaging::Legacy);
		assert_eq!(video.codec, Some("avc3.64001f".to_string()));
		assert_eq!(video.width, Some(1280));
		assert_eq!(video.height, Some(720));
		assert_eq!(video.framerate, Some(30.0));
		assert_eq!(video.bitrate, Some(6_000_000));
		assert!(video.init_data.is_none());
		// H.264 may carry B-frames, so SAP starting type is 2 (leading pictures allowed).
		assert_eq!(video.max_grp_sap_starting_type, Some(2));
		assert_eq!(video.max_obj_sap_starting_type, Some(2));
		assert_eq!(video.jitter, None);

		let audio = &msf.tracks[1];
		assert_eq!(audio.name, "audio0");
		assert_eq!(audio.role, Some(moq_msf::Role::Audio));
		assert_eq!(audio.packaging, moq_msf::Packaging::Legacy);
		assert_eq!(audio.codec, Some("opus".to_string()));
		assert_eq!(audio.samplerate, Some(48_000));
		assert_eq!(audio.channel_config, Some("2".to_string()));
		assert_eq!(audio.bitrate, Some(128_000));
		assert_eq!(audio.max_grp_sap_starting_type, Some(1));
		assert_eq!(audio.max_obj_sap_starting_type, Some(1));
		assert_eq!(audio.jitter, None);
	}

	// A LOC rendition must advertise `packaging: loc`. MSF-01 has no legacy packaging, so falling into
	// the legacy arm published a catalog that named a container the receiver would not find on the wire.
	#[test]
	fn convert_video_loc_container() {
		let mut video_config = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0x00,
			level: 0x1f,
			in_band: true,
		});
		video_config.container = Container::Loc;

		let mut video_renditions = BTreeMap::new();
		video_renditions.insert("video0.avc3".to_string(), video_config);

		let mut catalog = hang::Catalog::default();
		catalog.video.renditions = video_renditions;

		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
		assert_eq!(msf.tracks.len(), 1);
		assert_eq!(msf.tracks[0].packaging, moq_msf::Packaging::Loc);
	}

	#[test]
	fn convert_audio_loc_container() {
		let mut audio_config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		audio_config.container = Container::Loc;

		let mut audio_renditions = BTreeMap::new();
		audio_renditions.insert("audio0".to_string(), audio_config);

		let mut catalog = hang::Catalog::default();
		catalog.audio.renditions = audio_renditions;

		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
		assert_eq!(msf.tracks.len(), 1);
		assert_eq!(msf.tracks[0].packaging, moq_msf::Packaging::Loc);
	}

	// An unrecognized container keeps its wire kind instead of posing as legacy: hang says such a
	// rendition must be ignored, and no MSF consumer claims an unknown packaging.
	#[test]
	fn convert_unknown_container_keeps_its_kind() {
		let container: Container = serde_json::from_value(serde_json::json!({ "kind": "future" })).unwrap();
		assert!(matches!(container, Container::Unknown(_)));

		let mut audio_config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		audio_config.container = container;

		let mut audio_renditions = BTreeMap::new();
		audio_renditions.insert("audio0".to_string(), audio_config);

		let mut catalog = hang::Catalog::default();
		catalog.audio.renditions = audio_renditions;

		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
		assert_eq!(msf.tracks.len(), 1);
		assert_eq!(
			msf.tracks[0].packaging,
			moq_msf::Packaging::Unknown("future".to_string())
		);
	}

	#[test]
	fn convert_with_description() {
		let mut video_config = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0x00,
			level: 0x1f,
			in_band: false,
		});
		video_config.description = Some(Bytes::from_static(&[0x01, 0x02, 0x03]));
		video_config.coded_width = Some(1920);
		video_config.coded_height = Some(1080);
		video_config.container = Container::Legacy;

		let mut video_renditions = BTreeMap::new();
		video_renditions.insert("video0.m4s".to_string(), video_config);

		let mut catalog = hang::Catalog::default();
		catalog.video.renditions = video_renditions;

		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
		let video = &msf.tracks[0];
		assert_eq!(video.init_data.as_deref(), Some("AQID"));
	}

	#[test]
	fn convert_empty() {
		let catalog = hang::Catalog::default();
		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
		assert!(msf.tracks.is_empty());
	}

	#[test]
	fn convert_cmaf_packaging() {
		let mut video_config = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0x00,
			level: 0x28,
			in_band: false,
		});
		video_config.coded_width = Some(1920);
		video_config.coded_height = Some(1080);
		video_config.container = Container::Cmaf {
			init: base64::engine::general_purpose::STANDARD
				.decode("AAAYZ2Z0eXA=")
				.unwrap()
				.into(),
		};

		let mut video_renditions = BTreeMap::new();
		video_renditions.insert("video0.m4s".to_string(), video_config);

		let mut catalog = hang::Catalog::default();
		catalog.video.renditions = video_renditions;

		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
		let video = &msf.tracks[0];
		assert_eq!(video.packaging, moq_msf::Packaging::Cmaf);
		assert_eq!(video.init_data.as_deref(), Some("AAAYZ2Z0eXA="));
	}

	#[test]
	fn convert_sap_h264_with_jitter() {
		let mut video_config = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0x00,
			level: 0x1f,
			in_band: true,
		});
		video_config.coded_width = Some(1280);
		video_config.coded_height = Some(720);
		video_config.framerate = Some(30.0);
		video_config.container = Container::Legacy;
		video_config.jitter = Some(std::time::Duration::from_millis(100));
		video_config.delay = Some(std::time::Duration::from_millis(200));

		let mut video_renditions = BTreeMap::new();
		video_renditions.insert("video0".to_string(), video_config);

		let mut audio_config = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
		audio_config.container = Container::Legacy;
		audio_config.jitter = Some(std::time::Duration::from_millis(40));
		audio_config.delay = Some(std::time::Duration::from_millis(80));

		let mut audio_renditions = BTreeMap::new();
		audio_renditions.insert("audio0".to_string(), audio_config);

		let mut catalog = hang::Catalog::default();
		catalog.video.renditions = video_renditions;
		catalog.audio.renditions = audio_renditions;

		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());

		let video = &msf.tracks[0];
		assert_eq!(video.role, Some(moq_msf::Role::Video));
		// H.264 may carry B-frames, so SAP starting type is 2.
		assert_eq!(video.max_grp_sap_starting_type, Some(2));
		assert_eq!(video.max_obj_sap_starting_type, Some(2));
		assert_eq!(video.jitter, Some(std::time::Duration::from_millis(100)));
		assert_eq!(video.delay, Some(std::time::Duration::from_millis(200)));

		let audio = &msf.tracks[1];
		assert_eq!(audio.role, Some(moq_msf::Role::Audio));
		assert_eq!(audio.max_grp_sap_starting_type, Some(1));
		assert_eq!(audio.max_obj_sap_starting_type, Some(1));
		assert_eq!(audio.jitter, Some(std::time::Duration::from_millis(40)));
		assert_eq!(audio.delay, Some(std::time::Duration::from_millis(80)));
	}

	#[test]
	fn convert_sap_h265() {
		use hang::catalog::H265;

		let mut video_config = VideoConfig::new(H265 {
			in_band: false,
			profile_space: 0,
			profile_idc: 1,
			profile_compatibility_flags: [0, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 93,
			constraint_flags: [0, 0, 0, 0, 0, 0],
		});
		video_config.coded_width = Some(1920);
		video_config.coded_height = Some(1080);
		video_config.framerate = Some(60.0);
		video_config.container = Container::Legacy;

		let mut video_renditions = BTreeMap::new();
		video_renditions.insert("video0".to_string(), video_config);

		let mut catalog = hang::Catalog::default();
		catalog.video.renditions = video_renditions;

		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
		let video = &msf.tracks[0];
		// H.265 SAP behavior isn't validated end-to-end yet, so we omit the
		// SAP fields rather than advertise something we haven't verified.
		assert_eq!(video.max_grp_sap_starting_type, None);
		assert_eq!(video.max_obj_sap_starting_type, None);
		assert_eq!(video.jitter, None);
	}

	#[test]
	fn convert_sap_unknown_codec() {
		use hang::catalog::VideoCodec;

		let mut video_config = VideoConfig::new(VideoCodec::Unknown("future-codec.01".to_string()));
		video_config.container = Container::Legacy;

		let mut video_renditions = BTreeMap::new();
		video_renditions.insert("video0".to_string(), video_config);

		let mut catalog = hang::Catalog::default();
		catalog.video.renditions = video_renditions;

		let msf = to_msf_media::<()>(&catalog, &moq_net::Path::empty());
		let video = &msf.tracks[0];
		assert_eq!(video.max_grp_sap_starting_type, None);
		assert_eq!(video.max_obj_sap_starting_type, None);
	}

	/// How many catalogs have gone out on the wire.
	/// How many hang catalogs went out before the newest, or `None` before the first.
	fn sent<E: CatalogExt>(catalog: &Producer<E>) -> Option<u64> {
		catalog.tracks().published[0]
			.load(std::sync::atomic::Ordering::Relaxed)
			.checked_sub(1)
	}

	/// The catalog a viewer joining now receives.
	fn wire(catalog: &Producer) -> Catalog<()> {
		let mut consumer: Consumer = Consumer::new(catalog.tracks().hang_track.consume());
		match consumer.poll_next(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(catalog))) => catalog.value,
			_ => panic!("a published catalog"),
		}
	}

	/// How many MSF catalogs have gone out on the wire.
	/// How many MSF catalogs went out before the newest, or `None` before the first.
	fn msf_sent<E: CatalogExt>(catalog: &Producer<E>) -> Option<u64> {
		catalog.tracks().published[1]
			.load(std::sync::atomic::Ordering::Relaxed)
			.checked_sub(1)
	}

	/// The last MSF catalog on the wire.
	fn msf_wire(catalog: &Producer) -> moq_msf::Catalog<()> {
		let state = take(&catalog.current);
		moq_msf::Catalog::from_str(state.msf.last.as_deref().expect("a published MSF catalog")).unwrap()
	}

	/// A change MSF doesn't carry republishes hang but not MSF.
	#[test]
	fn identical_msf_content_publishes_once() {
		let _clock = crate::clock::mock();
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		catalog
			.mutate(
				|catalog| {
					catalog
						.video
						.renditions
						.insert("v".to_string(), VideoConfig::new(hang::catalog::VideoCodec::VP8));
				},
				catalog.next_timestamp(),
			)
			.unwrap();
		assert_eq!(msf_sent(&catalog), Some(0));
		let hang = sent(&catalog);

		catalog
			.mutate(
				|catalog| {
					catalog.video.display = Some(hang::catalog::Display {
						width: 1280,
						height: 720,
					})
				},
				catalog.next_timestamp(),
			)
			.unwrap();
		assert_ne!(sent(&catalog), hang);
		assert_eq!(msf_sent(&catalog), Some(0));
	}

	/// MSF declares the estimates a track declared, and keeps those it first declared when an
	/// explicit edit changes one in hang.
	#[tokio::test(start_paused = true)]
	async fn msf_keeps_a_tracks_first_declared_estimates() {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = Producer::new(&mut broadcast, Config::default()).unwrap();
		let reserved = catalog.reserve();
		let mut v = reserved.init::<VideoConfig>("v").unwrap();
		let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
		config.bitrate = Some(1_000_000);
		config.framerate = Some(30.0);
		v.set(config).unwrap();
		drop(reserved);
		assert_eq!(msf_sent(&catalog), Some(0));
		let track = &msf_wire(&catalog).tracks[0];
		assert_eq!((track.bitrate, track.framerate), (Some(1_000_000), Some(30.0)));

		v.supply_bitrate(2_000_000).unwrap();
		let hang = &wire(&catalog).video.renditions["v"];
		assert_eq!(hang.bitrate, Some(2_000_000));
		assert_eq!(msf_sent(&catalog), Some(0));
		let track = &msf_wire(&catalog).tracks[0];
		assert_eq!((track.bitrate, track.delay), (Some(1_000_000), None));
	}
}
