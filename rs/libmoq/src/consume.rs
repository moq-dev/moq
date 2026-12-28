use std::{
	collections::BTreeMap,
	ffi::c_char,
	future::Future,
	pin::Pin,
	sync::Arc,
	task::{Poll, ready},
	time::Duration,
};
use tokio::sync::oneshot;

use crate::decode::Read;
use crate::ffi::{OnMeta, OnStatus, ReturnCode};
use crate::join::{self, Join};
use crate::task::{Task, Terminal};
use crate::{
	Error, Id, NonZeroSlab, State, moq_audio_config, moq_datagram, moq_frame, moq_header, moq_json_value,
	moq_json_window_event, moq_json_window_kind, moq_meta_read, moq_raw_gap, moq_raw_read, moq_raw_read_kind,
	moq_section, moq_string, moq_timestamp, moq_video_config, moq_video_properties,
};

struct DatagramTaskEntry {
	task: Task,
	track: crate::state::Shared<moq_net::datagram::Consumer>,
}

struct ConsumeCatalog {
	broadcast: moq_net::broadcast::Consumer,

	/// The origin `broadcast` was resolved through, if any. A rendition may name a sibling
	/// broadcast, and only an origin can fetch one; a broadcast handed over without one (a
	/// local producer) leaves such a rendition unresolvable rather than silently wrong.
	origin: Option<crate::origin::Consumer>,

	// Carries the untyped `Extra` extension so application catalog sections survive
	// into `moq_catalog_section_*` instead of being dropped on parse.
	catalog: moq_mux::catalog::hang::Catalog<moq_mux::catalog::hang::Extra>,

	/// The media timestamp this snapshot takes effect at.
	timestamp: moq_timestamp,

	/// We need to store the codec information on the heap unfortunately.
	audio_codec: Vec<String>,
	video_codec: Vec<String>,

	/// Each rendition's broadcast reference as a string, for the same reason.
	audio_ref: Vec<Option<String>>,
	video_ref: Vec<Option<String>>,

	/// Section names and their JSON, serialized on the heap so the section iterator
	/// and direct-lookup APIs can hand C borrowed pointers into stable storage.
	sections: Vec<(String, String)>,
}

/// Borrow an optional string as a C pointer and length, NULL when absent.
fn lend(value: Option<&String>) -> (*const c_char, usize) {
	value.map_or((std::ptr::null(), 0), |value| (value.as_ptr().cast(), value.len()))
}

impl ConsumeCatalog {
	fn rendition<C: Clone>(&self, name: &str, config: &C) -> Rendition<C> {
		Rendition {
			broadcast: self.broadcast.clone(),
			origin: self.origin.clone(),
			config: config.clone(),
			name: name.to_string(),
			driver: self
				.origin
				.as_ref()
				.map(|origin| origin.driver.clone())
				.unwrap_or_default(),
		}
	}
}

/// A catalog media section whose renditions are consumed by index.
pub(crate) trait Media: hang::catalog::Reference + Clone {
	/// The delivery priority its tracks subscribe with.
	const PRIORITY: i8;

	/// The history needed to prime a decoder: none unless the catalog declares a `warmup`, which
	/// moq-hang-04 defines for audio alone.
	fn warmup(&self) -> Duration {
		Duration::ZERO
	}

	/// Its renditions, keyed by ID.
	fn renditions(catalog: &moq_mux::catalog::hang::Catalog<moq_mux::catalog::hang::Extra>) -> &BTreeMap<String, Self>;

	/// Whether the publisher is serving this rendition.
	fn enabled(&self) -> bool;
}

impl Media for hang::catalog::VideoConfig {
	const PRIORITY: i8 = hang::catalog::PRIORITY.video;

	fn renditions(catalog: &moq_mux::catalog::hang::Catalog<moq_mux::catalog::hang::Extra>) -> &BTreeMap<String, Self> {
		&catalog.video.renditions
	}

	fn enabled(&self) -> bool {
		self.enabled
	}
}

impl Media for hang::catalog::AudioConfig {
	const PRIORITY: i8 = hang::catalog::PRIORITY.audio;

	fn warmup(&self) -> Duration {
		self.warmup.unwrap_or_default()
	}

	fn renditions(catalog: &moq_mux::catalog::hang::Catalog<moq_mux::catalog::hang::Extra>) -> &BTreeMap<String, Self> {
		&catalog.audio.renditions
	}

	fn enabled(&self) -> bool {
		self.enabled
	}
}

/// A catalog rendition to decode: the catalog's broadcast and the origin that resolves the
/// rendition's reference against it, the track serving it, and the owner whose panic ends the
/// decode.
pub struct Rendition<C> {
	pub broadcast: moq_net::broadcast::Consumer,
	pub(crate) origin: Option<crate::origin::Consumer>,
	pub config: C,
	pub name: String,
	pub driver: crate::ffi::Background,
}

impl<C: hang::catalog::Reference> Rendition<C> {
	/// The binding serving the rendition, honoring its reference like
	/// [`moq_consume_video`](crate::moq_consume_video) does.
	pub(crate) fn resolve(
		broadcast: moq_net::broadcast::Consumer,
		origin: Option<crate::origin::Consumer>,
		config: &C,
	) -> Result<moq_mux::Binding, Error> {
		resolve(broadcast, origin, config.broadcast().cloned())
	}
}

/// A broadcast handed to C, plus the origin cursor that named it.
///
/// The origin is what lets a catalog rendition reference a sibling broadcast: only an origin
/// can fetch one, and it must be the cursor that named this broadcast, since the reference
/// resolves against the path that cursor stamped. A broadcast that never came from an origin
/// has none, which makes such a rendition unresolvable rather than silently wrong.
#[derive(Clone)]
struct ConsumeBroadcast {
	broadcast: moq_net::broadcast::Consumer,
	origin: Option<crate::origin::Consumer>,
}

/// The binding serving a rendition, honoring its catalog `broadcast` reference.
///
/// An absent or empty reference names the catalog's own broadcast; anything else resolves
/// against that broadcast's path through the origin, which deduplicates the subscription the
/// catalog itself already holds. A sibling on a cold on-demand path is followed onto the job its
/// claim starts once a track opens through the binding. Made inside the track task, never under
/// the state lock, so `origin` is cloned out rather than borrowed.
pub(crate) fn resolve(
	broadcast: moq_net::broadcast::Consumer,
	origin: Option<crate::origin::Consumer>,
	reference: Option<moq_net::path::Relative>,
) -> Result<moq_mux::Binding, Error> {
	let Some(reference) = reference.filter(|reference| !reference.is_empty()) else {
		return Ok(moq_mux::Binding::new(broadcast));
	};
	let origin = origin.ok_or_else(|| Error::UnresolvableBroadcast(reference.as_str().to_string()))?;
	// The catalog's own broadcast is held, since it supplied the rendition's config; a sibling
	// still follows a cold claim.
	Ok(moq_mux::Source::pinned(origin.inner, broadcast).bind(Some(&reference))?)
}

/// A raw track task also accepts subscription updates and refreshes while it is running.
struct RawTaskEntry<C = OnStatus> {
	task: Task<C>,
	control: RawControl,
	/// Dropped with the entry once the task ends, which ends its refresh waits.
	alive: kio::Producer<()>,
}

/// A raw reader's preferences as the caller states them, `None` for the defaults.
type RawSubscription = Option<(moq_net::track::Subscription, moq_mux::container::Delay)>;

/// Where a raw track's subscription updates go.
enum RawControl {
	/// Waiting on SUBSCRIBE_OK, holding the latest update to apply once it arrives, as the
	/// caller stated it: it keeps the joins the subscription resolved with.
	Pending(Option<RawSubscription>),
	/// Subscribed: updates apply at once, so a refusal reaches the caller.
	Live(Arc<Join>),
}

impl RawControl {
	/// Subscribe as `join`, applying the update that waited for it.
	fn join(&mut self, join: Arc<Join>) -> Result<(), Error> {
		match std::mem::replace(self, Self::Live(join)) {
			Self::Pending(Some(subscription)) => self.update(subscription),
			_ => Ok(()),
		}
	}

	fn update(&mut self, subscription: RawSubscription) -> Result<(), Error> {
		match self {
			Self::Pending(pending) => *pending = Some(subscription),
			Self::Live(join) => {
				let (subscription, delay) = Consume::raw_delay(subscription);
				join.update(subscription, delay)?;
			}
		}
		Ok(())
	}
}

/// Whether a media reader at `delay` takes its groups oldest first: to fill the buffer a stated min
/// plays from, or to drain a history.
#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
fn ascending(delay: moq_mux::container::Delay) -> bool {
	match delay.min {
		Some(min) => !min.is_zero(),
		None => delay.max.is_none(),
	}
}

/// Outcome of polling a raw track source alongside its control channels.
enum RawStep<T> {
	/// A delivered value: the next group, or the next frame within a group.
	Item(T),
	/// The source is exhausted: the track finished, or the group was fully read.
	End,
	/// The consumer was closed; the task must unwind without re-polling `close`.
	Stop,
}

/// A buffered read plus the timestamp C borrows through a pointer.
///
/// Boxed because the slab moves its entries as it grows, and the pointer must stay valid
/// until the read is freed.
struct Timed<T> {
	item: T,
	timestamp: Box<moq_timestamp>,
}

impl<T> Timed<T> {
	fn new(item: T, timestamp: moq_net::Timestamp) -> Self {
		Self {
			item,
			timestamp: Box::new(timestamp.into()),
		}
	}

	/// The timestamp pointer handed to C, never NULL.
	fn timestamp(&self) -> *const moq_timestamp {
		std::ptr::from_ref(&*self.timestamp)
	}
}

/// A raw read buffered for C: a frame, or groups the reader read past.
enum RawRead {
	Frame(Timed<bytes::Bytes>),
	Gap(RawGap),
}

/// Groups a raw or metadata reader read past, and why.
struct RawGap {
	range: std::ops::Range<u64>,
	code: i32,
	/// Kept beside the code so the pointer C borrows stays valid as long as the read.
	reason: String,
	protocol: Option<crate::moq_protocol_error>,
}

impl RawGap {
	fn new(range: std::ops::Range<u64>, error: moq_net::Error) -> Self {
		let error = Error::from(error);
		Self {
			range,
			code: error.code(),
			reason: error.to_string(),
			protocol: error.protocol(),
		}
	}

	/// A group that failed after the reader took it.
	fn failed(group: &moq_net::group::Info, error: moq_net::Error) -> Self {
		Self::new(group.start..group.start.saturating_add(1), error)
	}

	/// The C view, borrowing the reason.
	fn to_c(&self) -> moq_raw_gap {
		moq_raw_gap {
			start: self.range.start,
			end: self.range.end,
			code: self.code,
			reason: self.reason.as_ptr().cast(),
			reason_len: self.reason.len(),
			protocol: self.protocol.unwrap_or(moq_raw_gap::default().protocol),
			has_protocol: self.protocol.is_some(),
		}
	}
}

/// An empty frame, for a read that holds none.
fn no_frame() -> moq_frame {
	moq_frame {
		payload: std::ptr::null(),
		payload_size: 0,
		timestamp: std::ptr::null(),
		keyframe: false,
	}
}

/// A JSON value pre-serialized to a string, with its frame timestamp.
fn json_value(value: moq_json::Timed<serde_json::Value>) -> Result<Timed<String>, Error> {
	Ok(Timed::new(serde_json::to_string(&value.value)?, value.at))
}

/// A JSON window event, its record pre-serialized to a string.
struct JsonWindowEvent {
	kind: moq_json_window_kind,
	range: std::ops::Range<u64>,
	/// The pushed record, `None` for a pop or skip.
	json: Option<String>,
}

impl JsonWindowEvent {
	/// Pre-serialize an event, keeping its frame timestamp.
	fn new(event: moq_json::Timed<moq_json::window::Event<serde_json::Value>>) -> Result<Timed<Self>, Error> {
		use moq_json::window::Event;

		let (kind, range, json) = match event.value {
			Event::Push { index, value } => (
				moq_json_window_kind::MOQ_JSON_WINDOW_KIND_PUSH,
				index..index + 1,
				Some(serde_json::to_string(&value)?),
			),
			Event::Pop(range) => (moq_json_window_kind::MOQ_JSON_WINDOW_KIND_POP, range, None),
			Event::Skip(range) => (moq_json_window_kind::MOQ_JSON_WINDOW_KIND_SKIP, range, None),
			event => return Err(Error::Json(format!("unsupported window event: {event:?}"))),
		};
		Ok(Timed::new(Self { kind, range, json }, event.at))
	}
}

#[derive(Default)]
pub struct Consume {
	/// Active broadcast consumers.
	broadcast: NonZeroSlab<ConsumeBroadcast>,

	/// Active catalog consumers and their broadcast references.
	catalog: NonZeroSlab<ConsumeCatalog>,

	/// Catalog consumer tasks. Close signals shutdown; the task delivers a final callback, then removes itself.
	catalog_task: NonZeroSlab<Task>,

	/// Track consumer tasks (video and audio).
	track_task: NonZeroSlab<Task>,

	/// Buffered frames ready for consumption.
	reads: NonZeroSlab<Read<Timed<moq_mux::container::Frame>>>,

	/// Raw track consumer tasks (no media/container framing).
	raw_task: NonZeroSlab<RawTaskEntry>,

	/// Buffered raw frames and gaps ready for consumption.
	raw_read: NonZeroSlab<RawRead>,

	/// Raw track refresh waits. Close withdraws the request; the task delivers one callback,
	/// then removes itself.
	raw_refresh: NonZeroSlab<Task>,

	/// Metadata subscription tasks, which deliver each frame's header alone.
	meta_task: NonZeroSlab<RawTaskEntry<OnMeta>>,

	/// Live datagram consumer tasks, independent of stream-track readers.
	datagram_task: NonZeroSlab<DatagramTaskEntry>,

	/// Buffered datagrams ready for consumption.
	datagram: NonZeroSlab<Timed<moq_net::datagram::Datagram>>,

	/// JSON consumer tasks (snapshot, stream, and window share this slab).
	json_task: NonZeroSlab<Task>,

	/// Buffered JSON values ready for consumption.
	json_value: NonZeroSlab<Timed<String>>,

	/// Buffered JSON window events ready for consumption.
	json_window_event: NonZeroSlab<Timed<JsonWindowEvent>>,

	/// Watchers waiting for a broadcast to end.
	closed_task: NonZeroSlab<Task>,
}

impl Consume {
	/// Borrow held content for an on-demand answer without consuming the caller's handle.
	pub fn broadcast(&self, id: Id) -> Result<moq_net::broadcast::Consumer, Error> {
		let context = self.broadcast.get(id).ok_or(Error::BroadcastNotFound)?;
		if let Some(origin) = &context.origin {
			origin.driver.check()?;
		}
		Ok(context.broadcast.clone())
	}

	/// Buffer a broadcast the origin handed out, keeping the cursor that named it so a catalog
	/// rendition referencing a sibling broadcast resolves through the same origin.
	pub fn start(
		&mut self,
		broadcast: moq_net::broadcast::Consumer,
		origin: Option<crate::origin::Consumer>,
	) -> Result<Id, Error> {
		self.broadcast.insert(ConsumeBroadcast { broadcast, origin })
	}

	/// Watch for a broadcast's end, reported through the task's terminal callback.
	pub fn closed(&mut self, broadcast: Id, on_closed: OnStatus) -> Result<Id, Error> {
		let ConsumeBroadcast { broadcast, origin } =
			self.broadcast.get(broadcast).ok_or(Error::BroadcastNotFound)?.clone();
		let driver = origin.map(|origin| origin.driver).unwrap_or_default();
		self.closed_task.spawn(
			on_closed,
			|state| &mut state.consume.closed_task,
			|close| async move {
				driver
					.watch(async move {
						tokio::select! {
							biased;
							_ = close => {}
							_ = broadcast.closed() => {}
						}
						Ok(())
					})
					.await
			},
		)
	}

	pub fn closed_cancel(&mut self, task: Id) -> Result<(), Error> {
		self.closed_task.close(task, Error::NotFound)
	}

	/// Read a broadcast's catalog updates for a reader playing `delay` behind the live edge.
	pub fn catalog(&mut self, broadcast: Id, delay: Duration, on_catalog: OnStatus) -> Result<Id, Error> {
		let ConsumeBroadcast { broadcast, origin } =
			self.broadcast.get(broadcast).ok_or(Error::BroadcastNotFound)?.clone();

		let driver = origin.as_ref().map(|origin| origin.driver.clone()).unwrap_or_default();

		// Reads wait on SUBSCRIBE_OK, so run them inside the task to keep this entrypoint
		// non-blocking.
		self.catalog_task.spawn(
			on_catalog,
			|state| &mut state.consume.catalog_task,
			|close| async move {
				driver
					.watch(async move {
						// The consumer subscribes itself at catalog priority.
						let track = broadcast.track(hang::catalog::Catalog::DEFAULT_NAME)?;
						let catalog = hang::catalog::Consumer::new(track, delay);
						Self::run_catalog(on_catalog, broadcast.clone(), origin, catalog, close).await
					})
					.await
			},
		)
	}

	async fn run_catalog(
		callback: OnStatus,
		broadcast: moq_net::broadcast::Consumer,
		origin: Option<crate::origin::Consumer>,
		mut catalog: hang::catalog::Consumer<moq_mux::catalog::hang::Extra>,
		mut close: oneshot::Receiver<()>,
	) -> Result<(), Error> {
		loop {
			// `biased` so a pending close always wins over a ready update: a hot
			// stream must not be able to starve the close signal, and we must not
			// deliver another update once close has been requested.
			let moq_json::Timed { value: update, at } = tokio::select! {
				biased;
				_ = &mut close => return Ok(()),
				next = catalog.next() => match next? {
					Some(update) => update,
					None => return Ok(()),
				},
			};

			// Unfortunately we need to store the codec information on the heap.
			let audio_codec = update
				.audio
				.renditions
				.values()
				.map(|config| config.codec.to_string())
				.collect();

			let video_codec = update
				.video
				.renditions
				.values()
				.map(|config| config.codec.to_string())
				.collect();

			let audio_ref = update
				.audio
				.renditions
				.values()
				.map(|config| config.broadcast.as_ref().map(ToString::to_string))
				.collect();
			let video_ref = update
				.video
				.renditions
				.values()
				.map(|config| config.broadcast.as_ref().map(ToString::to_string))
				.collect();

			// Serialize the untyped application sections to owned strings so the
			// C section APIs can borrow stable pointers from the snapshot.
			let sections = update
				.ext
				.iter()
				.map(|(name, value)| (name.clone(), value.to_string()))
				.collect();

			let snapshot = ConsumeCatalog {
				broadcast: broadcast.clone(),
				origin: origin.clone(),
				catalog: update,
				timestamp: at.into(),
				audio_codec,
				video_codec,
				audio_ref,
				video_ref,
				sections,
			};

			// Hold the lock only to buffer the snapshot; release it before the callback.
			let snapshot_id = State::lock().consume.catalog.insert(snapshot)?;
			callback.call(Ok(snapshot_id));
		}
	}

	/// The media timestamp a catalog snapshot takes effect at.
	pub fn catalog_timestamp(&self, catalog: Id) -> Result<moq_timestamp, Error> {
		Ok(self.catalog.get(catalog).ok_or(Error::CatalogNotFound)?.timestamp)
	}

	pub fn video_config(&mut self, catalog: Id, index: usize, dst: &mut moq_video_config) -> Result<(), Error> {
		let consume = self.catalog.get(catalog).ok_or(Error::CatalogNotFound)?;

		let (rendition, config) = consume
			.catalog
			.video
			.renditions
			.iter()
			.nth(index)
			.ok_or(Error::NoIndex)?;
		let codec = consume.video_codec.get(index).ok_or(Error::NoIndex)?;
		let reference = consume.video_ref.get(index).ok_or(Error::NoIndex)?;
		let (broadcast, broadcast_len) = lend(reference.as_ref());
		let (track, track_len) = lend(config.track.as_ref());

		*dst = moq_video_config {
			preference: config.preference,
			name: rendition.as_str().as_ptr() as *const c_char,
			name_len: rendition.len(),
			codec: codec.as_str().as_ptr() as *const c_char,
			codec_len: codec.len(),
			description: config
				.description
				.as_ref()
				.map(|desc| desc.as_ptr())
				.unwrap_or(std::ptr::null()),
			description_len: config.description.as_ref().map(|desc| desc.len()).unwrap_or(0),
			coded_width: config.coded_width.unwrap_or(0),
			coded_height: config.coded_height.unwrap_or(0),
			container: crate::api::borrow_container(&config.container),
			label: config
				.label
				.as_ref()
				.map(|label| label.as_ptr() as *const c_char)
				.unwrap_or(std::ptr::null()),
			label_len: config.label.as_ref().map_or(0, String::len),
			broadcast,
			broadcast_len,
			track,
			track_len,
		};

		Ok(())
	}

	/// Return whether the publisher is serving a video rendition.
	pub fn video_enabled(&self, catalog: Id, index: usize) -> Result<bool, Error> {
		let (_, _, config) = self.select::<hang::catalog::VideoConfig>(catalog, index)?;
		Ok(config.enabled)
	}

	/// Return whether the publisher is serving an audio rendition.
	pub fn audio_enabled(&self, catalog: Id, index: usize) -> Result<bool, Error> {
		let (_, _, config) = self.select::<hang::catalog::AudioConfig>(catalog, index)?;
		Ok(config.enabled)
	}

	/// Fill `dst` with the properties shared by every video rendition.
	pub fn video_properties(&self, catalog: Id, dst: &mut moq_video_properties) -> Result<(), Error> {
		let consume = self.catalog.get(catalog).ok_or(Error::CatalogNotFound)?;
		let display = consume.catalog.video.display.as_ref();

		*dst = moq_video_properties {
			display_width: display.map_or(0, |display| display.width),
			display_height: display.map_or(0, |display| display.height),
			has_display: display.is_some(),
			rotation: consume.catalog.video.rotation.unwrap_or_default(),
			has_rotation: consume.catalog.video.rotation.is_some(),
			flip: consume.catalog.video.flip.unwrap_or_default(),
			has_flip: consume.catalog.video.flip.is_some(),
		};

		Ok(())
	}

	pub fn audio_config(&mut self, catalog: Id, index: usize, dst: &mut moq_audio_config) -> Result<(), Error> {
		let consume = self.catalog.get(catalog).ok_or(Error::CatalogNotFound)?;

		let (rendition, config) = consume
			.catalog
			.audio
			.renditions
			.iter()
			.nth(index)
			.ok_or(Error::NoIndex)?;
		let codec = consume.audio_codec.get(index).ok_or(Error::NoIndex)?;
		let reference = consume.audio_ref.get(index).ok_or(Error::NoIndex)?;
		let (broadcast, broadcast_len) = lend(reference.as_ref());
		let (track, track_len) = lend(config.track.as_ref());

		*dst = moq_audio_config {
			name: rendition.as_str().as_ptr() as *const c_char,
			name_len: rendition.len(),
			codec: codec.as_str().as_ptr() as *const c_char,
			codec_len: codec.len(),
			description: config
				.description
				.as_ref()
				.map(|desc| desc.as_ptr())
				.unwrap_or(std::ptr::null()),
			description_len: config.description.as_ref().map(|desc| desc.len()).unwrap_or(0),
			sample_rate: config.sample_rate,
			channel_count: config.channel_count,
			container: crate::api::borrow_container(&config.container),
			label: config
				.label
				.as_ref()
				.map(|label| label.as_ptr() as *const c_char)
				.unwrap_or(std::ptr::null()),
			label_len: config.label.as_ref().map_or(0, String::len),
			jitter_us: micros(config.jitter),
			has_jitter: config.jitter.is_some(),
			warmup_us: micros(config.warmup),
			has_warmup: config.warmup.is_some(),
			broadcast,
			broadcast_len,
			track,
			track_len,
		};

		Ok(())
	}

	/// Number of untyped application catalog sections in this snapshot.
	pub fn catalog_section_count(&self, catalog: Id) -> Result<usize, Error> {
		let consume = self.catalog.get(catalog).ok_or(Error::CatalogNotFound)?;
		Ok(consume.sections.len())
	}

	/// Fill `dst` with the section at `index` (name + JSON value). The pointers
	/// borrow the snapshot and stay valid until it is freed.
	pub fn catalog_section_at(&self, catalog: Id, index: usize, dst: &mut moq_section) -> Result<(), Error> {
		let consume = self.catalog.get(catalog).ok_or(Error::CatalogNotFound)?;
		let (name, json) = consume.sections.get(index).ok_or(Error::NoIndex)?;

		*dst = moq_section {
			name: name.as_ptr() as *const c_char,
			name_len: name.len(),
			json: json.as_ptr() as *const c_char,
			json_len: json.len(),
		};

		Ok(())
	}

	/// Fill `dst` with the JSON value of the section named `name`. The pointer
	/// borrows the snapshot and stays valid until it is freed. Errors with
	/// [`Error::NotFound`] if no section with that name exists.
	pub fn catalog_section_get(&self, catalog: Id, name: &str, dst: &mut moq_string) -> Result<(), Error> {
		let consume = self.catalog.get(catalog).ok_or(Error::CatalogNotFound)?;
		let (_, json) = consume
			.sections
			.iter()
			.find(|(section, _)| section == name)
			.ok_or(Error::NotFound)?;

		*dst = moq_string {
			data: json.as_ptr() as *const c_char,
			len: json.len(),
		};

		Ok(())
	}

	pub fn catalog_close(&mut self, catalog: Id) -> Result<(), Error> {
		self.catalog_task.close(catalog, Error::CatalogNotFound)
	}

	pub fn catalog_free(&mut self, catalog: Id) -> Result<(), Error> {
		self.catalog.remove(catalog).ok_or(Error::CatalogNotFound)?;
		Ok(())
	}

	/// Subscribe to the video or audio rendition at catalog `index`, delivering its frames, gaps, and encoder ends.
	pub fn media<C: Media>(
		&mut self,
		catalog: Id,
		index: usize,
		delay: moq_mux::container::Delay,
		on_read: OnStatus,
	) -> Result<Id, Error>
	where
		for<'a> moq_mux::catalog::hang::Wire: TryFrom<&'a C, Error = moq_mux::Error>,
	{
		let (consume, name, config) = self.select_enabled::<C>(catalog, index)?;
		let name = hang::catalog::Reference::track(config, name).to_string();
		// Consume with the container the catalog actually advertises (Legacy / Cmaf / Loc)
		// instead of assuming Legacy, otherwise CMAF/fMP4 sources (e.g. ffmpeg moqenc,
		// browser @moq/publish) are misread as raw frames.
		let container = moq_mux::catalog::hang::Wire::try_from(config)?;
		let playout = moq_mux::container::Playout::new(delay, config.warmup());
		// The rendition may live in a sibling broadcast, so resolve its reference rather than
		// assuming the catalog's own broadcast serves the track.
		let reference = config.broadcast().cloned();
		let broadcast = consume.broadcast.clone();
		let origin = consume.origin.clone();
		let driver = origin.as_ref().map(|origin| origin.driver.clone()).unwrap_or_default();

		// `subscribe` blocks on SUBSCRIBE_OK, so run it inside the task.
		self.track_task.spawn(
			on_read,
			|state| &mut state.consume.track_task,
			|mut close| async move {
				driver
					.watch(async move {
						// The publisher must retain the history the decoder needs too.
						let mut range = moq_net::track::Range::ALL.with_priority(C::PRIORITY);
						if ascending(delay) {
							range.order = moq_net::track::Order::Ascending;
						}
						let subscription = playout.subscription(range.into());
						// Resolving a sibling broadcast can wait too, so the close races both steps.
						let setup = async {
							let binding = resolve(broadcast, origin, reference)?;
							Self::subscribe_bound(&binding, &name, subscription).await
						};
						let Some(track) = Self::until_closed(&mut close, setup).await? else {
							return Ok(());
						};
						let track = playout.consumer(track, container);
						Self::run_track(on_read, track, close).await
					})
					.await
			},
		)
	}

	async fn run_track(
		callback: OnStatus,
		mut track: moq_mux::container::Consumer<moq_mux::catalog::hang::Wire>,
		mut close: oneshot::Receiver<()>,
	) -> Result<(), Error> {
		loop {
			// `biased` so a pending close always wins over a ready frame.
			let read = tokio::select! {
				biased;
				_ = &mut close => return Ok(()),
				read = track.read() => match read? {
					Some(moq_mux::container::Read::Frame { frame, .. }) => {
						let timestamp = frame.timestamp;
						Read::Frame(Timed::new(frame, timestamp))
					}
					Some(moq_mux::container::Read::Gap { timestamp, duration, .. }) => Read::gap(timestamp, duration)?,
					Some(moq_mux::container::Read::End { end, .. }) => Read::end(end),
					// A read kind the C API can't express carries no media: read past it.
					Some(_) => continue,
					None => return Ok(()),
				},
			};

			// Hold the lock only to buffer the read; release it before the callback.
			let frame_id = State::lock().consume.reads.insert(read)?;
			callback.call(Ok(frame_id));
		}
	}

	pub fn track_close(&mut self, track: Id) -> Result<(), Error> {
		self.track_task.close(track, Error::TrackNotFound)
	}

	/// Read the tagged media item; payload pointers borrow it until [`Self::read_free`].
	pub fn read(&self, id: Id) -> Result<crate::moq_media_read, Error> {
		let read = self.reads.get(id).ok_or(Error::FrameNotFound)?;
		let (kind, gap, end) = read.info();
		let frame = match read {
			Read::Frame(f) => moq_frame {
				payload: f.item.payload.as_ptr(),
				payload_size: f.item.payload.len(),
				timestamp: f.timestamp(),
				keyframe: f.item.keyframe,
			},
			_ => moq_frame {
				payload: std::ptr::null(),
				payload_size: 0,
				timestamp: std::ptr::null(),
				keyframe: false,
			},
		};
		Ok(crate::moq_media_read { kind, frame, gap, end })
	}

	pub fn read_free(&mut self, frame: Id) -> Result<(), Error> {
		self.reads.remove(frame).ok_or(Error::FrameNotFound)?;
		Ok(())
	}

	pub fn close(&mut self, consume: Id) -> Result<(), Error> {
		self.broadcast.remove(consume).ok_or(Error::BroadcastNotFound)?;
		Ok(())
	}

	/// Subscribe to `name`, waiting for SUBSCRIBE_OK.
	async fn subscribe(
		broadcast: &moq_net::broadcast::Consumer,
		name: &str,
		subscription: impl Into<Option<moq_net::track::Subscription>>,
	) -> Result<moq_net::track::Subscriber, Error> {
		Ok(broadcast.track(name)?.subscribe(subscription).await?)
	}

	/// [`subscribe`](Self::subscribe) through `binding`, which follows a cold on-demand claim
	/// onto its job.
	async fn subscribe_bound(
		binding: &moq_mux::Binding,
		name: &str,
		subscription: impl Into<Option<moq_net::track::Subscription>>,
	) -> Result<moq_net::track::Subscriber, Error> {
		match binding.subscribe(name, subscription).await {
			Ok((_, subscriber)) => Ok(subscriber),
			// A lost track keeps its protocol code, as a direct subscription's did.
			Err(moq_mux::Error::Moq(err)) => Err(Error::Moq(err)),
			Err(err) => Err(err.into()),
		}
	}

	/// Run a consumer's `setup`, or return `None` once `close` fires first.
	///
	/// A publisher can leave SUBSCRIBE_OK pending forever, so a cancel must not wait on it.
	/// `close` is left unpolled once it fires, since a oneshot panics if polled again.
	pub(crate) async fn until_closed<T>(
		close: &mut oneshot::Receiver<()>,
		setup: impl Future<Output = Result<T, Error>>,
	) -> Result<Option<T>, Error> {
		tokio::select! {
			biased;
			_ = close => Ok(None),
			res = setup => res.map(Some),
		}
	}

	/// Subscribe to a raw track by name, delivering each frame's payload as-is.
	///
	/// No catalog lookup or container parsing. This is the moq-net primitive for
	/// non-media tracks. `on_read` is called with a read ID for each frame, in start
	/// order, and for each gap the reader read past. Reads must be released with
	/// [`Self::raw_read_free`].
	pub fn raw_track(
		&mut self,
		broadcast: Id,
		name: &str,
		subscription: RawSubscription,
		on_read: OnStatus,
	) -> Result<Id, Error> {
		let context = self.broadcast.get(broadcast).ok_or(Error::BroadcastNotFound)?;
		let driver = context
			.origin
			.as_ref()
			.map(|origin| origin.driver.clone())
			.unwrap_or_default();
		let broadcast = context.broadcast.clone();
		let name = name.to_string();

		let (task, mut close) = Task::new(on_read);
		let control = RawControl::Pending(None);
		let id = self.raw_task.insert(RawTaskEntry {
			task,
			control,
			alive: kio::Producer::new(()),
		})?;

		// `subscribe` blocks on SUBSCRIBE_OK, so run it inside the task.
		tokio::spawn(async move {
			let res = crate::ffi::run(driver.watch(async move {
				// Subscribed with the raw preferences from the start: an update that changes the
				// minimum delay doesn't place a range that already resolved (see [`Join::update`]).
				let (subscription, delay) = Self::raw_delay(subscription);
				let subscribe = Self::subscribe(&broadcast, &name, join::subscription(delay, subscription));
				let Some(track) = Self::until_closed(&mut close, subscribe).await? else {
					return Ok(());
				};
				let track = track.ordered();
				let (join, keeper) = Join::new(track.control(), delay);
				let join = Arc::new(join);
				// Go live under the lock, so no later update lands before the pending one.
				if let Some(entry) = State::lock().consume.raw_task.get_mut(id) {
					entry.control.join(join.clone())?;
				}
				keeper.beside(Self::run_raw(on_read, &join, track, close)).await
			}))
			.await;

			// Deliver one final terminal callback (code <= 0), then drop the entry.
			// Pull it out from under the lock so the callback never runs while held.
			let entry = State::lock().consume.raw_task.remove(id);
			if let Some(entry) = entry {
				entry.task.callback.call(res);
			}
		});

		Ok(id)
	}

	/// The caller's preferences, joining live at the latest group without a stated minimum.
	#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
	fn raw_delay(subscription: RawSubscription) -> (moq_net::track::Subscription, moq_mux::container::Delay) {
		let (subscription, delay) = subscription.unwrap_or_else(|| {
			(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]),
				Default::default(),
			)
		});
		(subscription, delay.with_min(delay.min.unwrap_or_default()))
	}

	/// Deliver `track` to `callback`, but for a gap before its first group that `join` never asked for.
	async fn run_raw(
		callback: OnStatus,
		join: &Join,
		mut track: moq_net::track::Ordered,
		mut close: oneshot::Receiver<()>,
	) -> Result<(), Error> {
		// Deliver every frame in start order, reading all frames within each
		// group rather than the one-frame-per-group convenience. This is the
		// "raw track contents" model: the consumer sees exactly what the
		// producer wrote, regardless of how it was grouped. A group read past, skipped
		// or failed partway, arrives as a gap, and only the track's own end ends this.
		//
		// `close` is a oneshot that panics if polled after completion, so a `Stop`
		// must unwind the whole task rather than fall through to the outer loop.
		let mut started = false;
		let mut latest = None;
		loop {
			let item = match kio::wait(|waiter| -> Poll<Result<RawStep<moq_net::track::Item>, Error>> {
				if Pin::new(&mut close).poll(&mut waiter.context()).is_ready() {
					return Poll::Ready(Ok(RawStep::Stop));
				}
				let item = track.poll_next_item(waiter);
				// Read first, which resolves the ranges an update asked.
				if join.starting() {
					if let Poll::Ready(Some(largest)) = track.poll_largest(waiter) {
						latest = Some(largest.group);
					}
					join.start(track.floor(), latest);
				}
				Poll::Ready(Ok(match ready!(item)? {
					Some(item) => RawStep::Item(item),
					None => RawStep::End,
				}))
			})
			.await?
			{
				RawStep::Item(item) => item,
				// Track finished or the consumer was closed: nothing left to deliver.
				RawStep::End | RawStep::Stop => return Ok(()),
			};

			match item {
				moq_net::track::Item::Group(mut group) => {
					started = true;
					if Self::run_group(callback, &mut group, &mut close).await? {
						return Ok(());
					}
				}
				moq_net::track::Item::Gap { range, .. } if !started && !join.asks(&range) => {}
				moq_net::track::Item::Gap { range, error, .. } => {
					Self::deliver_raw(callback, RawRead::Gap(RawGap::new(range, error)))?;
				}
				// An item this version does not know is nothing to deliver.
				_ => {}
			}
		}
	}

	/// Deliver every frame of `group` in order, then a gap if it failed, returning whether
	/// `close` fired.
	///
	/// `close` is a oneshot that panics if polled after completion, so a `true` must unwind
	/// the whole task.
	async fn run_group(
		callback: OnStatus,
		group: &mut moq_net::group::Consumer,
		close: &mut oneshot::Receiver<()>,
	) -> Result<bool, Error> {
		loop {
			let read = match kio::wait(|waiter| -> Poll<RawStep<RawRead>> {
				if Pin::new(&mut *close).poll(&mut waiter.context()).is_ready() {
					return Poll::Ready(RawStep::Stop);
				}
				Poll::Ready(match ready!(group.poll_read_frame(waiter)) {
					Ok(Some(frame)) => RawStep::Item(RawRead::Frame(Timed::new(frame.payload, frame.timestamp))),
					Ok(None) => RawStep::End,
					// A failed group is that group's gap, whatever it failed with.
					Err(err) => RawStep::Item(RawRead::Gap(RawGap::failed(group, err))),
				})
			})
			.await
			{
				RawStep::Item(read) => read,
				// Group read to its end.
				RawStep::End => return Ok(false),
				// Consumer closed mid-group: terminate without touching `close` again.
				RawStep::Stop => return Ok(true),
			};

			let gap = matches!(read, RawRead::Gap(_));
			Self::deliver_raw(callback, read)?;
			if gap {
				return Ok(false);
			}
		}
	}

	/// Buffer a raw read and hand its ID to C, holding the lock only to buffer it.
	fn deliver_raw(callback: OnStatus, read: RawRead) -> Result<(), Error> {
		let id = State::lock().consume.raw_read.insert(read)?;
		callback.call(Ok(id));
		Ok(())
	}

	pub fn raw_track_update(&mut self, track: Id, subscription: RawSubscription) -> Result<(), Error> {
		let entry = self.raw_task.get_mut(track).ok_or(Error::TrackNotFound)?;
		entry.control.update(subscription)
	}

	/// Ask a raw track's publisher for a new group, calling `on_refresh` once:
	/// [`crate::moq_refresh::MOQ_REFRESH_SENT`] once the request is sent or needs no sending,
	/// `0` once cancelled or the subscription ended first, or negative once the track aborted.
	///
	/// A subscription still waiting on SUBSCRIBE_OK has nothing to send: its first group is
	/// already asked for.
	pub fn raw_track_refresh(&mut self, track: Id, on_refresh: OnStatus) -> Result<Id, Error> {
		let entry = self.raw_task.get(track).ok_or(Error::TrackNotFound)?;
		let refreshing = match &entry.control {
			RawControl::Live(join) => Some(join.control().refresh()),
			RawControl::Pending(_) => None,
		};
		let alive = entry.alive.consume();
		let (task, close) = Task::new(on_refresh);
		let id = self.raw_refresh.insert(task)?;
		tokio::spawn(async move {
			let sent = crate::moq_refresh::MOQ_REFRESH_SENT as i32;
			let res = crate::ffi::run(async move {
				let Some(refreshing) = refreshing else {
					return Ok(sent);
				};
				tokio::select! {
					biased;
					// Dropping `refreshing` withdraws a request not yet sent.
					_ = close => Ok(0),
					// Ahead of `alive`, so a track that aborted reports why rather than `0`.
					res = refreshing => match res {
						Ok(()) => Ok(sent),
						// The track ended without an abort.
						Err(moq_net::Error::Dropped) => Ok(0),
						Err(err) => Err(err.into()),
					},
					_ = alive.closed() => Ok(0),
				}
			})
			.await;
			// Pull the entry out from under the lock so the callback never runs while held.
			let entry = State::lock().consume.raw_refresh.remove(id);
			if let Some(entry) = entry {
				entry.callback.call(res);
			}
		});
		Ok(id)
	}

	/// Withdraw a raw track refresh not yet sent. Its task still delivers its callback.
	pub fn raw_track_refresh_close(&mut self, refresh: Id) -> Result<(), Error> {
		self.raw_refresh
			.get_mut(refresh)
			.ok_or(Error::NotFound)?
			.close(Error::NotFound)
	}

	pub fn raw_track_close(&mut self, track: Id) -> Result<(), Error> {
		self.raw_task
			.get_mut(track)
			.ok_or(Error::TrackNotFound)?
			.task
			.close(Error::TrackNotFound)
	}

	/// Fill `dst` with a raw frame or gap. Its pointers are valid until the read is released
	/// with [`Self::raw_read_free`].
	pub fn raw_read(&self, read: Id) -> Result<moq_raw_read, Error> {
		Ok(match self.raw_read.get(read).ok_or(Error::FrameNotFound)? {
			RawRead::Frame(frame) => moq_raw_read {
				kind: moq_raw_read_kind::MOQ_RAW_READ_FRAME,
				frame: moq_frame {
					payload: frame.item.as_ptr(),
					payload_size: frame.item.len(),
					timestamp: frame.timestamp(),
					keyframe: false,
				},
				gap: moq_raw_gap::default(),
			},
			RawRead::Gap(gap) => moq_raw_read {
				kind: moq_raw_read_kind::MOQ_RAW_READ_GAP,
				frame: no_frame(),
				gap: gap.to_c(),
			},
		})
	}

	pub fn raw_read_free(&mut self, read: Id) -> Result<(), Error> {
		self.raw_read.remove(read).ok_or(Error::FrameNotFound)?;
		Ok(())
	}

	/// Subscribe to a track's metadata by name, delivering each frame's header alone, group by
	/// group in start order, and a gap for groups it read past, skipped or failed partway, as
	/// [`Self::raw_track`] does, each borrowed for its callback.
	pub fn meta_track(
		&mut self,
		broadcast: Id,
		name: &str,
		subscription: RawSubscription,
		on_read: OnMeta,
	) -> Result<Id, Error> {
		let context = self.broadcast.get(broadcast).ok_or(Error::BroadcastNotFound)?;
		let driver = context
			.origin
			.as_ref()
			.map(|origin| origin.driver.clone())
			.unwrap_or_default();
		let broadcast = context.broadcast.clone();
		let name = name.to_string();

		let (task, mut close) = Task::new(on_read);
		let id = self.meta_task.insert(RawTaskEntry {
			task,
			control: RawControl::Pending(None),
			alive: kio::Producer::new(()),
		})?;

		tokio::spawn(async move {
			let res = crate::ffi::run(driver.watch(async move {
				let (subscription, delay) = Self::raw_delay(subscription);
				let subscribe = async {
					let subscription = join::subscription(delay, subscription);
					Ok::<_, Error>(broadcast.meta(&name)?.subscribe(subscription).await?)
				};
				let Some(track) = Self::until_closed(&mut close, subscribe).await? else {
					return Ok(());
				};
				let (join, keeper) = Join::new(track.control(), delay);
				let join = Arc::new(join);
				// Go live under the lock, so no later update lands before the pending one.
				if let Some(entry) = State::lock().consume.meta_task.get_mut(id) {
					entry.control.join(join.clone())?;
				}
				keeper
					.beside(Self::run_meta(on_read, &join, track.ordered(), close))
					.await
			}))
			.await;

			// Deliver one final terminal callback (code <= 0), then drop the entry.
			let entry = State::lock().consume.meta_task.remove(id);
			if let Some(entry) = entry {
				entry.task.callback.terminal(res);
			}
		});

		Ok(id)
	}

	/// Deliver `track` to `callback`, but for a gap before its first group that `join` never asked for.
	async fn run_meta(
		callback: OnMeta,
		join: &Join,
		mut track: moq_net::meta::Ordered,
		mut close: oneshot::Receiver<()>,
	) -> Result<(), Error> {
		// Deliver every header in start order, as `run_raw` delivers frames: a group read past,
		// skipped or failed partway, arrives as a gap, and only the track's own end ends this.
		//
		// `close` is a oneshot that panics if polled after completion, so a `Stop` must unwind
		// the whole task rather than fall through to the outer loop.
		let mut started = false;
		loop {
			let item = match kio::wait(|waiter| -> Poll<Result<RawStep<moq_net::meta::Item>, Error>> {
				if Pin::new(&mut close).poll(&mut waiter.context()).is_ready() {
					return Poll::Ready(Ok(RawStep::Stop));
				}
				Poll::Ready(Ok(match ready!(track.poll_next_item(waiter))? {
					Some(item) => RawStep::Item(item),
					None => RawStep::End,
				}))
			})
			.await?
			{
				RawStep::Item(item) => item,
				RawStep::End | RawStep::Stop => return Ok(()),
			};

			let mut group = match item {
				moq_net::meta::Item::Group(group) => group,
				moq_net::meta::Item::Gap { range, .. } if !started && !join.asks(&range) => continue,
				moq_net::meta::Item::Gap { range, error, .. } => {
					let gap = RawGap::new(range, error);
					callback.read(&moq_meta_read {
						kind: moq_raw_read_kind::MOQ_RAW_READ_GAP,
						header: moq_header::default(),
						gap: gap.to_c(),
					});
					continue;
				}
				// An item this version does not know is nothing to deliver.
				_ => continue,
			};
			started = true;
			// Read in start order, the first group is where the join started.
			join.start(Some(group.start), Some(group.start));

			loop {
				let header = match kio::wait(|waiter| -> Poll<RawStep<moq_net::Result<moq_net::frame::Info>>> {
					if Pin::new(&mut close).poll(&mut waiter.context()).is_ready() {
						return Poll::Ready(RawStep::Stop);
					}
					Poll::Ready(match ready!(group.poll_next_header(waiter)) {
						Ok(Some(header)) => RawStep::Item(Ok(header)),
						Ok(None) => RawStep::End,
						Err(err) => RawStep::Item(Err(err)),
					})
				})
				.await
				{
					RawStep::Item(header) => header,
					RawStep::End => break,
					RawStep::Stop => return Ok(()),
				};

				let read = match header {
					Ok(header) => moq_meta_read {
						kind: moq_raw_read_kind::MOQ_RAW_READ_FRAME,
						header: moq_header {
							group: group.start,
							frame: group.index() - 1,
							size: header.size,
							timestamp: header.timestamp.into(),
						},
						gap: moq_raw_gap::default(),
					},
					// A failed group is that group's gap, whatever it failed with.
					Err(err) => {
						let gap = RawGap::failed(&group, err);
						callback.read(&moq_meta_read {
							kind: moq_raw_read_kind::MOQ_RAW_READ_GAP,
							header: moq_header::default(),
							gap: gap.to_c(),
						});
						break;
					}
				};
				callback.read(&read);
			}
		}
	}

	pub fn meta_track_update(&mut self, meta: Id, subscription: RawSubscription) -> Result<(), Error> {
		let entry = self.meta_task.get_mut(meta).ok_or(Error::TrackNotFound)?;
		entry.control.update(subscription)
	}

	pub fn meta_track_close(&mut self, meta: Id) -> Result<(), Error> {
		self.meta_task
			.get_mut(meta)
			.ok_or(Error::TrackNotFound)?
			.task
			.close(Error::TrackNotFound)
	}

	/// Subscribe to a live datagram track by name.
	///
	/// Parallel to [`Self::raw_track`], but delivers datagrams instead of frames.
	/// `on_datagram` is called with a datagram ID for each datagram in arrival order;
	/// each must be released with [`Self::datagram_close`].
	pub fn datagram_track(
		&mut self,
		broadcast: Id,
		name: &str,
		priority: i8,
		on_datagram: OnStatus,
	) -> Result<Id, Error> {
		let context = self.broadcast.get(broadcast).ok_or(Error::BroadcastNotFound)?;
		let driver = context
			.origin
			.as_ref()
			.map(|origin| origin.driver.clone())
			.unwrap_or_default();
		let broadcast = context.broadcast.clone();
		let name = name.to_string();

		let mut datagrams = broadcast.datagrams(&name)?;
		datagrams.set_priority(priority);
		let track = crate::state::Shared::new(datagrams);
		let (task, close) = Task::new(on_datagram);
		let id = self.datagram_task.insert(DatagramTaskEntry {
			task,
			track: track.clone(),
		})?;
		tokio::spawn(async move {
			let res = crate::ffi::run(driver.watch(Self::run_datagrams(on_datagram, track, close))).await;
			let entry = State::lock().consume.datagram_task.remove(id);
			if let Some(DatagramTaskEntry { task, track }) = entry {
				drop(track);
				task.callback.call(res);
			}
		});
		Ok(id)
	}

	async fn run_datagrams(
		callback: OnStatus,
		track: crate::state::Shared<moq_net::datagram::Consumer>,
		mut close: oneshot::Receiver<()>,
	) -> Result<(), Error> {
		loop {
			// `biased` so a pending close always wins over a ready datagram.
			let datagram = tokio::select! {
				biased;
				_ = &mut close => return Ok(()),
				datagram = kio::wait(|waiter| {
					let mut guard = track.lock();
					match guard.as_mut() {
						Some(track) => track.poll_recv(waiter),
						None => Poll::Ready(Err(moq_net::Error::Closed)),
					}
				}) => match datagram? {
					Some(datagram) => datagram,
					None => return Ok(()),
				},
			};

			// Hold the lock only to buffer the datagram; release it before the callback.
			let timestamp = datagram.timestamp;
			let id = State::lock().consume.datagram.insert(Timed::new(datagram, timestamp))?;
			callback.call(Ok(id));
		}
	}

	pub fn datagram_track_close(&mut self, track: Id) -> Result<(), Error> {
		self.datagram_task
			.get_mut(track)
			.ok_or(Error::TrackNotFound)?
			.task
			.close(Error::TrackNotFound)
	}

	pub fn datagram_track_priority(&mut self, id: Id, priority: i8) -> Result<(), Error> {
		let entry = self.datagram_task.get(id).ok_or(Error::TrackNotFound)?;
		entry
			.track
			.lock()
			.as_mut()
			.ok_or(Error::TrackNotFound)?
			.set_priority(priority);
		Ok(())
	}

	pub fn datagram_track_info(&self, id: Id) -> Result<Option<moq_net::datagram::Info>, Error> {
		let entry = self.datagram_task.get(id).ok_or(Error::TrackNotFound)?;
		let guard = entry.track.lock();
		let track = guard.as_ref().ok_or(Error::TrackNotFound)?;
		match track.poll_info(&kio::Waiter::noop()) {
			Poll::Ready(info) => Ok(Some(info?)),
			Poll::Pending => Ok(None),
		}
	}

	/// Fill `dst` with a datagram's payload and timestamp. The pointer is
	/// valid until the datagram is released with [`Self::datagram_close`].
	pub fn datagram(&self, datagram: Id, dst: &mut moq_datagram) -> Result<(), Error> {
		let value = self.datagram.get(datagram).ok_or(Error::FrameNotFound)?;

		*dst = moq_datagram {
			payload: value.item.payload.as_ptr(),
			payload_size: value.item.payload.len(),
			timestamp: value.timestamp(),
		};

		Ok(())
	}

	pub fn datagram_close(&mut self, datagram: Id) -> Result<(), Error> {
		self.datagram.remove(datagram).ok_or(Error::FrameNotFound)?;
		Ok(())
	}

	/// Subscribe to a JSON snapshot track (lossy latest-value) by name.
	///
	/// `on_value` is called with a value ID for each state, in order; a group superseded by a
	/// newer one before it is read is skipped. Values must be released with
	/// [`Self::json_value_close`].
	pub fn json_snapshot(&mut self, broadcast: Id, name: &str, on_value: OnStatus) -> Result<Id, Error> {
		let context = self.broadcast.get(broadcast).ok_or(Error::BroadcastNotFound)?;
		let driver = context
			.origin
			.as_ref()
			.map(|origin| origin.driver.clone())
			.unwrap_or_default();
		let broadcast = context.broadcast.clone();
		let name = name.to_string();

		// Reads wait on SUBSCRIBE_OK, so run them inside the task.
		self.json_task.spawn(
			on_value,
			|state| &mut state.consume.json_task,
			|close| async move {
				driver
					.watch(async move {
						// The consumer subscribes itself; `run_json_snapshot` keeps a close ahead of
						// a SUBSCRIBE_OK that never comes.
						let consumer = moq_json::snapshot::Consumer::<serde_json::Value>::new(
							broadcast.track(&name)?,
							Default::default(),
						);
						Self::run_json_snapshot(on_value, consumer, close).await
					})
					.await
			},
		)
	}

	async fn run_json_snapshot(
		callback: OnStatus,
		mut consumer: moq_json::snapshot::Consumer<serde_json::Value>,
		mut close: oneshot::Receiver<()>,
	) -> Result<(), Error> {
		loop {
			// `biased` so a pending close always wins over a ready value.
			let value = tokio::select! {
				biased;
				_ = &mut close => return Ok(()),
				next = consumer.next() => match next? {
					Some(value) => value,
					None => return Ok(()),
				},
			};

			// Serialize before locking, hold the lock only to buffer the value, and release it
			// before the callback.
			let value = json_value(value)?;
			let value_id = State::lock().consume.json_value.insert(value)?;
			callback.call(Ok(value_id));
		}
	}

	/// Subscribe to a JSON stream track (lossless append-log) by name.
	///
	/// `on_value` is called with a value ID for each record, in order. Values must be released
	/// with [`Self::json_value_close`].
	pub fn json_stream(&mut self, broadcast: Id, name: &str, on_value: OnStatus) -> Result<Id, Error> {
		let context = self.broadcast.get(broadcast).ok_or(Error::BroadcastNotFound)?;
		let driver = context
			.origin
			.as_ref()
			.map(|origin| origin.driver.clone())
			.unwrap_or_default();
		let broadcast = context.broadcast.clone();
		let name = name.to_string();

		// `subscribe` blocks on SUBSCRIBE_OK, so run it inside the task.
		self.json_task.spawn(
			on_value,
			|state| &mut state.consume.json_task,
			|mut close| async move {
				driver
					.watch(async move {
						let Some(track) =
							Self::until_closed(&mut close, Self::subscribe(&broadcast, &name, None)).await?
						else {
							return Ok(());
						};
						let consumer = moq_json::stream::Consumer::<serde_json::Value>::new(track, Default::default());
						Self::run_json_stream(on_value, consumer, close).await
					})
					.await
			},
		)
	}

	async fn run_json_stream(
		callback: OnStatus,
		mut consumer: moq_json::stream::Consumer<serde_json::Value>,
		mut close: oneshot::Receiver<()>,
	) -> Result<(), Error> {
		loop {
			// `biased` so a pending close always wins over a ready record.
			let value = tokio::select! {
				biased;
				_ = &mut close => return Ok(()),
				next = consumer.next() => match next? {
					Some(value) => value,
					None => return Ok(()),
				},
			};

			let value = json_value(value)?;
			let value_id = State::lock().consume.json_value.insert(value)?;
			callback.call(Ok(value_id));
		}
	}

	/// Subscribe to a JSON window track by name.
	///
	/// `on_event` is called with an event ID for each push, pop, and skip, in order. Events must be
	/// released with [`Self::json_window_event_close`].
	pub fn json_window(&mut self, broadcast: Id, name: &str, on_event: OnStatus) -> Result<Id, Error> {
		let context = self.broadcast.get(broadcast).ok_or(Error::BroadcastNotFound)?;
		let driver = context
			.origin
			.as_ref()
			.map(|origin| origin.driver.clone())
			.unwrap_or_default();
		let broadcast = context.broadcast.clone();
		let name = name.to_string();

		// `subscribe` blocks on SUBSCRIBE_OK, so run it inside the task.
		self.json_task.spawn(
			on_event,
			|state| &mut state.consume.json_task,
			|mut close| async move {
				driver
					.watch(async move {
						let Some(track) =
							Self::until_closed(&mut close, Self::subscribe(&broadcast, &name, None)).await?
						else {
							return Ok(());
						};
						let consumer = moq_json::window::Consumer::<serde_json::Value>::new(track, Default::default());
						Self::run_json_window(on_event, consumer, close).await
					})
					.await
			},
		)
	}

	async fn run_json_window(
		callback: OnStatus,
		mut consumer: moq_json::window::Consumer<serde_json::Value>,
		mut close: oneshot::Receiver<()>,
	) -> Result<(), Error> {
		use moq_json::{Timed, window::Event};

		// C gets one callback per record. Check for cancellation between them too.
		let mut checkpoint = None;
		loop {
			// `biased` so a pending close always wins over a ready event.
			let event = tokio::select! {
				biased;
				_ = &mut close => return Ok(()),
				next = async {
					if let Some(batch) = &mut checkpoint {
						if let Some(event) = Iterator::next(batch) {
							return Ok(Some(event));
						}
						checkpoint = None;
					}
					consumer.next().await
				} => match next? {
					Some(event) => event,
					None => return Ok(()),
				},
			};

			if let Event::Checkpoint { index, records } = event.value {
				checkpoint = Some(
					(index..)
						.zip(records)
						.map(move |(index, value)| Timed::new(Event::Push { index, value }, event.at)),
				);
				continue;
			}
			let event = JsonWindowEvent::new(event)?;
			let event_id = State::lock().consume.json_window_event.insert(event)?;
			callback.call(Ok(event_id));
		}
	}

	/// Signal a JSON consumer task (snapshot, stream, or window) to stop. The task still delivers one
	/// final terminal callback and then removes itself, so `user_data` stays valid until then.
	pub fn json_close(&mut self, task: Id) -> Result<(), Error> {
		self.json_task.close(task, Error::TrackNotFound)
	}

	/// Fill `dst` with a JSON value delivered via a consumer callback. The pointer is valid
	/// until the value is released with [`Self::json_value_close`].
	pub fn json_value(&self, value: Id, dst: &mut moq_json_value) -> Result<(), Error> {
		let value = self.json_value.get(value).ok_or(Error::FrameNotFound)?;

		*dst = moq_json_value {
			json: value.item.as_ptr() as *const c_char,
			json_len: value.item.len(),
			timestamp: value.timestamp(),
		};

		Ok(())
	}

	/// Release a JSON value and clean up its resources.
	pub fn json_value_close(&mut self, value: Id) -> Result<(), Error> {
		self.json_value.remove(value).ok_or(Error::FrameNotFound)?;
		Ok(())
	}

	/// Fill `dst` with a JSON window event delivered via a consumer callback. The pointer is valid
	/// until the event is released with [`Self::json_window_event_close`].
	pub fn json_window_event(&self, event: Id, dst: &mut moq_json_window_event) -> Result<(), Error> {
		let event = self.json_window_event.get(event).ok_or(Error::FrameNotFound)?;
		let (json, json_len) = match &event.item.json {
			Some(json) => (json.as_ptr() as *const c_char, json.len()),
			None => (std::ptr::null(), 0),
		};

		*dst = moq_json_window_event {
			kind: event.item.kind,
			start: event.item.range.start,
			end: event.item.range.end,
			json,
			json_len,
			timestamp: event.timestamp(),
		};

		Ok(())
	}

	/// Release a JSON window event and clean up its resources.
	pub fn json_window_event_close(&mut self, event: Id) -> Result<(), Error> {
		self.json_window_event.remove(event).ok_or(Error::FrameNotFound)?;
		Ok(())
	}

	/// Look up a video or audio rendition by catalog index, mirroring the selection in [`Self::media`].
	pub fn rendition<C: Media>(&self, catalog: Id, index: usize) -> Result<Rendition<C>, Error> {
		let (consume, name, config) = self.select_enabled(catalog, index)?;
		Ok(consume.rendition(name, config))
	}

	/// [`Self::select`], refusing a disabled rendition with [`Error::NotFound`]: no frames are coming.
	fn select_enabled<C: Media>(&self, catalog: Id, index: usize) -> Result<(&ConsumeCatalog, &String, &C), Error> {
		let selected = self.select::<C>(catalog, index)?;
		if !selected.2.enabled() {
			return Err(Error::NotFound);
		}
		Ok(selected)
	}

	/// A catalog and its rendition at `index`, in catalog order.
	fn select<C: Media>(&self, catalog: Id, index: usize) -> Result<(&ConsumeCatalog, &String, &C), Error> {
		let consume = self.catalog.get(catalog).ok_or(Error::CatalogNotFound)?;
		let (name, config) = C::renditions(&consume.catalog)
			.iter()
			.nth(index)
			.ok_or(Error::NoIndex)?;
		Ok((consume, name, config))
	}
}

/// A catalog duration in microseconds, saturating; zero when absent.
fn micros(duration: Option<Duration>) -> u64 {
	duration.map_or(0, |duration| duration.as_micros().try_into().unwrap_or(u64::MAX))
}

#[cfg(test)]
mod supervision_tests {
	use super::*;

	#[tokio::test]
	async fn a_decoded_rendition_watches_the_origin_that_named_it() {
		let (origin, driver, trigger) = crate::ffi::panicking_origin();
		let broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = moq_mux::catalog::hang::Catalog::<moq_mux::catalog::hang::Extra>::default();
		catalog.audio.renditions.insert(
			"audio".into(),
			hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
		);
		let mut consume = Consume::default();
		let id = consume
			.catalog
			.insert(ConsumeCatalog {
				broadcast: broadcast.consume(),
				origin: Some(crate::origin::Consumer {
					inner: origin.consume(),
					driver: driver.clone(),
				}),
				catalog,
				timestamp: moq_timestamp::default(),
				audio_codec: Vec::new(),
				video_codec: Vec::new(),
				audio_ref: Vec::new(),
				video_ref: Vec::new(),
				sections: Vec::new(),
			})
			.unwrap();
		let rendition = consume.rendition::<hang::catalog::AudioConfig>(id, 0).unwrap();
		*trigger
			.write()
			.unwrap_or_else(|_| unreachable!("test keeps its panic trigger open")) = true;
		assert!(matches!(driver.finished().await, Err(Error::Panic)));
		let result = rendition.driver.check();
		assert!(matches!(result, Err(Error::Panic)), "{result:?}");
	}
}

#[cfg(test)]
mod rendition_tests {
	use super::*;

	/// A decoder refuses a disabled rendition, as a track consumer does: no frames are coming.
	#[test]
	fn a_disabled_rendition_is_not_decoded() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let mut catalog = moq_mux::catalog::hang::Catalog::<moq_mux::catalog::hang::Extra>::default();
		let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		audio.enabled = false;
		catalog.audio.renditions.insert("audio".into(), audio);
		let mut consume = Consume::default();
		let id = consume
			.catalog
			.insert(ConsumeCatalog {
				broadcast: broadcast.consume(),
				origin: None,
				catalog,
				timestamp: moq_timestamp::default(),
				audio_codec: Vec::new(),
				video_codec: Vec::new(),
				audio_ref: Vec::new(),
				video_ref: Vec::new(),
				sections: Vec::new(),
			})
			.unwrap();
		let result = consume.rendition::<hang::catalog::AudioConfig>(id, 0);
		assert!(matches!(result, Err(Error::NotFound)));
	}
}

/// A group created through `track`, whose first frame is `payload` at `at`, in the hang
/// `legacy` container.
#[cfg(test)]
fn legacy_group(
	track: &moq_net::track::Requests,
	at: moq_net::Timestamp,
	payload: bytes::Bytes,
) -> moq_net::group::Producer {
	let mut encoded = bytes::BytesMut::new();
	hang::container::Frame { timestamp: at, payload }
		.encode(&mut encoded)
		.unwrap();
	track
		.create_group(moq_net::frame::Frame::new(at, encoded.freeze()))
		.unwrap()
}

#[cfg(test)]
mod read_tests {
	use super::*;

	extern "C" fn received(data: *mut std::ffi::c_void, code: i32) {
		// The vector is held until run_track completes on this thread.
		unsafe { &mut *data.cast::<Vec<i32>>() }.push(code);
	}

	#[tokio::test(start_paused = true)]
	async fn encoded_media_c_reads_preserve_breaks_and_ownership() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast
			.create_track("encoded", hang::container::track_info(0))
			.unwrap();
		let format = || moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio);
		let consumer = moq_mux::container::Consumer::new(
			track.subscribe(
				moq_net::track::Subscription::default()
					.with_ranges([moq_net::track::Range::from(moq_net::track::Start::LATEST)]),
			),
			format(),
		);
		let timestamp = |us| moq_net::Timestamp::from_micros(us).unwrap();
		// Created, so the keys between the groups stay owed: a break, not a skip.
		let requests = track.requests();
		let write = |us, payload: bytes::Bytes| legacy_group(&requests, timestamp(us), payload).finish().unwrap();
		let mut ids = Vec::<i32>::new();
		let callback = unsafe { OnStatus::new((&mut ids as *mut Vec<i32>).cast(), Some(received)) }.unwrap();
		let (_close, closed) = oneshot::channel();
		let mut run = std::pin::pin!(Consume::run_track(callback, consumer, closed));
		write(10_000, bytes::Bytes::from_static(b"encoded"));
		std::future::poll_fn(|cx| {
			assert!(run.as_mut().poll(cx).is_pending());
			Poll::Ready(())
		})
		.await;
		assert_eq!(ids.len(), 1);
		write(20_000, bytes::Bytes::new());
		let _track = track.finish().unwrap();
		run.await.unwrap();
		assert_eq!(ids.len(), 3);
		let micros = |value| moq_timestamp {
			value,
			scale: 1_000_000,
			has_scale: true,
		};
		let mut read = std::mem::MaybeUninit::<crate::moq_media_read>::uninit();
		for (index, id) in ids.into_iter().enumerate() {
			assert!(id > 0);
			assert_eq!(unsafe { crate::moq_consume_read(id as u32, read.as_mut_ptr()) }, 0);
			let read = unsafe { read.assume_init_read() };
			match index {
				0 => {
					assert_eq!(read.kind, crate::moq_decode_read_kind::MOQ_DECODE_READ_FRAME);
					assert_eq!(
						unsafe { std::slice::from_raw_parts(read.frame.payload, read.frame.payload_size) },
						b"encoded"
					);
					assert_eq!(unsafe { *read.frame.timestamp }, micros(10_000));
					assert!(read.frame.keyframe);
					assert_eq!(read.gap.duration_us, 0);
					assert_eq!(read.end, moq_timestamp::default());
				}
				1 => {
					assert_eq!(read.kind, crate::moq_decode_read_kind::MOQ_DECODE_READ_GAP);
					assert_eq!((read.gap.timestamp, read.gap.duration_us), (micros(10_000), 10_000));
					assert!(read.frame.payload.is_null() && read.frame.timestamp.is_null());
					assert_eq!(read.end, moq_timestamp::default());
				}
				2 => {
					assert_eq!(read.kind, crate::moq_decode_read_kind::MOQ_DECODE_READ_END);
					assert_eq!(read.end, micros(20_000));
					assert!(read.frame.payload.is_null());
					assert_eq!(read.gap.duration_us, 0);
				}
				_ => unreachable!(),
			}
			assert_eq!(crate::moq_consume_read_free(id as u32), 0);
			assert!(crate::moq_consume_read_free(id as u32) < 0);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use moq_mux::container::Delay;
	use std::{ffi::c_void, time::Duration};

	struct MediaConsumer {
		_broadcast: moq_net::broadcast::Producer,
		track: moq_net::track::Producer,
		/// Writes groups out of order, as a publisher replaying history does, until released.
		requests: Option<moq_net::track::Requests>,
		task: Id,
		initial: moq_net::track::Subscription,
		reads: Box<kio::Queue<i32>>,
	}

	extern "C" fn on_read(user_data: *mut c_void, code: i32) {
		let reads = unsafe { &*user_data.cast::<kio::Queue<i32>>() }.clone();
		let _ = reads.try_push(code);
	}

	impl MediaConsumer {
		async fn new(warmup: Option<Duration>, delay: Delay) -> Self {
			let broadcast = moq_net::broadcast::Info::new().produce();
			let mut request = broadcast.reserve_track("media").unwrap();
			let mut catalog = moq_mux::catalog::hang::Catalog::default();
			let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
			audio.warmup = warmup;
			catalog.audio.renditions.insert("media".into(), audio);
			let reads = Box::new(kio::Queue::new());
			let callback =
				unsafe { OnStatus::new(std::ptr::from_ref(reads.as_ref()).cast_mut().cast(), Some(on_read)).unwrap() };
			let task = {
				let mut state = State::lock();
				let snapshot = state
					.consume
					.catalog
					.insert(ConsumeCatalog {
						broadcast: broadcast.consume(),
						origin: None,
						catalog,
						timestamp: moq_timestamp::default(),
						audio_codec: Vec::new(),
						video_codec: Vec::new(),
						audio_ref: Vec::new(),
						video_ref: Vec::new(),
						sections: Vec::new(),
					})
					.unwrap();
				// Exercise the shared C media path on this runtime so time stays controlled.
				let task = state
					.consume
					.media::<hang::catalog::AudioConfig>(snapshot, 0, delay, callback)
					.unwrap();
				state.consume.catalog_free(snapshot).unwrap();
				task
			};
			let initial = request.subscription_changed().await.unwrap();
			let track = request.accept(hang::container::track_info(hang::catalog::PRIORITY.audio));
			Self {
				_broadcast: broadcast,
				requests: Some(track.requests()),
				track,
				task,
				initial,
				reads,
			}
		}

		fn write(&mut self, micros: u64) {
			let at = moq_net::Timestamp::from_micros(micros).unwrap();
			legacy_group(self.requests.as_ref().unwrap(), at, bytes::Bytes::from_static(b"frame"))
				.finish()
				.unwrap();
		}

		/// The next frame's timestamp, past any gap between groups.
		async fn frame(&self) -> Option<u128> {
			loop {
				let code = self.reads.pop().await.unwrap();
				assert!(code >= 0, "media consumer failed: {code}");
				if code == 0 {
					return None;
				}
				let mut state = State::lock();
				match state.consume.reads.remove(Id::try_from(code).unwrap()).unwrap() {
					Read::Frame(frame) => return Some(frame.item.timestamp.as_micros().unwrap()),
					Read::Gap(_) => continue,
					Read::End(_) => panic!("expected a frame"),
				}
			}
		}

		async fn cancel(self) {
			State::lock().consume.track_close(self.task).unwrap();
			assert_eq!(self.reads.pop().await.unwrap(), 0);
		}
	}

	/// Warmup changes the first request too, before the container can update it.
	#[tokio::test(start_paused = true)]
	#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
	async fn media_subscription_includes_warmup() {
		for warmup in [None, Some(Duration::ZERO), Some(Duration::from_millis(300))] {
			for max in [
				None,
				Some(Duration::from_millis(200)),
				Some(Duration::MAX - Duration::from_millis(100)),
			] {
				let delay = Delay {
					min: Some(Duration::from_millis(200)),
					max,
				};
				let consumer = MediaConsumer::new(warmup, delay).await;
				let warmup = warmup.unwrap_or_default();
				assert_eq!(
					consumer.initial.ranges,
					// Half a second past the min to fetch its groups, whatever the max.
					[moq_net::track::Range::from(moq_net::track::Start::Live {
						min: None,
						max: Some(Duration::from_millis(700) + warmup),
					})
					.with_priority(hang::catalog::PRIORITY.audio)
					.with_order(moq_net::track::Order::Ascending)]
				);
				consumer.cancel().await;
			}
		}
	}

	/// A newest-first backlog delivered before the first read starts where min plus warmup reach
	/// back to: the warmup keeps the history it needs. A local track owes nothing, so the reader
	/// waits for no group that has not landed (a received copy's owed groups are moq-mux's tests).
	#[tokio::test(start_paused = true)]
	#[expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]
	async fn media_warmup_reaches_history() {
		for warmup in [None, Some(Duration::ZERO), Some(Duration::from_millis(300))] {
			let delay = Delay {
				min: Some(Duration::from_millis(200)),
				max: Some(Duration::from_millis(200)),
			};
			let mut consumer = MediaConsumer::new(warmup, delay).await;
			consumer.write(5_000_000);
			consumer.write(4_700_000);
			consumer.write(4_400_000);
			// Released, so the keys between the groups are skipped rather than awaited.
			consumer.requests = None;
			drop(consumer.track.clone().finish().unwrap());
			let warming = warmup.is_some_and(|warmup| !warmup.is_zero());
			let mut stamps = Vec::new();
			while let Some(stamp) = consumer.frame().await {
				stamps.push(stamp);
			}
			assert_eq!(
				stamps,
				if warming {
					vec![4_400_000, 4_700_000, 5_000_000]
				} else {
					vec![4_700_000, 5_000_000]
				}
			);
		}
	}
}
