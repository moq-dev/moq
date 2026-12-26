//! GObject shell for the moqsink element, on a bare GstElement.
//!
//! Each request pad has its own chain function that writes buffers straight into the moq producers
//! from the streaming thread. There is no intermediate channel and no worker task: `moq_net`'s producer
//! writes are synchronous (an in-memory append, bounded by group eviction), so the streaming thread
//! never blocks on the network. A thin async task only owns connect and the session lifetime. Pads are
//! fully independent: one pad's chain never waits on another's data.
//!
//! Locks are nested in one direction only: GStreamer's stream lock, then the element control, then a
//! pad lifecycle, then an object lock. No path takes the element control while holding a pad lifecycle.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;

use super::listed::{Listed, Watch};
use super::pad::{CapsOutcome, Names, ProducerOptions, PushOutcome, caps_supported};
use super::request_pad::{MoqSinkPad, Notifications, PadLifecycle, Phase};
use super::session::{
	CAT, Completion, CompletionHandle, ConnectionStatus, RUNTIME, ResolvedSettings, Session, SessionRegistration,
	notify, sessions_structure,
};

#[derive(Debug, Clone)]
struct Settings {
	url: Option<String>,
	broadcast: Option<String>,
	connection: crate::connection::Settings,
	linger: Duration,
	cache_expiry: Duration,
}

/// Bounds of the `cache-expiry` property, in milliseconds. The cache rounds every window up to its
/// 100 ms tick, so a shorter value (zero included) would read back as a window that never applies.
/// The ceiling stays below the value the cache reads as "never reclaim".
const CACHE_EXPIRY_MIN_MS: u64 = 100;
const CACHE_EXPIRY_MAX_MS: u64 = 600_000;

impl Default for Settings {
	fn default() -> Self {
		Self {
			url: None,
			broadcast: None,
			connection: Default::default(),
			linger: moq_mux::Linger::DEFAULT,
			cache_expiry: moq_net::cache::DEFAULT_EXPIRY,
		}
	}
}

impl TryFrom<Settings> for ResolvedSettings {
	type Error = anyhow::Error;

	fn try_from(value: Settings) -> Result<Self> {
		let (connect, quic) = value.connection.resolve()?;
		Ok(Self {
			url: url::Url::parse(value.url.as_ref().context("url property is required")?)?,
			broadcast: value
				.broadcast
				.as_ref()
				.context("broadcast property is required")?
				.clone(),
			connect,
			quic,
			cache_expiry: value.cache_expiry,
		})
	}
}

/// Live state for one READY to PAUSED run.
struct State {
	session: Session,
	/// How long a clean end keeps the finished broadcast up before its EOS.
	linger: Duration,
	/// The publication the pads write into now. A flushing restart after its EOS replaces it.
	generation: Generation,
}

/// One publication within a run: a broadcast under its own identity, its catalog, and the producers
/// its pads build in it.
///
/// A run opens the first at READY -> PAUSED. The first FLUSH_STOP or STREAM_START after its EOS opens
/// the next: pads already flushing join it at once, the rest as their own stream resumes (see
/// [`rejoin_locked`]), never opening one of their own, so each generation aggregates EOS over one set
/// of pads.
struct Generation {
	/// The end of this generation, mirrored for the pad threads that read it without the control lock.
	/// Also its identity: a message or linger task from a replaced generation no longer matches.
	completion: CompletionHandle,
	route: moq_net::origin::Route,
	wall: std::sync::Arc<super::wall::Wall>,
	/// Follows the published catalog, so a pad reports demand once its track is listed.
	watch: Watch,
	/// The configured track names this generation ended, which it never publishes again.
	names: Names,
	stage: Stage,
}

/// How far a generation has wound down, ending in its one EOS.
enum Stage {
	/// Publishing into its catalog.
	Open(Box<moq_mux::catalog::Producer>),
	/// The EOS handler owns the catalog while finishing the producers and catalog.
	Finalizing,
	/// Finished cleanly; serving the broadcast for its linger, until the task ends, a restart, or a
	/// stop aborts it.
	Lingering(tokio::task::AbortHandle),
	/// The finished broadcast closed, so the EOS it owes may go out.
	Closed,
	/// The EOS went out. One per generation, not per entry to PLAYING: a finished generation is
	/// terminal, so there is nothing to announce twice.
	Posted,
	/// The session failed, holding the catalog it left for the stop to finalize, or a producer or the
	/// catalog failed to finalize.
	Failed {
		catalog: Option<Box<moq_mux::catalog::Producer>>,
		reason: String,
	},
}

impl Generation {
	/// Publish a new generation on `session`, reporting catalog listings to `element`.
	fn start(session: &Session, element: &super::MoqSink) -> Result<Self> {
		let (route, catalog) = session.publish()?;
		let wall = super::wall::Wall::new(&catalog);
		let element = element.downgrade();
		let watch = Watch::start(&catalog, move |listed| {
			if let Some(element) = element.upgrade() {
				element.imp().expose_listed(listed);
			}
		})?;
		Ok(Self {
			completion: super::session::CompletionState::new(),
			route,
			wall,
			watch,
			names: Names::default(),
			stage: Stage::Open(Box::new(catalog)),
		})
	}

	/// Whether this generation still accepts pads, negotiation and buffers.
	fn is_open(&self) -> bool {
		self.completion.is_open()
	}

	/// The catalog pads publish into, while the generation is open.
	fn catalog(&self) -> Option<&moq_mux::catalog::Producer> {
		match &self.stage {
			Stage::Open(catalog) => Some(&**catalog),
			_ => None,
		}
	}

	/// End an open generation on a session failure, keeping its catalog for the stop to finalize.
	/// False if it already ended.
	fn fail(&mut self, reason: &str) -> bool {
		if !self.completion.fail() {
			return false;
		}
		self.stage = match std::mem::replace(&mut self.stage, Stage::Finalizing) {
			Stage::Open(catalog) => Stage::Failed {
				catalog: Some(catalog),
				reason: reason.to_owned(),
			},
			other => other,
		};
		true
	}

	/// Whether `lifecycle` belongs to another generation, which it leaves for this one when its stream
	/// resumes. An unlinked pad is not stale: it links once its admission or session confirms.
	fn is_stale(&self, lifecycle: &PadLifecycle) -> bool {
		lifecycle
			.completion
			.as_ref()
			.is_some_and(|completion| !std::sync::Arc::ptr_eq(completion, &self.completion))
	}

	/// Close the broadcast, cutting a linger short. Its producers were already finished or are
	/// finalized by the caller.
	fn close(&self) {
		if let Stage::Lingering(lingering) = &self.stage {
			lingering.abort();
		}
		self.route.broadcast().close();
	}
}

/// Element state that survives session replacement.
#[derive(Default)]
struct Control {
	live: Option<State>,
	/// Pads admitted before add_pad and its reentrant notifications finish.
	admissions: HashSet<MoqSinkPad>,
	/// Whether the element completed its transition into PLAYING. Tracked here rather than read from
	/// GStreamer: the current state is not committed until `change_state` returns, so a message earned
	/// inside that window would read PAUSED and be held with nobody left to release it.
	playing: bool,
}

/// Claim this generation's EOS, if it is owed and may go out now.
///
/// One claim per generation, so whichever arrives first (the transition into PLAYING, or the end of
/// the linger) is the only one that posts. Called under `control`, which is what serializes the two.
fn claim_eos(control: &mut Control) -> Posted {
	if !control.playing {
		return Posted::Nothing;
	}
	let Some(state) = control.live.as_mut() else {
		return Posted::Nothing;
	};
	let generation = &mut state.generation;
	// Only a clean finish drains, so a drained generation ended with EOS.
	if !matches!(generation.stage, Stage::Closed) {
		return Posted::Nothing;
	}
	generation.stage = Stage::Posted;
	Posted::Message {
		generation: generation.completion.clone(),
		kind: MessageKind::Eos,
	}
}

/// A pad whose already-applied state change still needs GObject notification.
struct PadUpdate {
	pad: MoqSinkPad,
	changes: Notifications,
}

/// A deferred element message together with the generation that earned it.
#[derive(Default)]
enum Posted {
	/// Nothing to post: the pass did not run.
	#[default]
	Nothing,
	/// A message earned by one generation, identified by its completion handle.
	Message {
		generation: CompletionHandle,
		kind: MessageKind,
	},
}

/// The element-wide outcome a publishing session earned.
enum MessageKind {
	/// Every pad ended and the broadcast closed.
	Eos,
	/// A producer failed to close, already formatted for the bus.
	FinalizeError(String),
	/// The reconnect task stopped on a terminal error.
	SessionError(String),
	/// The next generation could not be published after the last one's EOS.
	RestartError(String),
}

/// Whether confirming an admission left a usable pad.
enum Admission {
	Accepted,
	Rejected,
}

/// The result of a finalize pass or a session failure: which pads to report, and what the element
/// owes the bus.
#[derive(Default)]
pub(super) struct Finished {
	updates: Vec<PadUpdate>,
	message: Posted,
}

/// The `moqsink` element implementation: its GObject properties plus the live session state.
#[derive(Default)]
pub struct MoqSink {
	settings: Mutex<Settings>,
	control: Mutex<Control>,
}

#[glib::object_subclass]
impl ObjectSubclass for MoqSink {
	const NAME: &'static str = "MoqSink";
	type Type = super::MoqSink;
	type ParentType = gst::Element;
	type Interfaces = (gst::ChildProxy,);
}

impl ObjectImpl for MoqSink {
	fn properties() -> &'static [glib::ParamSpec] {
		static PROPS: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
			vec![
				glib::ParamSpecString::builder("url")
					.nick("Destination URL")
					.blurb("Connect to the given URL")
					.mutable_ready()
					.build(),
				glib::ParamSpecString::builder("broadcast")
					.nick("Broadcast")
					.blurb("The name of the broadcast to publish")
					.mutable_ready()
					.build(),
				glib::ParamSpecUInt64::builder("linger")
					.nick("Linger")
					.blurb("At end of stream, keep the finished broadcast up this many milliseconds for late subscribers, then post EOS; 0 closes it at once")
					.default_value(crate::connection::duration_millis(moq_mux::Linger::DEFAULT))
					.mutable_ready()
					.build(),
				glib::ParamSpecUInt64::builder("cache-expiry")
					.nick("Cache expiry")
					.blurb("Free a published group once nobody has read it for this many milliseconds; each track's newest group is always kept")
					.minimum(CACHE_EXPIRY_MIN_MS)
					.maximum(CACHE_EXPIRY_MAX_MS)
					.default_value(crate::connection::duration_millis(moq_net::cache::DEFAULT_EXPIRY))
					.mutable_ready()
					.build(),
				// Read-only, served from the live session's status. Each notifies on change.
				glib::ParamSpecEnum::builder::<ConnectionStatus>("status")
					.nick("Connection status")
					.blurb("Publish connection lifecycle: disconnected (retrying), connected, or failed (gave up)")
					.read_only()
					.build(),
				glib::ParamSpecBoolean::builder("connected")
					.nick("Connected")
					.blurb("Whether the session is currently connected (status == connected)")
					.read_only()
					.build(),
				glib::ParamSpecString::builder("moq-version")
					.nick("Negotiated version")
					.blurb("The negotiated MoQ protocol version, null when disconnected")
					.read_only()
					.build(),
				glib::ParamSpecUInt64::builder("estimated-send-rate")
					.nick("Estimated send bitrate")
					.blurb("Estimated send bitrate in bits per second (congestion controller), 0 when unavailable")
					.read_only()
					.build(),
				glib::ParamSpecUInt64::builder("estimated-recv-rate")
					.nick("Estimated receive bitrate")
					.blurb("Estimated receive bitrate in bits per second, 0 when unavailable")
					.read_only()
					.build(),
				glib::ParamSpecBoxed::builder::<gst::Structure>("connection-stats")
					.nick("Connection statistics")
					.blurb("Current optional transport statistics, null while disconnected")
					.read_only()
					.build(),
				glib::ParamSpecBoxed::builder::<gst::Structure>("sessions")
					.nick("Sessions")
					.blurb("Cumulative connects and disconnects during this element session")
					.read_only()
					.build(),
			]
			.into_iter()
			.chain(crate::connection::properties())
			.collect()
		});
		PROPS.as_ref()
	}

	fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
		// The session is built from these once, on READY -> PAUSED. Storing a later
		// write would leave a value that reads back but never took effect. The
		// pending state covers the transition itself, where the session is already
		// built while the current state still reads READY.
		//
		// The lock is taken before the state is read, and start_session takes the
		// same one to copy the settings: either this write lands in that copy, or
		// it runs afterwards and finds the state above READY.
		let mut settings = self.settings.lock().unwrap();
		let obj = self.obj();
		if obj.current_state() > gst::State::Ready || obj.pending_state() > gst::State::Ready {
			gst::warning!(
				CAT,
				obj = obj,
				"{} ignored: the element is already started",
				pspec.name()
			);
			return;
		}
		match pspec.name() {
			"url" => settings.url = value.get().unwrap(),
			"broadcast" => settings.broadcast = value.get().unwrap(),
			"linger" => settings.linger = Duration::from_millis(value.get().unwrap()),
			"cache-expiry" => settings.cache_expiry = Duration::from_millis(value.get().unwrap()),
			name => settings.connection.set(name, value),
		}
	}

	fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
		match pspec.name() {
			"status"
			| "connected"
			| "moq-version"
			| "estimated-send-rate"
			| "estimated-recv-rate"
			| "connection-stats"
			| "sessions" => {
				let control = self.control.lock().unwrap();
				let session = control.live.as_ref().map(|s| &s.session);
				match pspec.name() {
					"status" => session.map(|s| s.status().status()).unwrap_or_default().to_value(),
					"connected" => session.is_some_and(|s| s.status().connected()).to_value(),
					"moq-version" => session.and_then(|s| s.status().version()).to_value(),
					"estimated-send-rate" => session.map(|s| s.estimated_send_rate()).unwrap_or(0).to_value(),
					"estimated-recv-rate" => session.map(|s| s.estimated_recv_rate()).unwrap_or(0).to_value(),
					"connection-stats" => session.and_then(Session::connection_stats).to_value(),
					"sessions" => sessions_structure(session.map(Session::presence).unwrap_or_default()).to_value(),
					_ => unreachable!(),
				}
			}
			name => {
				let settings = self.settings.lock().unwrap();
				match name {
					"url" => settings.url.to_value(),
					"broadcast" => settings.broadcast.to_value(),
					"linger" => crate::connection::duration_millis(settings.linger).to_value(),
					"cache-expiry" => crate::connection::duration_millis(settings.cache_expiry).to_value(),
					name => settings.connection.get(name),
				}
			}
		}
	}

	fn constructed(&self) {
		self.parent_constructed();
		self.obj().set_element_flags(gst::ElementFlags::SINK);
	}
}

impl GstObjectImpl for MoqSink {}

/// Request pads are reachable as children, which is how a pipeline description names their tracks
/// (`moqsink sink_0::track=camera`).
impl ChildProxyImpl for MoqSink {
	fn children_count(&self) -> u32 {
		self.obj().num_pads() as u32
	}

	fn child_by_name(&self, name: &str) -> Option<glib::Object> {
		self.obj().static_pad(name).map(|pad| pad.upcast())
	}

	fn child_by_index(&self, index: u32) -> Option<glib::Object> {
		self.obj()
			.pads()
			.into_iter()
			.nth(index as usize)
			.map(|pad| pad.upcast())
	}
}

impl ElementImpl for MoqSink {
	fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
		static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
			gst::subclass::ElementMetadata::new(
				"MoQ Sink",
				"Sink/Network/MoQ",
				"Transmits media over MoQ",
				"Luke Curley <kixelated@gmail.com>, Steve McFarlin <steve@stevemcfarlin.com>, Ariel Molina <ariel@edis.mx>",
			)
		});
		Some(&*METADATA)
	}

	fn pad_templates() -> &'static [gst::PadTemplate] {
		static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
			// Every codec that converges on moq_mux::import::Track. The structural fields here
			// (byte-stream/au, AAC mpegversion/stream-format) are what negotiation enforces, so the
			// producer build does not re-check them.
			let mut caps = gst::Caps::new_empty();
			caps.merge(
				gst::Caps::builder("video/x-h264")
					.field("stream-format", "byte-stream")
					.field("alignment", "au")
					.build(),
			);
			caps.merge(
				gst::Caps::builder("video/x-h265")
					.field("stream-format", "byte-stream")
					.field("alignment", "au")
					.build(),
			);
			caps.merge(gst::Caps::builder("video/x-av1").build());
			caps.merge(gst::Caps::builder("video/x-vp8").build());
			caps.merge(gst::Caps::builder("video/x-vp9").build());
			caps.merge(
				gst::Caps::builder("audio/mpeg")
					.field("mpegversion", 4i32)
					.field("stream-format", "raw")
					.build(),
			);
			// MP3 (MPEG-1/2 Layer III). The frame header carries the config in band.
			caps.merge(
				gst::Caps::builder("audio/mpeg")
					.field("mpegversion", gst::List::new([1i32, 2i32]))
					.field("layer", 3i32)
					.build(),
			);
			caps.merge(gst::Caps::builder("audio/x-opus").build());
			// Subtitles: one decoded UTF-8 cue per buffer, as demuxers emit timed text.
			caps.merge(gst::Caps::builder("text/x-raw").field("format", "utf8").build());
			// Opaque application data: published byte for byte, so there is no structural field to pin.
			caps.merge(gst::Caps::builder("application/octet-stream").build());

			// The GType is what makes gst-inspect-1.0 list the pad's own properties; without it the
			// template reports none, however many the pad declares.
			let sink = gst::PadTemplate::builder("sink_%u", gst::PadDirection::Sink, gst::PadPresence::Request, &caps)
				.gtype(MoqSinkPad::static_type())
				.build()
				.unwrap();
			vec![sink]
		});
		PAD_TEMPLATES.as_ref()
	}

	fn request_new_pad(
		&self,
		templ: &gst::PadTemplate,
		name: Option<&str>,
		_caps: Option<&gst::Caps>,
	) -> Option<gst::Pad> {
		// Wrap both pad functions in catch_panic_pad_function: these run on the streaming thread across the
		// C FFI boundary, and they hit `state.lock().unwrap()` (poisonable) and `expect()`. An escaping
		// panic would abort the process; here it becomes a clean FlowError / `false` instead.
		let pad_builder = gst::PadBuilder::<MoqSinkPad>::from_template(templ)
			.chain_function(|pad, parent, buffer| {
				MoqSink::catch_panic_pad_function(
					parent,
					|| Err(gst::FlowError::Error),
					|this| this.forward_buffer(pad.upcast_ref::<gst::Pad>(), buffer),
				)
			})
			.event_function(|pad, parent, event| {
				MoqSink::catch_panic_pad_function(
					parent,
					|| false,
					|this| this.handle_event(pad.upcast_ref::<gst::Pad>(), event),
				)
			});

		let pad = match name {
			Some(name) => pad_builder.name(name).build(),
			None => pad_builder.generated_name().build(),
		};
		{
			let mut control = self.control.lock().unwrap();
			if control.live.as_ref().is_some_and(|state| !state.generation.is_open()) {
				gst::warning!(CAT, "refusing a pad: the publication has ended");
				return None;
			}
			if let Some(generation) = control.live.as_ref().map(|state| &state.generation)
				&& let Some(catalog) = generation.catalog()
			{
				pad.lifecycle()
					.media
					.reserve(catalog, generation.wall.clone(), &generation.names);
			}
			control.admissions.insert(pad.clone());
		}

		if self.obj().add_pad(&pad).is_err() {
			self.cancel_admission(&pad);
			return None;
		}
		if !self.owns_pad(&pad) {
			self.cancel_admission(&pad);
			return None;
		}
		self.obj().child_added(&pad, pad.name().as_str());
		let (admission, finished) = self.confirm_admission(&pad);
		self.publish_finished(finished);
		// The ownership check is a second question, about what the notifications above may have done.
		match admission {
			Admission::Accepted if self.owns_pad(&pad) => Some(pad.upcast()),
			_ => {
				match self.owns_pad(&pad) {
					true => self.release_pad(pad.upcast_ref()),
					false => pad.reset_detached(),
				}
				None
			}
		}
	}

	fn release_pad(&self, pad: &gst::Pad) {
		let Some(sink_pad) = pad.downcast_ref::<MoqSinkPad>() else {
			return;
		};
		if !self.owns_pad(sink_pad) {
			sink_pad.reset_detached();
			return;
		}

		let _ = pad.set_active(false);
		let changes = {
			let _rt = RUNTIME.enter();
			let mut control = self.control.lock().unwrap();
			control.admissions.remove(sink_pad);
			let mut lifecycle = sink_pad.lifecycle();
			if lifecycle.is_released() {
				return;
			}
			lifecycle.phase = Phase::Released;
			if let Err(err) = lifecycle.media.finalize() {
				gst::warning!(CAT, "finalize on release {}: {err:?}", pad.name());
			}
			lifecycle.reset()
		};
		if self.obj().remove_pad(pad).is_ok() {
			self.obj().child_removed(pad, pad.name().as_str());
		}
		sink_pad.notify_changes(changes);
		let finished = {
			let mut control = self.control.lock().unwrap();
			self.maybe_finish_locked(&mut control)
		};
		self.publish_finished(finished);
	}

	/// A pipeline seek reaches every sink element, so an upstream event goes out on every sink pad, as a
	/// muxer forwards one. The default would hand it to a sink pad's own event function instead, which
	/// sends nothing upstream, so a seek never reached the sources and the stream never resumed.
	fn send_event(&self, event: gst::Event) -> bool {
		// A flush also travels downstream, so one sent to this element is not pushed upstream.
		if !event.is_upstream() || event.is_downstream() {
			return self.parent_send_event(event);
		}
		// Every pad, not the first that succeeds: each may lead to a different source.
		let mut sent = false;
		for pad in self.obj().sink_pads() {
			sent |= pad.push_event(event.clone());
		}
		sent
	}

	fn change_state(&self, transition: gst::StateChange) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
		match transition {
			gst::StateChange::ReadyToPaused => {
				let registration = self.start_session()?;
				// Rolled back on a failed parent transition: otherwise the session would keep publishing
				// while the element sits in READY, with no later transition left to clean it up.
				match self.parent_change_state(transition) {
					Ok(success) => {
						registration.mark_registered();
						Ok(success)
					}
					Err(error) => {
						self.stop_session();
						Err(error)
					}
				}
			}
			// The parent finishes the transition before the element is allowed to speak for PLAYING.
			gst::StateChange::PausedToPlaying => {
				let success = self.parent_change_state(transition)?;
				self.enter_playing();
				Ok(success)
			}
			// Symmetric with the transition below: a failed parent is not committed, so the element is
			// still PLAYING and the gate stays open. Closing it anyway would strand an EOS earned
			// afterwards, because no later entry to PLAYING would come along to claim it.
			gst::StateChange::PlayingToPaused => {
				let success = self.parent_change_state(transition)?;
				self.leave_playing();
				Ok(success)
			}
			// The parent goes first so it deactivates the pads and waits for the streaming functions to
			// return before the session they write into is torn down. A failed parent leaves the element
			// in PAUSED rather than committing the transition, so the session stays with it: tearing down
			// anyway would leave a PAUSED element publishing nothing, with no transition left to build a
			// replacement. The retry cleans up.
			gst::StateChange::PausedToReady => {
				let success = self.parent_change_state(transition)?;
				self.leave_playing();
				self.stop_session();
				Ok(success)
			}
			_ => self.parent_change_state(transition),
		}
	}
}

impl MoqSink {
	/// Membership includes admissions that GStreamer has not made visible yet.
	fn pads_locked(&self, control: &Control) -> Vec<MoqSinkPad> {
		let mut seen = HashSet::new();
		self.obj()
			.sink_pads()
			.into_iter()
			.filter_map(|pad| pad.downcast::<MoqSinkPad>().ok())
			.chain(control.admissions.iter().cloned())
			.filter(|pad| seen.insert(pad.clone()))
			.collect()
	}

	/// Create the session and producers before any buffer flows.
	fn start_session(&self) -> Result<SessionRegistration, gst::StateChangeError> {
		let settings = self.settings.lock().unwrap().clone();
		let linger = settings.linger;
		let settings = ResolvedSettings::try_from(settings).map_err(|err| {
			gst::error!(CAT, obj = self.obj(), "invalid settings: {err:#}");
			gst::StateChangeError
		})?;
		let started = Session::start(settings, self.obj().downgrade()).and_then(|(session, registration)| {
			let generation = Generation::start(&session, &self.obj())?;
			Ok((session, registration, generation))
		});
		let (session, registration, generation) = started.map_err(|err| {
			gst::error!(CAT, obj = self.obj(), "failed to start session: {err:?}");
			gst::StateChangeError
		})?;
		let updates = {
			let mut control = self.control.lock().unwrap();
			let pads = self.pads_locked(&control);
			let state = control.live.insert(State {
				session,
				linger,
				generation,
			});
			let generation = &state.generation;
			pads.into_iter()
				.map(|pad| {
					let changes = {
						let mut lifecycle = pad.lifecycle();
						let changes = lifecycle.reset();
						lifecycle.completion = Some(generation.completion.clone());
						if !lifecycle.is_released()
							&& let Some(catalog) = generation.catalog()
						{
							lifecycle
								.media
								.reserve(catalog, generation.wall.clone(), &generation.names);
						}
						changes
					};
					PadUpdate { pad, changes }
				})
				.collect::<Vec<_>>()
		};
		self.notify_updates(updates);
		Ok(registration)
	}

	/// Finalize the producers (catalog last) and tear down the session. Finalize is best-effort: we are
	/// tearing down regardless.
	fn stop_session(&self) {
		let (mut state, updates, mut failure, closed) = {
			let mut control = self.control.lock().unwrap();
			let Some(state) = control.live.take() else {
				return;
			};
			let _rt = RUNTIME.enter();
			let mut failure = None;
			let mut closed = Vec::new();
			let pads = self.pads_locked(&control);
			let updates = pads
				.into_iter()
				.map(|pad| {
					let changes = {
						let mut lifecycle = pad.lifecycle();
						let (track, result) = lifecycle.media.finish();
						closed.push(track);
						if let Err(err) = result {
							gst::warning!(CAT, "finalize {} on stop: {err:?}", pad.name());
							if failure.is_none() {
								failure = Some(err);
							}
						}
						lifecycle.reset()
					};
					PadUpdate { pad, changes }
				})
				.collect::<Vec<_>>();
			(state, updates, failure, closed)
		};
		notify(
			&self.obj().downgrade(),
			&[
				"status",
				"connected",
				"moq-version",
				"estimated-send-rate",
				"estimated-recv-rate",
				"connection-stats",
				"sessions",
			],
		);
		let _rt = RUNTIME.enter();
		let generation = &mut state.generation;
		generation.wall.finish();
		if let Stage::Open(catalog)
		| Stage::Failed {
			catalog: Some(catalog), ..
		} = &mut generation.stage
			&& let Err(err) = catalog.finish().context("finalize catalog")
			&& failure.is_none()
		{
			failure = Some(err);
		}
		if let Some(err) = failure {
			gst::warning!(CAT, "finalize on stop: {err:?}");
		}
		// Close the broadcast before reaping the session task. This also ends a linger early.
		generation.close();
		drop(closed);
		state.session.stop();
		self.notify_updates(updates);
	}

	/// Write one buffer straight into its pad's producer. Per-pad failures (bad caps/bitstream) drop
	/// quietly so the session and other pads keep going; an unmappable buffer or a dead session is a hard
	/// error on this pad's streaming thread.
	fn forward_buffer(&self, pad: &gst::Pad, buffer: gst::Buffer) -> Result<gst::FlowSuccess, gst::FlowError> {
		// Map and copy outside the lock so the per-pad lock covers only the producer write. Avoiding the
		// copy for an oversized buffer needs a reliable, media-aware size heuristic; moq-net remains the
		// authority and rejects FrameTooLarge before reserving its own group slot.
		// Only subtitles use this: a cue needs an explicit end, unlike a media frame.
		let duration = buffer.duration();
		let current_running_time = self.obj().current_running_time();
		// Preroll has a frozen running time before the pipeline starts its clock.
		let reference_running_time = current_running_time.or_else(|| {
			(self.obj().current_state() != gst::State::Playing)
				.then(|| self.obj().start_time())
				.flatten()
		});
		let sample = super::wall::Sample {
			running: reference_running_time,
			wall: kio::clock::wall(),
		};
		let map = buffer.map_readable().map_err(|_| {
			gst::error!(CAT, "failed to map buffer on pad {}", pad.name());
			gst::FlowError::Error
		})?;
		let data = Bytes::copy_from_slice(map.as_slice());
		drop(map);
		let Some(pad) = pad.downcast_ref::<MoqSinkPad>() else {
			return Err(gst::FlowError::Flushing);
		};

		let _rt = RUNTIME.enter();
		let (outcome, changes) = {
			let mut lifecycle = pad.lifecycle();
			let Some(completion) = lifecycle.completion.as_ref().filter(|_| !lifecycle.is_released()) else {
				return Err(gst::FlowError::Flushing);
			};
			// The element's own end comes before the pad's: a broken rendition is isolated so the others
			// keep publishing, but a finished publication is not something one pad may report as OK.
			match completion.get() {
				Completion::Failed => return Err(gst::FlowError::Error),
				Completion::Eos => return Err(gst::FlowError::Eos),
				Completion::Open => {}
			}
			if lifecycle.media.is_failed() {
				return Ok(gst::FlowSuccess::Ok);
			}
			// Once per buffer: an Opus packet's advances the pre-skip it clips.
			let outcome = lifecycle.media.timeline_pts(&buffer).and_then(|pts| {
				lifecycle.media.place_wall(&buffer, pts, sample)?;
				lifecycle
					.media
					.push_buffer(data, pts, duration, current_running_time)
					.map_err(anyhow::Error::msg)
			});
			let changes = match &outcome {
				Ok(PushOutcome::Failed(reason)) => Some(lifecycle.fail(reason.clone())),
				_ => None,
			};
			(outcome, changes)
		};
		if let Some(changes) = changes {
			pad.notify_changes(changes);
		}
		let outcome = match outcome {
			Ok(outcome) => outcome,
			Err(err) => {
				// Bus sync handlers run inline and may read a property that locks the lifecycle again.
				gst::element_error!(
					self.obj(),
					gst::StreamError::Format,
					("could not timestamp buffer on pad {}", pad.name()),
					["{err}"]
				);
				return Err(gst::FlowError::Error);
			}
		};
		if outcome == PushOutcome::NoSegment {
			gst::element_warning!(
				self.obj(),
				gst::StreamError::Format,
				(
					"pad {} received buffers with no TIME segment; nothing is published for it",
					pad.name()
				)
			);
		}
		Ok(gst::FlowSuccess::Ok)
	}

	fn handle_event(&self, pad: &gst::Pad, event: gst::Event) -> bool {
		let Some(sink_pad) = pad.downcast_ref::<MoqSinkPad>() else {
			return false;
		};
		match event.view() {
			gst::EventView::Caps(caps) => {
				let caps = caps.caps().to_owned();
				// A pure check, so it runs before any lock is taken.
				if !caps_supported(&caps) {
					gst::warning!(CAT, "rejecting unsupported caps on pad {}", pad.name());
					// The negotiation is refused either way, but recording it on the pad is not always
					// allowed. No publication yet is not the same as one that ended: with no session, or
					// with an open one, the pad takes the error; after a terminal state `ended` and
					// `error` are settled and a late caps event must not rewrite one as the other.
					let changes = {
						let _rt = RUNTIME.enter();
						let control = self.control.lock().unwrap();
						let mut lifecycle = sink_pad.lifecycle();
						let generation = control.live.as_ref().map(|state| &state.generation);
						let mut changes = generation
							.and_then(|generation| rejoin_locked(generation, &mut lifecycle))
							.unwrap_or_default();
						let terminal = generation.is_some_and(|generation| !generation.is_open());
						if !terminal && !lifecycle.is_released() {
							lifecycle.media.invalidate();
							changes |= lifecycle.fail(format!("unsupported caps: {caps}"));
						}
						changes
					};
					sink_pad.notify_changes(changes);
					return false;
				}
				// Negotiated under the control lock, but `event_default` runs after it drops: a sync
				// handler reached from there can re-enter the element and take the same lock.
				let negotiated = {
					let _rt = RUNTIME.enter();
					let control = self.control.lock().unwrap();
					match control.live.as_ref() {
						Some(state) => {
							let mut lifecycle = sink_pad.lifecycle();
							// These caps replace the sticky ones, so a joining pad builds only from them.
							let mut changes = rejoin_locked(&state.generation, &mut lifecycle).unwrap_or_default();
							match state.generation.catalog() {
								Some(_) if lifecycle.is_released() => return false,
								Some(catalog) => {
									let (negotiated, accepted) =
										observe_caps(state, catalog, sink_pad, &mut lifecycle, &caps);
									if let Some(negotiated) = negotiated {
										changes |= negotiated;
									}
									Some((changes, accepted))
								}
								// No open publication to negotiate against, so forward without building.
								None => Some((changes, true)),
							}
						}
						None => None,
					}
				};
				let Some((changes, accepted)) = negotiated else {
					return gst::Pad::event_default(pad, Some(&*self.obj()), event);
				};
				sink_pad.notify_changes(changes);
				accepted && gst::Pad::event_default(pad, Some(&*self.obj()), event)
			}
			gst::EventView::Segment(segment) => {
				let changes = {
					let _rt = RUNTIME.enter();
					let control = self.control.lock().unwrap();
					let mut lifecycle = sink_pad.lifecycle();
					match control.live.as_ref() {
						_ if lifecycle.is_released() => Notifications::default(),
						Some(state) => {
							let mut changes = rejoin_locked(&state.generation, &mut lifecycle).unwrap_or_default();
							// A joining pad builds from CAPS that came with its resumed stream, or else from
							// the sticky ones here: neither a flush nor a new stream that kept its caps
							// resends them.
							if lifecycle.media.awaits_caps() {
								changes |= build_sticky(state, sink_pad, &mut lifecycle);
							}
							// The link is which publication the pad belongs to, not whether that publication
							// is still open. Dropping it after the end would answer the next buffer with
							// Flushing instead of the terminal result it earned.
							lifecycle.completion = Some(state.generation.completion.clone());
							if state.generation.is_open() {
								lifecycle.media.observe_segment(segment.segment().to_owned());
							}
							changes
						}
						None => {
							lifecycle.completion = None;
							Notifications::default()
						}
					}
				};
				sink_pad.notify_changes(changes);
				gst::Pad::event_default(pad, Some(&*self.obj()), event)
			}
			gst::EventView::Eos(_) => {
				let mut retired = None;
				let finished = {
					let mut control = self.control.lock().unwrap();
					if let Some(state) = control.live.as_ref()
						&& let Some(catalog) = state.generation.catalog()
					{
						let _rt = RUNTIME.enter();
						let mut lifecycle = sink_pad.lifecycle();
						if !lifecycle.is_released() {
							lifecycle.phase = Phase::Eos;
							retired = lifecycle.retire_bandwidth();
							if let Err(err) = lifecycle.media.end_unresolved(catalog) {
								lifecycle.media.invalidate();
								let changes = lifecycle.fail(format!("{err:#}"));
								drop(lifecycle);
								drop(control);
								if let Some(retired) = retired {
									sink_pad.notify_changes(retired);
								}
								sink_pad.notify_changes(changes);
								return false;
							}
						}
					}
					self.maybe_finish_locked(&mut control)
				};
				if let Some(retired) = retired {
					sink_pad.notify_changes(retired);
				}
				self.publish_finished(finished);
				gst::Pad::event_default(pad, Some(&*self.obj()), event)
			}
			// A pad that starts flushing stops counting towards EOS immediately, not when the flush
			// finishes. Waiting for FLUSH_STOP lets another pad's EOS complete the element inside the
			// flush window, and the finalize that follows is not something FLUSH_STOP can undo. The
			// first-catalog slot returns now for the same reason: a sibling resolving inside the window
			// would otherwise publish a first catalog without this pad. After the whole publication
			// ended, the same keeps the next generation, opened by a sibling's FLUSH_STOP, from ending
			// without this pad, which joins it here when it already opened.
			gst::EventView::FlushStart(_) => {
				let changes = {
					let _rt = RUNTIME.enter();
					let control = self.control.lock().unwrap();
					let mut lifecycle = sink_pad.lifecycle();
					match control.live.as_ref() {
						Some(state) if !lifecycle.is_released() => {
							lifecycle.phase = Phase::Streaming;
							let changes = rejoin_locked(&state.generation, &mut lifecycle).unwrap_or_default();
							let generation = &state.generation;
							if let Some(catalog) = generation.catalog() {
								lifecycle
									.media
									.reserve(catalog, generation.wall.clone(), &generation.names);
							}
							changes
						}
						_ => Notifications::default(),
					}
				};
				sink_pad.notify_changes(changes);
				gst::Pad::event_default(pad, Some(&*self.obj()), event)
			}
			// A new stream on this pad is a fresh start like a flush: it no longer counts as ended, and its
			// timeline is re-anchored. Without that the old stream's segment base stays current, and a new
			// stream restarting at zero reads as a rewind, which invalidates the pad and silently drops
			// its buffers. A pad its EOS left unresolved takes back its first-catalog slot, and an
			// importer that EOS finished is rebuilt from the sticky caps.
			//
			// After the whole publication ended, the first one opens the next generation and every pad
			// joins it as its own stream resumes; GStreamer refuses a pad's buffers after its EOS until
			// one of these.
			gst::EventView::FlushStop(_) | gst::EventView::StreamStart(_) => {
				let resets_time = matches!(event.view(), gst::EventView::FlushStop(flush) if flush.resets_time());
				let mut reset_time = false;
				let finished = {
					let _rt = RUNTIME.enter();
					let mut control = self.control.lock().unwrap();
					let restart = control
						.live
						.as_ref()
						.is_some_and(|state| matches!(state.generation.completion.get(), Completion::Eos));
					let pads = match restart {
						true => self.pads_locked(&control),
						false => Vec::new(),
					};
					match control.live.as_mut() {
						Some(state) if !sink_pad.lifecycle().is_released() => {
							let mut finished = match restart {
								true => {
									let ended = state.generation.completion.clone();
									let finished = self.restart_locked(state, pads);
									// A failed restart leaves the ended generation current, and its clock with it.
									if resets_time && !std::sync::Arc::ptr_eq(&ended, &state.generation.completion) {
										self.reset_running_time();
										reset_time = true;
									}
									finished
								}
								false => Finished::default(),
							};
							let mut lifecycle = sink_pad.lifecycle();
							// A pad joining a new generation builds at its SEGMENT, from CAPS that may still
							// come before it or else from its sticky ones, so new caps never rename its track.
							let changes = match rejoin_locked(&state.generation, &mut lifecycle) {
								Some(changes) => changes,
								None => resume_locked(state, sink_pad, &mut lifecycle),
							};
							finished.updates.push(PadUpdate {
								pad: sink_pad.clone(),
								changes,
							});
							finished
						}
						_ => Finished::default(),
					}
				};
				self.publish_finished(finished);
				if reset_time {
					// Outside the lock: the pipeline handles it in a bus sync handler.
					let obj = self.obj();
					let _ = obj.post_message(
						gst::message::ResetTime::builder(gst::ClockTime::ZERO)
							.src(&*obj)
							.build(),
					);
				}
				gst::Pad::event_default(pad, Some(&*self.obj()), event)
			}
			_ => gst::Pad::event_default(pad, Some(&*self.obj()), event),
		}
	}

	fn owns_pad(&self, pad: &MoqSinkPad) -> bool {
		pad.parent().as_ref() == Some(self.obj().upcast_ref::<gst::Object>())
	}

	fn cancel_admission(&self, pad: &MoqSinkPad) {
		let finished = {
			let mut control = self.control.lock().unwrap();
			let _rt = RUNTIME.enter();
			if let Err(err) = pad.lifecycle().media.finalize() {
				gst::warning!(CAT, "finalize cancelled admission {}: {err:?}", pad.name());
			}
			self.finish_admission_locked(&mut control, pad)
		};
		self.publish_finished(finished);
		if self.owns_pad(pad) {
			self.release_pad(pad.upcast_ref());
		} else {
			pad.reset_detached();
		}
	}

	fn finish_admission_locked(&self, control: &mut Control, pad: &MoqSinkPad) -> Finished {
		control.admissions.remove(pad);
		self.maybe_finish_locked(control)
	}

	fn confirm_admission(&self, pad: &MoqSinkPad) -> (Admission, Finished) {
		let mut control = self.control.lock().unwrap();
		let completion = control.live.as_ref().map(|state| state.generation.completion.clone());
		let mut lifecycle = pad.lifecycle();
		// Decided here, holding both locks. `owns_pad` cannot answer it: a pad stays the element's
		// between being marked released and being removed, and a second look at the publication
		// would read a different instant than the one this confirmation ran in.
		let admission = match lifecycle.is_released() {
			true => Admission::Rejected,
			false => {
				let failed = completion
					.as_ref()
					.is_some_and(|completion| completion.get() == Completion::Failed);
				lifecycle.completion = completion;
				match failed {
					true => Admission::Rejected,
					false => Admission::Accepted,
				}
			}
		};
		drop(lifecycle);
		let finished = self.finish_admission_locked(&mut control, pad);
		(admission, finished)
	}

	fn maybe_finish_locked(&self, control: &mut Control) -> Finished {
		if !control.admissions.is_empty() {
			return Finished::default();
		}
		let Some(state) = control.live.as_mut() else {
			return Finished::default();
		};
		let pads = self
			.obj()
			.sink_pads()
			.into_iter()
			.filter_map(|pad| pad.downcast::<MoqSinkPad>().ok())
			.collect::<Vec<_>>();
		let all_ended = !pads.is_empty() && pads.iter().all(|pad| pad.lifecycle().phase == Phase::Eos);
		if !all_ended || !state.generation.is_open() {
			return Finished::default();
		}
		let Stage::Open(mut catalog) = std::mem::replace(&mut state.generation.stage, Stage::Finalizing) else {
			return Finished::default();
		};

		let _rt = RUNTIME.enter();
		let mut updates = Vec::new();
		let mut failure = None;
		let mut closed = Vec::new();
		for pad in pads {
			let mut lifecycle = pad.lifecycle();
			if lifecycle.is_released() || !self.owns_pad(&pad) {
				continue;
			}
			let (track, result) = lifecycle.media.finish();
			closed.push(track);
			let changes = match result {
				Ok(_) => Some(lifecycle.end()),
				Err(err) => {
					gst::warning!(CAT, "finalize {}: {err:?}", pad.name());
					let reason = format!("{err:#}");
					if failure.is_none() {
						failure = Some(err);
					}
					Some(lifecycle.fail(reason))
				}
			};
			drop(lifecycle);
			if let Some(changes) = changes {
				updates.push(PadUpdate { pad, changes });
			}
		}
		state.generation.wall.finish();
		if let Err(err) = catalog.finish().context("finalize catalog")
			&& failure.is_none()
		{
			failure = Some(err);
		}
		// Claimed after the work, not before: the outcome decides which terminal state this pass takes.
		// Losing the claim means the session task already ended the publication and posted its own
		// error, so this pass owes the bus nothing.
		let completion = state.generation.completion.clone();
		let message = match failure {
			Some(err) => {
				state.generation.stage = Stage::Failed {
					catalog: None,
					reason: format!("{err:#}"),
				};
				match completion.fail() {
					true => Posted::Message {
						generation: completion,
						kind: MessageKind::FinalizeError(format!("{err:?}")),
					},
					false => Posted::Nothing,
				}
			}
			None if completion.finish() => {
				// The closed renditions and the catalog hold the finished tracks, so they go only
				// once the broadcast closes.
				let broadcast = state.generation.route.broadcast().clone();
				let finished = moq_mux::Linger::new([broadcast], (closed, catalog), state.linger);
				self.linger_locked(control, finished)
			}
			None => Posted::Nothing,
		};
		Finished { updates, message }
	}

	/// Serve the finished broadcast for its linger so a subscriber that arrives after the end still
	/// gets the tail, and owe the EOS once it closes. With no linger, close it and owe the EOS now.
	///
	/// The EOS waits for the linger because `gst-launch` exits on it, and NULL closes the broadcast.
	/// Stopping the pipeline is the interrupt: it aborts the linger, which closes the broadcast.
	fn linger_locked<T: Send + 'static>(&self, control: &mut Control, finished: moq_mux::Linger<T>) -> Posted {
		let state = control.live.as_mut().expect("a finished publication is live");
		let linger = state.linger;
		let generation = &mut state.generation;
		if linger.is_zero() {
			drop(finished);
			generation.stage = Stage::Closed;
			return claim_eos(control);
		}
		gst::info!(
			CAT,
			obj = self.obj(),
			"all pads ended, serving the broadcast for {linger:?}"
		);
		let task = RUNTIME.spawn(linger_task(
			finished,
			self.obj().downgrade(),
			generation.completion.clone(),
		));
		generation.stage = Stage::Lingering(task.abort_handle());
		Posted::Nothing
	}

	/// Start this element's running time at zero now, as a flush that resets the stream's running time
	/// expects. This element never waits on the clock, so no flushing seek makes the pipeline re-base it
	/// (only an async sink losing its state does); left alone, a restarted publication would place its
	/// wall clock the run's elapsed running time in the past. The caller also posts `RESET_TIME`, as a
	/// base sink does, so a paused pipeline does not hand back its old running time on resume.
	fn reset_running_time(&self) {
		if let Some(clock) = self.obj().clock() {
			self.obj().set_base_time(clock.time());
		}
	}

	/// Open the next generation once the first pad resumes after the current one's EOS.
	///
	/// The new broadcast is announced before the finished one closes, so the path never goes dark, and
	/// closing it cuts a linger short: the EOS it still owed is void, since the flush cleared it. Every
	/// pad already flushing joins at once, so the first catalog waits for its rendition as it would at
	/// the start of a run, and builds at its SEGMENT; one still at its EOS joins once its own stream
	/// resumes.
	fn restart_locked(&self, state: &mut State, pads: Vec<MoqSinkPad>) -> Finished {
		let generation = match Generation::start(&state.session, &self.obj()) {
			Ok(generation) => generation,
			Err(err) => {
				gst::warning!(CAT, obj = self.obj(), "failed to restart the publication: {err:?}");
				return Finished {
					updates: Vec::new(),
					message: Posted::Message {
						generation: state.generation.completion.clone(),
						kind: MessageKind::RestartError(format!("{err:?}")),
					},
				};
			}
		};
		std::mem::replace(&mut state.generation, generation).close();
		gst::info!(
			CAT,
			obj = self.obj(),
			"the stream resumed after EOS, publishing a new generation"
		);
		// A session that gave up after the last generation ended had nothing to fail then.
		let reason = "the session failed before the publication restarted";
		if state.session.failed() && state.generation.fail(reason) {
			return Finished {
				updates: Vec::new(),
				message: Posted::Message {
					generation: state.generation.completion.clone(),
					kind: MessageKind::SessionError(reason.to_owned()),
				},
			};
		}
		let updates = pads
			.into_iter()
			.filter_map(|pad| {
				let mut lifecycle = pad.lifecycle();
				let changes = (lifecycle.phase == Phase::Streaming)
					.then(|| rejoin_locked(&state.generation, &mut lifecycle))??;
				drop(lifecycle);
				Some(PadUpdate { pad, changes })
			})
			.collect();
		Finished {
			updates,
			message: Posted::Nothing,
		}
	}

	/// Owe the EOS now that the finished broadcast closed, unless a newer generation replaced `ended`.
	fn drained(&self, ended: &CompletionHandle) {
		let message = {
			let mut control = self.control.lock().unwrap();
			match control.live.as_mut().map(|state| &mut state.generation) {
				Some(generation)
					if std::sync::Arc::ptr_eq(&generation.completion, ended)
						&& matches!(generation.stage, Stage::Lingering(_)) =>
				{
					generation.stage = Stage::Closed
				}
				_ => return,
			}
			claim_eos(&mut control)
		};
		self.post_current(message);
	}

	/// Report demand on every live pad whose track the catalog `listed` follows now lists.
	///
	/// Called from the watch after it records a published catalog. A pad that activates meanwhile
	/// reads the same record under the control lock, so whichever runs second exposes it.
	fn expose_listed(&self, listed: &std::sync::Arc<Listed>) {
		let updates = {
			let control = self.control.lock().unwrap();
			let Some(state) = control.live.as_ref().filter(|state| {
				state.generation.is_open() && std::sync::Arc::ptr_eq(state.generation.watch.listed(), listed)
			}) else {
				return;
			};
			self.pads_locked(&control)
				.into_iter()
				.filter_map(|pad| {
					let changes = pad.lifecycle().expose_listed(state.session.bandwidth(), &pad, listed)?;
					Some(PadUpdate { pad, changes })
				})
				.collect::<Vec<_>>()
		};
		self.notify_updates(updates);
	}

	fn notify_updates(&self, updates: Vec<PadUpdate>) {
		for update in updates {
			update.pad.notify_changes(update.changes);
		}
	}

	/// Open the EOS gate for this run and post the message if the publication already ended.
	fn enter_playing(&self) {
		let message = {
			let mut control = self.control.lock().unwrap();
			control.playing = true;
			claim_eos(&mut control)
		};
		self.publish_finished(Finished {
			updates: Vec::new(),
			message,
		});
	}

	/// Close the gate: an EOS earned from here on waits for the next entry to PLAYING.
	fn leave_playing(&self) {
		let mut control = self.control.lock().unwrap();
		if !std::mem::replace(&mut control.playing, false) {
			return;
		}
		// Running time stops in PAUSED while the encoder handoff clock keeps advancing.
		for pad in self.obj().sink_pads() {
			let pad = pad.downcast::<MoqSinkPad>().expect("sink pad type");
			pad.lifecycle().media.discontinuity();
		}
	}

	pub(super) fn publish_finished(&self, finished: Finished) {
		self.notify_updates(finished.updates);
		self.post_current(finished.message);
	}

	/// End the current generation on a terminal reconnect error from `session`, identified by its
	/// status, failing the pads in that generation. Returns the pad updates and the error, which the
	/// caller publishes once watchers saw the failed status; None if the generation already ended,
	/// which keeps its end (the next one opens failed instead, see `restart_locked`).
	pub(super) fn fail_session(
		&self,
		session: &std::sync::Arc<super::session::Status>,
		error: String,
	) -> Option<Finished> {
		let (updates, completion) = {
			let mut control = self.control.lock().unwrap();
			let generation = control
				.live
				.as_mut()
				.filter(|state| std::sync::Arc::ptr_eq(state.session.status(), session))
				.map(|state| &mut state.generation)?;
			let reason = format!("session failed: {error}");
			if !generation.fail(&reason) {
				gst::warning!(
					CAT,
					obj = self.obj(),
					"the session failed after the publication ended: {error}"
				);
				return None;
			}
			let updates = self
				.obj()
				.sink_pads()
				.into_iter()
				.filter_map(|pad| pad.downcast::<MoqSinkPad>().ok())
				.filter_map(|pad| {
					let mut lifecycle = pad.lifecycle();
					let belongs = lifecycle
						.completion
						.as_ref()
						.is_some_and(|completion| std::sync::Arc::ptr_eq(completion, &generation.completion));
					(!lifecycle.is_released() && belongs).then(|| PadUpdate {
						pad: pad.clone(),
						changes: lifecycle.fail(reason.clone()),
					})
				})
				.collect();
			(updates, generation.completion.clone())
		};
		Some(Finished {
			updates,
			message: Posted::Message {
				generation: completion,
				kind: MessageKind::SessionError(error),
			},
		})
	}

	/// Post a message only while the generation that produced it remains current. The control lock is
	/// released first because bus sync handlers can re-enter element and pad properties.
	fn post_current(&self, message: Posted) {
		let Posted::Message { generation, kind } = message else {
			return;
		};
		let current = self
			.control
			.lock()
			.unwrap()
			.live
			.as_ref()
			.is_some_and(|state| std::sync::Arc::ptr_eq(&state.generation.completion, &generation));
		if !current {
			gst::debug!(
				CAT,
				obj = self.obj(),
				"discarding a message from a replaced publication"
			);
			return;
		}

		match kind {
			MessageKind::Eos => {
				gst::info!(CAT, "the broadcast ended, posting EOS");
				let obj = self.obj();
				let _ = obj.post_message(gst::message::Eos::builder().src(&*obj).build());
			}
			MessageKind::FinalizeError(err) => {
				gst::element_error!(self.obj(), gst::CoreError::Failed, ("finalize failed"), ["{err}"]);
			}
			MessageKind::SessionError(err) => {
				gst::element_error!(self.obj(), gst::CoreError::Failed, ("session error"), ["{err}"]);
			}
			MessageKind::RestartError(err) => {
				gst::element_error!(
					self.obj(),
					gst::CoreError::Failed,
					("could not restart the publication"),
					["{err}"]
				);
			}
		}
	}
}

/// Serve a finished broadcast for its linger, then release the EOS its publication owes.
async fn linger_task<T>(
	finished: moq_mux::Linger<T>,
	element: glib::WeakRef<super::MoqSink>,
	generation: CompletionHandle,
) {
	finished.wait().await;
	if let Some(element) = element.upgrade() {
		element.imp().drained(&generation);
	}
}

/// Build a pad's producer for `caps` in the open publication, returning its status changes and whether
/// the caps were accepted.
fn observe_caps(
	state: &State,
	catalog: &moq_mux::catalog::Producer,
	pad: &MoqSinkPad,
	lifecycle: &mut PadLifecycle,
	caps: &gst::Caps,
) -> (Option<Notifications>, bool) {
	let generation = &state.generation;
	lifecycle
		.media
		.reserve(catalog, generation.wall.clone(), &generation.names);
	let requested = lifecycle.requested().map(str::to_owned);
	let mut options = ProducerOptions::new(caps).with_container(lifecycle.container().into());
	if let Some(track) = requested.as_deref() {
		options = options.with_track(track);
	}
	let outcome = lifecycle
		.media
		.observe_caps(generation.route.broadcast(), catalog, options);
	lifecycle.completion = Some(generation.completion.clone());
	match outcome {
		CapsOutcome::Active(track) => {
			let changes = lifecycle.activate(track, state.session.bandwidth(), pad, generation.watch.listed());
			(Some(changes), true)
		}
		CapsOutcome::Failed(reason) => (Some(lifecycle.fail(reason)), false),
		CapsOutcome::Unchanged => (None, true),
	}
}

/// Move a pad still linked to a replaced generation into the current one: a fresh lifecycle linked to
/// it and a slot in its catalog. Its producer belonged to the finished generation, so nothing is ever
/// written into it again. Returns None for a pad already current, unlinked, or released.
fn rejoin_locked(generation: &Generation, lifecycle: &mut PadLifecycle) -> Option<Notifications> {
	if lifecycle.is_released() || !generation.is_stale(lifecycle) {
		return None;
	}
	let mut changes = lifecycle.reset();
	lifecycle.completion = Some(generation.completion.clone());
	match &generation.stage {
		Stage::Open(catalog) => lifecycle
			.media
			.reserve(catalog, generation.wall.clone(), &generation.names),
		Stage::Failed { reason, .. } => changes |= lifecycle.fail(reason.clone()),
		_ => {}
	}
	Some(changes)
}

/// Build the pad's producer from its sticky caps, if it has supported ones.
fn build_sticky(state: &State, pad: &MoqSinkPad, lifecycle: &mut PadLifecycle) -> Notifications {
	state
		.generation
		.catalog()
		.zip(pad.current_caps().filter(|caps| caps_supported(caps)))
		.and_then(|(catalog, caps)| observe_caps(state, catalog, pad, lifecycle, &caps).0)
		.unwrap_or_default()
}

/// Resume a pad's stream within its own open generation: it counts as live again, its timeline
/// re-anchors, it takes back a first-catalog slot its EOS returned, and an importer its EOS finished
/// is rebuilt from the sticky caps.
fn resume_locked(state: &State, pad: &MoqSinkPad, lifecycle: &mut PadLifecycle) -> Notifications {
	let generation = &state.generation;
	let Some(catalog) = generation.catalog() else {
		return Notifications::default();
	};
	lifecycle.phase = Phase::Streaming;
	lifecycle.media.flush();
	lifecycle
		.media
		.reserve(catalog, generation.wall.clone(), &generation.names);
	let caps = lifecycle.media.resumable_caps();
	caps.and_then(|caps| observe_caps(state, catalog, pad, lifecycle, &caps).0)
		.or_else(|| lifecycle.restore_bandwidth(state.session.bandwidth(), pad, generation.watch.listed()))
		.unwrap_or_default()
}

#[cfg(test)]
mod test;
