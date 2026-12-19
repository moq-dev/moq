use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use moq_mux::catalog::Stream as _;
use tokio::sync::{oneshot, watch};

use crate::RUNTIME;

static CAT: LazyLock<gst::DebugCategory> =
	LazyLock::new(|| gst::DebugCategory::new("moq-src", gst::DebugColorFlags::empty(), Some("MoQ Source Element")));

/// Process-wide pad id counters, one per pad kind. Kept global (not per-session) so a pad
/// created by a restarted element can't collide with one still being torn down by the
/// previous session, and split per kind so the *first* video pad is reliably `video_0` and the
/// first audio pad `audio_0`. That predictability matters because `gst-launch` links a
/// source's sometimes-pads by name (`moqsrc name=s s.video_0 ! ...`); a single shared counter
/// made the first pad's number depend on catalog arrival order (audio could claim `0`),
/// silently breaking those pipelines. A session keeps each pad by rendition across restarts
/// and format changes, so only a new or renamed rendition takes another id.
///
/// An id is claimed where the pad is created, not where its reader is spawned. A rendition whose
/// subscription never resolves therefore reserves nothing, so it can't leave `video_0` pointing
/// at a pad that will never exist while the rendition that does arrive lands on `video_1`.
static NEXT_VIDEO_PAD_ID: AtomicU64 = AtomicU64::new(0);
static NEXT_AUDIO_PAD_ID: AtomicU64 = AtomicU64::new(0);

/// How far a group may trail the live edge before a reader skips it, unless `max-delay` is set.
const DEFAULT_MAX_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
struct Settings {
	url: Option<String>,
	broadcast: Option<String>,
	max_delay: Duration,
	connection: crate::connection::Settings,
}

impl Default for Settings {
	fn default() -> Self {
		Self {
			url: None,
			broadcast: None,
			max_delay: DEFAULT_MAX_DELAY,
			connection: Default::default(),
		}
	}
}

#[derive(Debug, Clone)]
struct ResolvedSettings {
	url: url::Url,
	broadcast: String,
	max_delay: Duration,
	connect: moq_tokio::connect::Config,
	quic: moq_tokio::quic::Config,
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
			max_delay: value.max_delay,
			connect,
			quic,
		})
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TrackKind {
	Video,
	Audio,
}

impl TrackKind {
	fn template_name(&self) -> &'static str {
		match self {
			TrackKind::Video => "video_%u",
			TrackKind::Audio => "audio_%u",
		}
	}

	/// Claim the next pad name of this kind, matching its `%u` template.
	fn next_pad_name(&self) -> String {
		match self {
			TrackKind::Video => format!("video_{}", NEXT_VIDEO_PAD_ID.fetch_add(1, Ordering::Relaxed)),
			TrackKind::Audio => format!("audio_{}", NEXT_AUDIO_PAD_ID.fetch_add(1, Ordering::Relaxed)),
		}
	}
}

tokio::task_local! {
	/// The element whose session task or reader is running, so [`SessionController::stop`] can tell
	/// it was reached from that element's own streaming context.
	static STREAMING: glib::WeakRef<super::MoqSrc>;
}

/// The session task drives everything: it connects, follows the catalog, and
/// runs one [`Reader`] per rendition and identity. The element just starts and
/// stops it. No control-plane channel is needed because readers push to their pads
/// directly from their own task (a source pad's push *is* its streaming thread),
/// so there's nothing to marshal back onto the element.
struct SessionController {
	shutdown: watch::Sender<bool>,
	join: tokio::task::JoinHandle<()>,
	/// The reconnecting connection, held so [`stop`](Self::stop) can end it and wait for it to close.
	connection: moq_tokio::Connecting,
	/// The client behind `connection`, closed by [`stop`](Self::stop) so the close reaches the
	/// relay before `gst-launch` exits rather than leaving it to time the connection out.
	client: moq_tokio::Client,
}

impl SessionController {
	fn start(settings: ResolvedSettings, element: glib::WeakRef<super::MoqSrc>) -> Result<Self> {
		let (client, connection, origin) = connect(&settings)?;
		let task_connection = connection.clone();
		let task_element = element.clone();
		Ok(Self::spawn(client, connection, element, move |shutdown| async move {
			Session::new(task_element, shutdown, settings.max_delay)
				.run(&task_connection, &origin, &settings.broadcast)
				.await
		}))
	}

	/// Run `session` as this element's session task, reporting its error on the bus.
	fn spawn<F, Fut>(
		client: moq_tokio::Client,
		connection: moq_tokio::Connecting,
		element: glib::WeakRef<super::MoqSrc>,
		session: F,
	) -> Self
	where
		F: FnOnce(watch::Receiver<bool>) -> Fut,
		Fut: Future<Output = Result<()>> + Send + 'static,
	{
		let (shutdown_tx, shutdown_rx) = watch::channel(false);
		let task = session(shutdown_rx.clone());
		let task_connection = connection.clone();
		let join = RUNTIME.spawn(STREAMING.scope(element.clone(), async move {
			let result = task.await;
			// A session that ends on its own releases the transport now rather than at stop.
			task_connection.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
			// Stopping cuts the session short, which is not a failure.
			if let Err(err) = result
				&& !*shutdown_rx.borrow()
				&& let Some(obj) = element.upgrade()
			{
				gst::element_error!(obj, gst::CoreError::Failed, ("session error"), ["{err:?}"]);
			}
		}));

		Self {
			shutdown: shutdown_tx,
			join,
			connection,
			client,
		}
	}

	/// Stop the session, returning once its readers have removed their pads and the connection closed.
	///
	/// A dial still running once the element reached NULL would outlive the state change an application
	/// waits on before it exits (`gst-launch` exits right after).
	fn stop(self, element: &super::MoqSrc) {
		let _ = self.shutdown.send(true);

		// A reader blocked in a push returns once its pad flushes, the same unlock a GStreamer source
		// gives its streaming thread on stop. A push held up inside a downstream element is released
		// by that element leaving PAUSED, which a pipeline does before it reaches its source.
		for pad in element.src_pads() {
			let _ = pad.set_active(false);
		}

		// Reached from this element's own session task or reader (a bus sync or pad handler), waiting
		// for the session would wait on the caller's own stack. GStreamer refuses the same for its
		// sources; the connection still closes before this returns.
		let own = STREAMING
			.try_with(|streaming| streaming.upgrade().as_ref() == Some(element))
			.unwrap_or(false);
		if own {
			gst::warning!(
				CAT,
				obj = element,
				"stopped from its own streaming thread, not waiting for the session to end"
			);
		}

		let Self {
			join,
			connection,
			client,
			..
		} = self;
		crate::block_on(async move {
			// The connection outlives the session so a stop never reads as a dropped connection.
			if !own && let Err(err) = join.await {
				gst::warning!(CAT, "session task ended with error: {err:?}");
			}
			let monitor = connection.monitor();
			connection.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
			crate::connection::closed(&monitor).await;
			client.close().await;
		});
	}
}

/// The dial's configuration: versions and TLS as set, retrying without a budget.
fn connect_config(settings: &ResolvedSettings) -> moq_tokio::connect::Config {
	settings.connect.clone()
}

/// Start the reconnecting dial and the origin its announcements land in.
fn connect(
	settings: &ResolvedSettings,
) -> Result<(moq_tokio::Client, moq_tokio::Connecting, moq_net::origin::Consumer)> {
	let config = connect_config(settings);

	// The origin and the connection loop are both spawned tasks.
	let _rt = RUNTIME.enter();
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let quic = settings.quic.clone();
	let client = config.init(quic)?.with_subscriber(origin);
	let connection = client.connect(settings.url.clone());
	Ok((client, connection, consumer))
}

#[derive(Default)]
pub struct MoqSrc {
	#[cfg(test)]
	offline: tokio::sync::Notify,
	settings: Mutex<Settings>,
	session: Mutex<Option<SessionController>>,
}

#[glib::object_subclass]
impl ObjectSubclass for MoqSrc {
	const NAME: &'static str = "MoqSrc";
	type Type = super::MoqSrc;
	type ParentType = gst::Element;

	fn new() -> Self {
		Self::default()
	}
}

impl ObjectImpl for MoqSrc {
	fn properties() -> &'static [glib::ParamSpec] {
		static PROPS: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
			vec![
				glib::ParamSpecString::builder("url")
					.nick("Source URL")
					.blurb("Connect to the given URL")
					.mutable_ready()
					.build(),
				glib::ParamSpecString::builder("broadcast")
					.nick("Broadcast")
					.blurb("The broadcast name to subscribe to")
					.mutable_ready()
					.build(),
				glib::ParamSpecUInt64::builder("max-delay")
					.nick("Max delay")
					.blurb("How many milliseconds a group may trail the live edge before it is skipped")
					.default_value(crate::connection::duration_millis(DEFAULT_MAX_DELAY))
					// A SUBSCRIBE carries it as a QUIC varint, which can't hold 2^62 or more.
					.maximum((1 << 62) - 1)
					.mutable_ready()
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
			"max-delay" => settings.max_delay = Duration::from_millis(value.get().unwrap()),
			name => settings.connection.set(name, value),
		}
	}

	fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
		let settings = self.settings.lock().unwrap();
		match pspec.name() {
			"url" => settings.url.to_value(),
			"broadcast" => settings.broadcast.to_value(),
			"max-delay" => crate::connection::duration_millis(settings.max_delay).to_value(),
			name => settings.connection.get(name),
		}
	}
}

impl GstObjectImpl for MoqSrc {}
impl ElementImpl for MoqSrc {
	fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
		static META: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
			gst::subclass::ElementMetadata::new(
				"MoQ Src",
				"Source/Network/MoQ",
				"Receives media over the network via MoQ",
				"Luke Curley <kixelated@gmail.com>, Steve McFarlin <steve@stevemcfarlin.com>",
			)
		});
		Some(&*META)
	}

	fn pad_templates() -> &'static [gst::PadTemplate] {
		static PAD_TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
			vec![
				gst::PadTemplate::new(
					"video_%u",
					gst::PadDirection::Src,
					gst::PadPresence::Sometimes,
					&gst::Caps::new_any(),
				)
				.unwrap(),
				gst::PadTemplate::new(
					"audio_%u",
					gst::PadDirection::Src,
					gst::PadPresence::Sometimes,
					&gst::Caps::new_any(),
				)
				.unwrap(),
			]
		});
		PAD_TEMPLATES.as_ref()
	}

	fn change_state(&self, transition: gst::StateChange) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
		match transition {
			gst::StateChange::ReadyToPaused => {
				if let Err(err) = self.start_session() {
					gst::error!(CAT, obj = self.obj(), "failed to start session: {err:?}");
					return Err(gst::StateChangeError);
				}
				// Roll back the session we just started if the parent transition fails,
				// otherwise it would keep running while the element stays in READY.
				let Ok(success) = self.parent_change_state(transition) else {
					self.stop_session();
					return Err(gst::StateChangeError);
				};
				// A live source never prerolls.
				Ok(match success {
					gst::StateChangeSuccess::Async => gst::StateChangeSuccess::Async,
					_ => gst::StateChangeSuccess::NoPreroll,
				})
			}
			gst::StateChange::PausedToReady => {
				self.stop_session();
				self.parent_change_state(transition)
			}
			_ => self.parent_change_state(transition),
		}
	}
}

impl MoqSrc {
	fn start_session(&self) -> Result<()> {
		let settings = ResolvedSettings::try_from(self.settings.lock().unwrap().clone())?;
		let session = SessionController::start(settings, self.obj().downgrade())?;
		*self.session.lock().unwrap() = Some(session);
		Ok(())
	}

	fn stop_session(&self) {
		let session = self.session.lock().unwrap().take();
		if let Some(session) = session {
			session.stop(&self.obj());
		}
	}
}

/// The identity a rendition plays under: a change to any field restarts its stream on the same
/// pad. Caps cover codec/resolution; the container descriptor covers the wire framing (e.g. legacy
/// -> cmaf); the broadcast and track identify the media, apart from its catalog ID.
///
/// An audio rendition's catalog `warmup` rides along without being part of the shape: it matters
/// only to a join, so a changed one reaches the next reader without restarting the current one.
#[derive(Clone)]
struct Shape {
	caps: gst::Caps,
	container: hang::catalog::Container,
	track: String,
	broadcast: Option<moq_net::path::Relative>,
	warmup: Duration,
}

impl PartialEq for Shape {
	fn eq(&self, other: &Self) -> bool {
		self.caps == other.caps
			&& self.container == other.container
			&& self.track == other.track
			&& self.broadcast == other.broadcast
	}
}

/// A rendition by kind and moq track name: what a pad is kept by.
type Rendition = (TrackKind, String);

/// The session's pads by rendition, each owned by its [`PadActor`], and the renditions the latest
/// catalog lists. The pads outlive the readers and runs that stream to them, so a pipeline linked
/// by name (`s.video_0 ! ...`) keeps flowing across a restart.
#[derive(Clone, Default)]
struct Pads(Arc<Mutex<PadTable>>);

#[derive(Default)]
struct PadTable {
	pads: HashMap<Rendition, PadHandle>,
	/// The actors of retired pads, until each has ended its pad, so a release still waits for them.
	ending: Vec<tokio::task::JoinHandle<()>>,
	/// Only a listed rendition takes a pad, or keeps one once its plays are done.
	listed: HashSet<Rendition>,
}

impl Drop for PadTable {
	/// Lets each actor go once it is done, leaving its pad as is.
	fn drop(&mut self) {
		for handle in self.pads.values() {
			handle.commands.close();
		}
	}
}

/// How the session reaches a pad's [`PadActor`].
struct PadHandle {
	commands: Arc<Inbox>,
	task: tokio::task::JoinHandle<()>,
	/// A [`Command::Retire`] is queued, so a further delisting needs none.
	retiring: bool,
	/// Ends the pad at once, cutting short the play on it: the rendition was disabled.
	disable: watch::Sender<bool>,
}

/// A [`PadActor`]'s queue of commands. Unlike a channel, a reader's cancelled turn leaves it as
/// soon as the next command arrives, without waiting for the actor, so a pad blocked downstream
/// holds only its live readers' turns however often the catalog changes.
#[derive(Default)]
struct Inbox {
	/// The commands in order, and whether the session let the actor go.
	queue: Mutex<(std::collections::VecDeque<Command>, bool)>,
	ready: tokio::sync::Notify,
}

impl Inbox {
	fn send(&self, command: Command) {
		let mut queue = self.queue.lock().unwrap();
		queue
			.0
			.retain(|command| !matches!(command, Command::Play(turn) if turn.is_closed()));
		queue.0.push_back(command);
		drop(queue);
		self.ready.notify_one();
	}

	/// Let the actor go once it takes the commands already sent.
	fn close(&self) {
		self.queue.lock().unwrap().1 = true;
		self.ready.notify_one();
	}

	async fn recv(&self) -> Option<Command> {
		loop {
			{
				let mut queue = self.queue.lock().unwrap();
				if let Some(command) = queue.0.pop_front() {
					return Some(command);
				}
				if queue.1 {
					return None;
				}
			}
			self.ready.notified().await;
		}
	}
}

/// A play handed to a [`PadActor`] on its turn, with where to report why it exited.
type Handoff = (Box<Play>, oneshot::Sender<Exit>);

/// What a [`PadActor`] takes, in the order it was sent.
enum Command {
	/// A reader's turn: the actor asks it for its play once the commands before are done, then
	/// streams its track to the pad until it ends or the reader stops. A reader cancelled while it
	/// waits drops its turn, and its subscription with it.
	Play(oneshot::Sender<oneshot::Sender<Handoff>>),
	/// The catalog stopped listing the rendition: end the pad with EOS, unless it is listed again
	/// by the time the commands before are done.
	Retire,
	/// The session ended: remove the pad, after an EOS if `eos`.
	Release { eos: bool },
	/// Answer once the commands before are done.
	#[cfg(test)]
	Settled(oneshot::Sender<()>),
}

impl Pads {
	/// Play `play` on the rendition's pad, created if the session has none, once the plays sent
	/// before it are done. [`Exit::Unlisted`] if the latest catalog does not list the rendition, or
	/// the pad ends before or while it plays.
	async fn play(&self, element: &glib::WeakRef<super::MoqSrc>, rendition: &Rendition, play: Play) -> Exit {
		let turn = match self.queue(element, rendition, &play.cancel) {
			Ok(turn) => turn,
			Err(exit) => return exit,
		};
		let mut cancel = play.cancel.clone();
		let handoff = tokio::select! {
			biased;
			_ = cancel.changed() => return Exit::Done,
			handoff = turn => match handoff {
				Ok(handoff) => handoff,
				// The actor ended the pad first.
				Err(_) => return Exit::Unlisted,
			},
		};
		let (done, exit) = oneshot::channel();
		if handoff.send((Box::new(play), done)).is_err() {
			return Exit::Done;
		}
		exit.await.unwrap_or(Exit::Done)
	}

	/// Queue a turn on the rendition's pad, creating it if the session has none.
	fn queue(
		&self,
		element: &glib::WeakRef<super::MoqSrc>,
		rendition: &Rendition,
		cancel: &watch::Receiver<bool>,
	) -> std::result::Result<oneshot::Receiver<oneshot::Sender<Handoff>>, Exit> {
		let obj = element.upgrade().ok_or(Exit::Done)?;
		let mut table = self.0.lock().unwrap();
		// Checked under the lock [`Self::list`] takes, so a reader that an update cancels or delists
		// never plays behind the update's retirements.
		if *cancel.borrow() {
			return Err(Exit::Done);
		}
		if !table.listed.contains(rendition) {
			return Err(Exit::Unlisted);
		}
		let (turn, called) = oneshot::channel();
		if let Some(handle) = table.pads.get(rendition) {
			// The actor only leaves once it is out of the table.
			handle.commands.send(Command::Play(turn));
			return Ok(called);
		}

		let kind = rendition.0;
		let templ = obj
			.element_class()
			.pad_template(kind.template_name())
			.ok_or(Exit::Done)?;
		let pad = gst::Pad::builder_from_template(&templ)
			.name(kind.next_pad_name())
			.build();
		let commands = Arc::new(Inbox::default());
		commands.send(Command::Play(turn));
		let actor = PadActor {
			pads: Arc::downgrade(&self.0),
			rendition: rendition.clone(),
			pad,
			added: false,
			last: None,
		};
		let (disable, disabled) = watch::channel(false);
		let task = RUNTIME.spawn(STREAMING.scope(element.clone(), actor.run(commands.clone(), disabled)));
		table.pads.insert(
			rendition.clone(),
			PadHandle {
				commands,
				task,
				retiring: false,
				disable,
			},
		);
		Ok(called)
	}

	/// Whether the latest catalog lists the rendition.
	fn is_listed(&self, rendition: &Rendition) -> bool {
		self.0.lock().unwrap().listed.contains(rendition)
	}

	/// List what the latest catalog names, retiring each pad it no longer lists. Its actor ends it
	/// with EOS once the plays before are done, unless the rendition is listed again by then, so a
	/// delisted rendition still playing out its track keeps its tail. A `disabled` rendition's pad
	/// leaves the session now and its actor ends it as soon as a push on it returns, even when its
	/// reader missed the disable or a re-enable follows, so a re-enable always takes a new pad.
	/// Nothing once `cancel` fired, since a later run lists the pads then.
	fn list(&self, listed: HashSet<Rendition>, disabled: &HashSet<Rendition>, cancel: &watch::Receiver<bool>) {
		let mut table = self.0.lock().unwrap();
		if *cancel.borrow() {
			return;
		}
		for rendition in disabled {
			if let Some(handle) = table.pads.remove(rendition) {
				handle.disable.send_replace(true);
				table.ending.push(handle.task);
			}
		}
		// A pad is made listed, and an actor finding it listed again keeps it, so only a delisting
		// retires one. A retirement already queued judges the listing when its turn comes.
		let delisted = std::mem::replace(&mut table.listed, listed);
		let PadTable { pads, listed, .. } = &mut *table;
		for rendition in delisted.difference(listed) {
			if let Some(handle) = pads.get_mut(rendition)
				&& !std::mem::replace(&mut handle.retiring, true)
			{
				handle.commands.send(Command::Retire);
			}
		}
	}

	/// Wait for the rendition's pad to finish the commands sent so far.
	#[cfg(test)]
	async fn settled(&self, rendition: &Rendition) {
		let (settled, done) = oneshot::channel();
		if let Some(handle) = self.0.lock().unwrap().pads.get(rendition) {
			handle.commands.send(Command::Settled(settled));
		}
		let _ = done.await;
	}

	/// Remove every pad once nothing streams to them any more, after an EOS if `eos`.
	async fn release(&self, eos: bool) {
		let (pads, ending) = {
			let mut table = self.0.lock().unwrap();
			(std::mem::take(&mut table.pads), std::mem::take(&mut table.ending))
		};
		for handle in pads.values() {
			handle.commands.send(Command::Release { eos });
		}
		for task in pads.into_values().map(|handle| handle.task).chain(ending) {
			let _ = task.await;
		}
	}
}

/// Owns one rendition's pad and every event on it, taking its [`Command`]s one at a time: a play
/// runs to its end before the next command, so stream-starts, caps, segments, and EOS on the pad
/// never interleave between readers. Leaves once it ends the pad, or the session drops its pads.
struct PadActor {
	pads: std::sync::Weak<Mutex<PadTable>>,
	rendition: Rendition,
	pad: gst::Pad,
	/// Set once a play added the pad to the element.
	added: bool,
	/// Updated by the sole writer, after downstream accepts a buffer.
	last: Option<Pushed>,
}

/// The last group pushed on this pad. A new play starts with a fresh decoder, so it
/// must skip the whole group even if the previous play stopped partway through it.
struct Pushed {
	path: moq_net::Path,
	identity: moq_net::Identity,
	track: String,
	group: u64,
}

impl PadActor {
	/// Take `commands` until the pad ends, or at once once `disabled`. A disable cuts short the
	/// play on the pad, which reports [`Exit::Unlisted`] so its follower starts it again on a new
	/// pad if the rendition is enabled again, and drops the turns queued behind it.
	async fn run(mut self, commands: Arc<Inbox>, mut disabled: watch::Receiver<bool>) {
		loop {
			// A closed sender is a released or dropped pad, which the commands end.
			let command = tokio::select! {
				biased;
				Ok(_) = disabled.wait_for(|disabled| *disabled) => return self.ended(),
				command = commands.recv() => command,
			};
			let Some(command) = command else {
				return;
			};
			match command {
				Command::Play(turn) => {
					let (handoff, handed) = oneshot::channel();
					// A reader cancelled while it waited dropped its turn, or drops this ask.
					if turn.send(handoff).is_err() {
						continue;
					}
					let Ok((play, done)) = handed.await else {
						continue;
					};
					let exit = tokio::select! {
						biased;
						Ok(_) = disabled.wait_for(|disabled| *disabled) => Exit::Unlisted,
						exit = self.play(*play) => exit,
					};
					let _ = done.send(exit);
				}
				// A turn queued behind the retirement drops here, which its reader takes as unlisted.
				Command::Retire if self.retired() => return self.ended(),
				Command::Retire => {}
				Command::Release { eos } => return self.end(eos),
				#[cfg(test)]
				Command::Settled(settled) => {
					let _ = settled.send(());
				}
			}
		}
	}

	/// Start a new stream on the pad and stream `play` to it. The finished record is checked only
	/// now, since the play before records its track as finished before it lets go.
	async fn play(&mut self, play: Play) -> Exit {
		// Check cancellation last: if a handoff already forgot this track's finish,
		// Follower::start has also cancelled this play.
		if play
			.finished
			.contains(&self.rendition, &play.shape.track, play.attached)
			|| *play.cancel.borrow()
		{
			return Exit::Done;
		}
		let name = &self.rendition.1;
		// A pad appears only once its track is live, so a pad downstream can link to is a promise
		// that the rendition is actually flowing. A kept pad starts a new stream on it, with caps
		// pushed even when they differ, so a format downstream can't take fails loudly as
		// not-negotiated rather than going quiet.
		if self.added {
			tokio::task::block_in_place(|| begin(&self.pad, name, &play.shape.caps));
		} else {
			let Some(obj) = play.element.upgrade() else {
				return Exit::Done;
			};
			if self.pad.set_active(true).is_err() {
				return Exit::Done;
			}
			// `add_pad` runs the application's `pad-added` handler, which may block on another
			// element sharing this runtime, so the worker's other tasks move off it first.
			let added = tokio::task::block_in_place(|| {
				begin(&self.pad, name, &play.shape.caps);
				obj.add_pad(&self.pad)
			});
			if added.is_err() {
				return Exit::Done;
			}
			self.added = true;
		}
		play.live.store(true, Ordering::Release);
		// Stop flushes only the pads it finds, and this one may have been added just after, while
		// this reader's cancel is still on its way. Flushing it here keeps a push from blocking
		// stop.
		if *play.shutdown.borrow() {
			let _ = self.pad.set_active(false);
		}
		play.stream(&self.pad, &self.rendition, &mut self.last).await;
		Exit::Done
	}

	/// Whether the rendition is still delisted, taking the pad out of the session if so. Its actor
	/// stays in [`PadTable::ending`] until it ended the pad. A pad the session already released is
	/// ended by its release instead.
	fn retired(&self) -> bool {
		let Some(pads) = self.pads.upgrade() else {
			return false;
		};
		let mut table = pads.lock().unwrap();
		let PadTable { pads, ending, listed } = &mut *table;
		let Some(handle) = pads
			.get_mut(&self.rendition)
			.filter(|handle| handle.task.id() == tokio::task::id())
		else {
			return false;
		};
		handle.retiring = false;
		if listed.contains(&self.rendition) {
			return false;
		}
		let handle = pads.remove(&self.rendition).expect("checked above");
		ending.push(handle.task);
		true
	}

	/// End a pad the session already let go, and leave [`PadTable::ending`].
	fn ended(&self) {
		self.end(true);
		if let Some(pads) = self.pads.upgrade() {
			let id = tokio::task::id();
			pads.lock().unwrap().ending.retain(|task| task.id() != id);
		}
	}

	fn end(&self, eos: bool) {
		if eos {
			let _ = tokio::task::block_in_place(|| self.pad.push_event(gst::event::Eos::new()));
		}
		let _ = self.pad.set_active(false);
		if let Some(parent) = self.pad.parent_element() {
			let _ = parent.remove_pad(&self.pad);
		}
	}
}

/// What a session shares with every run, follower, and reader it starts, handed down as one
/// context rather than argument by argument.
#[derive(Clone)]
struct Session {
	element: glib::WeakRef<super::MoqSrc>,
	/// How far a group may trail the live edge before a reader skips it.
	max_delay: Duration,
	/// Outlive every run, so a pipeline linked by name (`s.video_0 ! ...`) keeps flowing across a
	/// restart.
	pads: Pads,
	/// Set by [`SessionController::stop`] before it flushes the pads.
	shutdown: watch::Receiver<bool>,
}

/// The current catalog run. Its timeline survives a return of the same identity.
struct Run {
	id: Option<moq_net::Identity>,
	timelines: Arc<Mutex<Timelines>>,
	cancel: watch::Sender<bool>,
}

impl Session {
	/// A session for `element`, with no pads yet.
	fn new(element: glib::WeakRef<super::MoqSrc>, shutdown: watch::Receiver<bool>, max_delay: Duration) -> Self {
		Self {
			element,
			max_delay,
			pads: Pads::default(),
			shutdown,
		}
	}

	/// Wait for the dial, then follow `path` until the connection is lost for good or `shutdown`
	/// fires.
	async fn run(
		&self,
		connecting: &moq_tokio::Connecting,
		origin: &moq_net::origin::Consumer,
		path: &str,
	) -> Result<()> {
		// Stop closes the connection only after the session ends, so the dial races shutdown here.
		let mut shutdown = self.shutdown.clone();
		let connection = tokio::select! {
			established = kio::wait(|waiter| connecting.poll_established(waiter)) => established?,
			_ = shutdown.changed() => return Ok(()),
		};

		// A temporary disconnect keeps the origin alive; only a terminal failure closes the loop.
		let lost = async {
			match connection.closed().await {
				Ok(()) => anyhow::anyhow!("connection closed"),
				Err(err) => anyhow::Error::from(err).context("connection closed"),
			}
		};
		self.follow_path(origin, path, lost).await
	}

	/// Follow the path's announcements for the whole session: play on a start, switch to the new
	/// broadcast on a restart, and hold the pads from an end until the next start. Returns once
	/// `shutdown` fires, `lost` resolves, or the origin closes, after releasing the pads.
	async fn follow_path(
		&self,
		origin: &moq_net::origin::Consumer,
		path: &str,
		lost: impl Future<Output = anyhow::Error>,
	) -> Result<()> {
		let mut follow = origin.follow(path, None)?;
		let mut shutdown = self.shutdown.clone();
		let mut runs = tokio::task::JoinSet::new();
		let mut latest: Option<Run> = None;
		let mut lost = std::pin::pin!(lost);

		tracing::info!(%path, "waiting for broadcast to be announced");
		let result = loop {
			let broadcast = tokio::select! {
				_ = shutdown.changed() => break Ok(()),
				err = &mut lost => break Err(err),
				event = follow.available() => match event {
					Ok(Some(broadcast)) => {
						tracing::info!(%path, identity = ?broadcast.info().identity, "online");
						Some(broadcast)
					}
					Ok(None) => {
						tracing::info!(%path, "offline, holding pads until it returns");
						#[cfg(test)]
						if let Some(element) = self.element.upgrade() {
							element.imp().offline.notify_one();
						}
						None
					}
					Err(moq_net::Error::Closed) => break Ok(()),
					Err(err) => break Err(anyhow::Error::from(err).context("broadcast refused")),
				},
				joined = runs.join_next(), if !runs.is_empty() => match joined.expect("guarded by is_empty") {
					Ok(Ok(())) => None,
					Ok(Err(err)) => break Err(err),
					Err(err) => break Err(anyhow::Error::from(err).context("run panicked")),
				},
			};

			if let Some(broadcast) = broadcast {
				// Cut over at once: the old run's readers hand their pads back without waiting for their
				// subscriptions to end.
				let id = broadcast.info().identity.clone();
				let timelines = latest
					.take()
					.and_then(|run| {
						let _ = run.cancel.send(true);
						// A cancelled follower may still be winding down. Give the next
						// run its own map while sharing the actual segment mappings.
						(id.is_some() && run.id == id)
							.then(|| Arc::new(Mutex::new(run.timelines.lock().unwrap().clone())))
					})
					.unwrap_or_default();
				let source = moq_mux::Source::pinned(origin.clone(), broadcast);
				let (cancel, mut cancelled) = watch::channel(false);
				latest = Some(Run {
					id,
					timelines: timelines.clone(),
					cancel,
				});
				let session = self.clone();
				runs.spawn_on(
					STREAMING.scope(self.element.clone(), async move {
						session.follow_catalog(source, timelines, &mut cancelled).await
					}),
					RUNTIME.handle(),
				);
			}
		};

		if let Some(run) = latest {
			let _ = run.cancel.send(true);
		}
		while runs.join_next().await.is_some() {}
		// A stop removes the pads; anything else ends the stream downstream first.
		let eos = !*shutdown.borrow();
		self.pads.release(eos).await;
		result
	}

	/// Follow one broadcast's catalog, with one [`Follower`] per broadcast its renditions reference.
	/// Returns once the catalog closes and the last follower drains, or `cancel` fires. The pads stay
	/// with the session, except those of renditions the catalog retired.
	async fn follow_catalog(
		&self,
		source: moq_mux::Source,
		timelines: Arc<Mutex<Timelines>>,
		cancel: &mut watch::Receiver<bool>,
	) -> Result<()> {
		let broadcast = source.broadcast();
		// A restart can drop the resolved publisher before this run first gets polled. Treat
		// loss at subscription the same as loss during reading, so an obsolete run cannot fail
		// the session that is already following its replacement.
		let subscribing = moq_mux::catalog::Consumer::<()>::new(&broadcast, moq_mux::catalog::CatalogFormat::Hang);
		let mut catalog_consumer = tokio::select! {
			biased;
			_ = cancel.changed() => return Ok(()),
			subscribed = subscribing => match subscribed {
				Ok(consumer) => consumer,
				Err(err) if catalog_lost(&err) => {
					tracing::warn!(%err, "catalog lost before subscribing, holding pads");
					return Ok(());
				}
				Err(err) => return Err(anyhow::Error::from(err).context("subscribe to catalog")),
			},
		};

		// Follow the catalog for the whole run and reconcile against every update, rather than
		// building the renditions once from the first frame. This covers reactive publishers (the
		// browser via @moq/hang) that announce an empty catalog before their encoder configures, then
		// add renditions a beat later, as well as renditions appearing, disappearing, or changing
		// codec/resolution mid-stream.
		let (stop, stopped) = watch::channel(false);
		let playback = Playback {
			session: self.clone(),
			broadcast: broadcast.clone(),
			timelines,
			stop: stopped,
		};
		let mut followers: HashMap<moq_net::Path, Followed> = HashMap::new();
		// Woken when a follower runs out of renditions, so the run can let it go without waiting for
		// another catalog update.
		let emptied = Arc::new(tokio::sync::Notify::new());
		// The followers, and the retirements of pads the catalog no longer lists.
		let mut tasks = tokio::task::JoinSet::new();
		let mut catalog_closed = false;
		let mut result = Ok(());

		loop {
			if catalog_closed && tasks.is_empty() {
				break;
			}

			tokio::select! {
				biased;
				// Ended by a restart, or the session ending.
				_ = cancel.changed() => break,
				_ = tasks.join_next(), if !tasks.is_empty() => {}
				_ = emptied.notified() => followers.retain(|_, follower| !follower.plan.is_closed() && !follower.idle()),
				// The guard stops us polling a closed catalog track (which would spin the loop
				// returning None) while the followers drain.
				next = catalog_consumer.next(), if !catalog_closed => match next {
					Ok(Some(catalog)) => reconcile(&catalog.value, &source, &playback, &mut followers, &mut tasks, &emptied, cancel),
					// Catalog track closed. Don't stop the followers: let each reader reach its natural
					// end, and just stop reconciling while they drain.
					//
					// That includes a reader still resolving its subscription, which is
					// indistinguishable here from one that has simply not been polled yet: a final
					// snapshot naming a track the publisher does serve arrives this way, and stopping on
					// "not live yet" would drop it. Whether a rendition will ever be served is the
					// publisher's to answer, and ending the broadcast is where it does: every name it
					// never served resolves with an error, which fails that reader's subscribe and ends
					// it.
					Ok(None) => catalog_closed = true,
					Err(err) if catalog_lost(&err) => {
						tracing::warn!(%err, "catalog lost, holding pads");
						catalog_closed = true;
					}
					Err(err) => {
						result = Err(anyhow::Error::from(err).context("read catalog"));
						break;
					}
				},
			}

			if catalog_closed {
				for (_, follower) in followers.drain() {
					follower.plan.send_modify(|plan| plan.closed = true);
				}
			}
		}

		// Stop every follower, then wait for each to hand its pads back. On the clean catalog-closed
		// exit the tasks already drained, so this is a no-op.
		let _ = stop.send(true);
		while tasks.join_next().await.is_some() {}

		result
	}
}

/// Whether a failure is the source going away (its session closing, or its route going), which
/// holds the pads for the next start. A verdict is not: no restart answers a path that names
/// nothing, a token that doesn't grant it, or malformed content, so it fails the session.
fn source_lost(err: &moq_net::Error) -> bool {
	err.retry() != moq_net::Retry::Never
}

/// [`source_lost`] for a catalog read, where anything but a transport failure is malformed.
fn catalog_lost(err: &moq_mux::Error) -> bool {
	match err {
		moq_mux::Error::Moq(err) => source_lost(err),
		_ => false,
	}
}

/// Bring the run in line with `catalog`: list its renditions on the pads, retiring the pads of
/// those it dropped, and hand each referenced broadcast's follower the renditions that read it.
///
/// Infallible by design: every way a single rendition can be unusable (unsupported codec,
/// malformed init, a reference that escapes the root) skips just that rendition, so one bad entry
/// in the catalog can never tear down the ones already streaming.
fn reconcile(
	catalog: &moq_mux::catalog::hang::Catalog,
	source: &moq_mux::Source,
	playback: &Playback,
	followers: &mut HashMap<moq_net::Path, Followed>,
	tasks: &mut tokio::task::JoinSet<()>,
	emptied: &Arc<tokio::sync::Notify>,
	cancel: &watch::Receiver<bool>,
) {
	// Read what the players select: every enabled rendition in a container this build knows.
	let mut playable = catalog.clone();
	moq_mux::select::Broadcast::default()
		.video(Default::default())
		.audio(Default::default())
		.retain(&mut playable);

	// Build the desired shape for each rendition. This is deliberately cheap: caps come from the
	// catalog config and the container is just the hang descriptor. The reader parses the wire
	// container (which re-parses the CMAF init) when it starts, so an unchanged rendition costs
	// nothing here. A rendition whose caps we can't build (unsupported codec) is logged and
	// skipped.
	let mut desired: HashMap<Rendition, Shape> = HashMap::new();
	let mut insert = |name: &String,
	                  kind,
	                  caps: Result<gst::Caps>,
	                  container: &hang::catalog::Container,
	                  warmup: Option<Duration>,
	                  reference: &dyn hang::catalog::Reference| match caps {
		Ok(caps) => {
			let shape = Shape {
				caps,
				container: container.clone(),
				track: reference.track(name).to_string(),
				broadcast: reference.broadcast().cloned(),
				warmup: warmup.unwrap_or_default(),
			};
			desired.insert((kind, name.clone()), shape);
		}
		Err(err) => gst::warning!(CAT, "ignoring {kind:?} rendition {name}: {err:?}"),
	};
	for (name, config) in &playable.video.renditions {
		insert(
			name,
			TrackKind::Video,
			video_caps(config),
			&config.container,
			None,
			config,
		);
	}
	for (name, config) in &playable.audio.renditions {
		insert(
			name,
			TrackKind::Audio,
			audio_caps(config),
			&config.container,
			config.warmup,
			config,
		);
	}

	// Only an enabled rendition keeps a pad: a disabled one's pad ends, and a re-enable takes a new
	// one like any rendition the catalog adds. Listed before any follower hears of the update, so a
	// reader it stops can't claim a pad.
	let listed = desired.keys().cloned().collect();
	// A disabled reader stops now, where one the catalog dropped plays out its tail.
	let disabled: Arc<HashSet<Rendition>> = Arc::new(
		catalog
			.video
			.renditions
			.iter()
			.filter(|(_, config)| !config.enabled)
			.map(|(name, _)| (TrackKind::Video, name.clone()))
			.chain(
				catalog
					.audio
					.renditions
					.iter()
					.filter(|(_, config)| !config.enabled)
					.map(|(name, _)| (TrackKind::Audio, name.clone())),
			)
			.collect(),
	);
	playback.session.pads.list(listed, &disabled, cancel);

	let mut plans: HashMap<moq_net::Path, Plan> = HashMap::new();
	for (rendition, shape) in desired {
		let Some(path) = source.resolve_reference(shape.broadcast.as_ref()) else {
			gst::warning!(
				CAT,
				"ignoring rendition {}: its broadcast escapes the root",
				rendition.1
			);
			continue;
		};
		plans.entry(path).or_default().renditions.insert(rendition, shape);
	}
	playback
		.timelines
		.lock()
		.unwrap()
		.siblings
		.retain(|path, _| plans.contains_key(path));
	for plan in plans.values_mut() {
		plan.disabled = disabled.clone();
	}

	// A broadcast no enabled rendition reads any more stops its readers, apart from a delisted
	// one playing out its tail. Its follower stays reachable, with its finished records, while a
	// delisted one drains, so a relist reaches it rather than a new follower. Once it plays nothing,
	// the run lets it go.
	followers.retain(|path, follower| {
		// A follower whose broadcast failed exited, and this update follows it again.
		if follower.plan.is_closed() {
			return false;
		}
		let plan = plans.remove(path).unwrap_or_else(|| Plan {
			disabled: disabled.clone(),
			..Default::default()
		});
		follower.plan.send_replace(plan);
		!follower.idle()
	});
	for (path, plan) in plans {
		// Follow without waiting: an unavailable sibling must not park the catalog loop and hold
		// up every other rendition. The follower resolves its identities under the run.
		let shape = plan.renditions.values().next().expect("a plan names a rendition");
		let identities = match source.follow(shape.broadcast.as_ref()) {
			Ok(identities) => identities,
			Err(err) => {
				gst::warning!(CAT, "ignoring the renditions of {path}: {err:?}");
				continue;
			}
		};
		let (plan_tx, plan) = watch::channel(plan);
		let (empty_tx, empty) = watch::channel(false);
		let follower_task = Follower {
			playback: playback.clone(),
			path: path.clone(),
			renditions: HashMap::new(),
			readers: tokio::task::JoinSet::new(),
			current: None,
			finished: Finished::default(),
			started: 0,
			starts: 0,
			next_id: 0,
			empty: empty_tx,
			emptied: emptied.clone(),
		}
		.run(identities, plan);
		tasks.spawn_on(
			STREAMING.scope(playback.session.element.clone(), follower_task),
			RUNTIME.handle(),
		);
		followers.insert(path, Followed { plan: plan_tx, empty });
	}
}

/// A [`Follower`] as its run reaches it.
struct Followed {
	plan: watch::Sender<Plan>,
	/// Set while it plays no rendition.
	empty: watch::Receiver<bool>,
}

impl Followed {
	/// Whether nothing reaches it again: it plays nothing and was asked for nothing. Judged against
	/// the plan sent last, so a plan it has yet to take keeps it.
	fn idle(&self) -> bool {
		*self.empty.borrow() && self.plan.borrow().renditions.is_empty()
	}
}

/// What one broadcast run shares with every follower and reader it starts. The session survives a
/// broadcast switch. Only the same identity keeps its timing.
#[derive(Clone)]
struct Playback {
	session: Session,
	/// The catalog's broadcast. A sibling outlives its closed catalog until it ends.
	broadcast: moq_net::broadcast::Consumer,
	/// Shared by the catalog's own renditions and the first identity of each sibling.
	timelines: Arc<Mutex<Timelines>>,
	/// Set once the run ends, stopping every follower.
	stop: watch::Receiver<bool>,
}

/// The renditions a run asks one [`Follower`] to play.
#[derive(Clone, Default)]
struct Plan {
	renditions: HashMap<Rendition, Shape>,
	/// The catalog closed: the renditions no longer change. The catalog's own follower ends once
	/// its readers drain, and a sibling's keeps following its identities until the catalog's
	/// broadcast ends.
	closed: bool,
	/// Every rendition the catalog names but disables, whose reader stops at once rather than
	/// playing out its tail as a removed one does.
	disabled: Arc<HashSet<Rendition>>,
}

/// Follows the identities at one path and plays the renditions that read it on each in turn: a
/// start reads them on that identity, an end idles their pads, and another identity taking over
/// restarts each stream on the same pad. The same identity returning resumes its state. The
/// catalog's own broadcast is a single identity that never ends.
///
/// It owns its renditions' readers and the state of the identity they read, so whether a
/// rendition is reading, idle, or playing out its tail is its own state rather than a task's.
struct Follower {
	playback: Playback,
	path: moq_net::Path,
	renditions: HashMap<Rendition, Entry>,
	readers: tokio::task::JoinSet<(Rendition, u64, Exit)>,
	/// The identity last started, which a return resumes.
	current: Option<Current>,
	/// Shared with the readers.
	finished: Finished,
	/// How many identities started, numbering each.
	started: u64,
	/// How many times any identity started, a return included.
	starts: u64,
	next_id: u64,
	/// The run's [`Followed::empty`].
	empty: watch::Sender<bool>,
	/// Woken as [`Self::empty`] sets, so the run checks whether to let it go.
	emptied: Arc<tokio::sync::Notify>,
}

/// The identity a [`Follower`] reads.
struct Current {
	/// Released at its end, so an offline sibling holds none of its state.
	identity: Option<moq_net::broadcast::Consumer>,
	/// Its route's identity, which a return is recognized by.
	id: Option<moq_net::Identity>,
	/// Shared by every rendition reading the identity, so their first frames fix one mapping for
	/// all of them.
	timeline: Arc<Timeline>,
	/// Its number among the follower's identities.
	serial: u64,
	/// Its number among the follower's starts, which a return does not keep.
	start: u64,
}

/// The identity a reader reads, and the start of it that the reader belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Attached {
	/// The identity's [`Current::serial`].
	serial: u64,
	/// The identity's [`Current::start`].
	start: u64,
}

/// A rendition a [`Follower`] plays.
struct Entry {
	shape: Shape,
	reading: Reading,
}

/// Whether a rendition reads the current identity.
enum Reading {
	/// No reader: no identity yet, or one that does not serve it.
	Idle,
	Reader(ReaderHandle),
	/// Delisted while reading: plays out the identity it reads, then leaves.
	Draining(ReaderHandle),
}

impl Reading {
	/// The running reader, draining or not.
	fn reader(&self) -> Option<&ReaderHandle> {
		match self {
			Reading::Idle => None,
			Reading::Reader(reader) | Reading::Draining(reader) => Some(reader),
		}
	}
}

/// A running [`Reader`], cancelled when dropped.
struct ReaderHandle {
	id: u64,
	/// Set once the reader's play has the rendition's pad.
	live: Arc<AtomicBool>,
	cancel: watch::Sender<bool>,
}

impl Drop for ReaderHandle {
	fn drop(&mut self) {
		let _ = self.cancel.send(true);
	}
}

impl Follower {
	/// Play the renditions `plan` names on each identity until the plan closes and the last reader
	/// drains, the run stops, or the broadcast fails.
	async fn run(mut self, mut identities: moq_mux::follow::Identities, mut plan: watch::Receiver<Plan>) {
		let mut stop = self.playback.stop.clone();
		// The catalog's own broadcast is ready at once, so its renditions play even when the
		// catalog closed before this follower ran.
		match identities.poll_next(&kio::Waiter::noop()) {
			std::task::Poll::Ready(Ok(Some(identity))) => self.start(identity),
			std::task::Poll::Ready(Err(err)) => {
				gst::warning!(CAT, "lost {}: {err:?}", self.path);
				return;
			}
			_ => {}
		}
		let catalog = self.playback.broadcast.clone();
		let sibling = self.path != catalog.info().path;
		let first = plan.borrow_and_update().clone();
		// Taking plan updates, until the catalog closes or stops referencing this path.
		let mut listening = !first.closed;
		// Following identities, which a sibling does past its catalog's close.
		let mut following = listening || sibling;
		self.apply(first);
		self.play();

		loop {
			// Done once nothing it reads remains, or nothing is left to read and no plan can add
			// any: a closed catalog stops renditions changing.
			if (!following || !listening && self.renditions.is_empty()) && self.readers.is_empty() {
				break;
			}
			let empty = self.renditions.is_empty();
			if self
				.empty
				.send_if_modified(|was| std::mem::replace(was, empty) != empty)
				&& empty
			{
				self.emptied.notify_one();
			}

			tokio::select! {
				biased;
				_ = stop.changed() => break,
				changed = plan.changed(), if listening => match changed {
					Ok(()) => {
						let next = plan.borrow_and_update().clone();
						listening = !next.closed;
						following = listening || sibling;
						let fresh = self.apply(next);
						// The final plan starts what it adds or reshapes, but restarts no reader
						// that already ended.
						match listening {
							true => self.play(),
							false => self.play_where(|rendition| fresh.contains(rendition)),
						}
					}
					// No rendition reads this path any more.
					Err(_) => {
						(listening, following) = (false, false);
						self.apply(Plan::default());
					}
				},
				Some(joined) = self.readers.join_next() => {
					if let Ok((rendition, id, exit)) = joined {
						self.exited(rendition, id, exit);
					}
				}
				event = identities.next(), if following => match event {
					Ok(Some(identity)) => {
						gst::info!(CAT, "{} is online, starting its renditions", self.path);
						self.start(identity);
					}
					Ok(None) => {
						gst::info!(CAT, "{} is offline, holding its pads", self.path);
						self.offline();
					}
					Err(err) => {
						gst::warning!(CAT, "lost {}: {err:?}", self.path);
						break;
					}
				},
				// The catalog's broadcast ended after its catalog: the run is offline, so its
				// sibling renditions idle with it.
				_ = catalog.closed(), if following && !listening => {
					following = false;
					self.offline();
				}
			}
		}

		self.renditions.clear();
		while self.readers.join_next().await.is_some() {}
	}

	/// Bring the renditions in line with `plan`, stopping each one reshaped or gone, and return
	/// those added or reshaped. [`Self::play`] starts the rest.
	fn apply(&mut self, plan: Plan) -> HashSet<Rendition> {
		let Plan {
			renditions: mut wanted,
			disabled,
			..
		} = plan;
		let pads = &self.playback.session.pads;
		let mut fresh = HashSet::new();
		self.renditions
			.retain(|rendition, entry| match wanted.remove(rendition) {
				Some(shape) => {
					// A new shape hands the pad to a new reader, and any shape keeps the latest
					// warmup for the next one.
					let reshaped = shape != entry.shape;
					entry.shape = shape;
					entry.reading = match std::mem::replace(&mut entry.reading, Reading::Idle) {
						_ if reshaped => {
							fresh.insert(rendition.clone());
							Reading::Idle
						}
						Reading::Reader(reader) | Reading::Draining(reader) => Reading::Reader(reader),
						Reading::Idle => Reading::Idle,
					};
					true
				}
				// A delisted rendition plays out the identity it reads, then leaves. One that never
				// took its pad, or that is disabled or now reads another broadcast, stops now.
				None => {
					let drains = !pads.is_listed(rendition)
						&& !disabled.contains(rendition)
						&& entry
							.reading
							.reader()
							.is_some_and(|reader| reader.live.load(Ordering::Acquire));
					if !drains {
						return false;
					}
					// A later catalog update finds it already draining: it keeps playing out.
					if let Reading::Reader(reader) | Reading::Draining(reader) =
						std::mem::replace(&mut entry.reading, Reading::Idle)
					{
						entry.reading = Reading::Draining(reader);
					}
					true
				}
			});
		for (rendition, shape) in wanted {
			fresh.insert(rendition.clone());
			self.renditions.insert(
				rendition,
				Entry {
					shape,
					reading: Reading::Idle,
				},
			);
		}
		self.forget();
		fresh
	}

	/// Read `identity`, which took over from any before it.
	fn start(&mut self, identity: moq_net::broadcast::Consumer) {
		// Announced again without an end, its readers carry on.
		if let Some(Current {
			identity: Some(current),
			..
		}) = &self.current
			&& current.is_clone(&identity)
		{
			self.play();
			return;
		}

		// An identity served again keeps its timeline and the tracks it finished.
		let id = identity.info().identity.clone();
		let resumed = self
			.current
			.as_ref()
			.filter(|current| id.is_some() && current.id == id)
			.map(|current| (current.serial, current.timeline.clone()));
		let (serial, timeline) = match resumed {
			Some(resumed) => resumed,
			None => {
				self.started += 1;
				let mut timelines = self.playback.timelines.lock().unwrap();
				let timeline = if self.path == self.playback.broadcast.info().path {
					timelines.common.clone()
				} else {
					timelines.sibling(&self.path, &id)
				};
				(self.started, timeline)
			}
		};
		self.starts += 1;
		self.current = Some(Current {
			identity: Some(identity),
			id,
			timeline,
			serial,
			start: self.starts,
		});
		// Cancel old readers before removing their finish records (see PadActor::play).
		self.idle();
		self.forget();
		self.play();
	}

	/// Drop the state no return can resume: the records of an identity other than the current
	/// one, and of a retired pad.
	fn forget(&mut self) {
		let current = self.current.as_ref().map(|current| current.serial);
		let pads = &self.playback.session.pads;
		self.finished
			.retain(|rendition, serial| pads.is_listed(rendition) && Some(serial) == current);
	}

	/// The identity ended: release it and idle until the next one.
	fn offline(&mut self) {
		if let Some(current) = &mut self.current {
			current.identity = None;
		}
		self.idle();
	}

	/// Stop reading the identity. A draining rendition leaves with it.
	fn idle(&mut self) {
		self.renditions
			.retain(|_, entry| !matches!(entry.reading, Reading::Draining(_)));
		for entry in self.renditions.values_mut() {
			entry.reading = Reading::Idle;
		}
	}

	/// Start a reader on the current identity for each rendition without one that it may serve.
	fn play(&mut self) {
		self.play_where(|_| true);
	}

	/// [`Self::play`] for the renditions `only` accepts.
	fn play_where(&mut self, only: impl Fn(&Rendition) -> bool) {
		let Some(current) = &self.current else {
			return;
		};
		let Some(identity) = &current.identity else {
			return;
		};
		for (rendition, entry) in &mut self.renditions {
			if matches!(entry.reading, Reading::Idle) && only(rendition) {
				self.next_id += 1;
				let (cancel, cancelled) = watch::channel(false);
				let live = Arc::new(AtomicBool::new(false));
				let reader = Reader {
					playback: self.playback.clone(),
					rendition: rendition.clone(),
					shape: entry.shape.clone(),
					identity: identity.clone(),
					attached: Attached {
						serial: current.serial,
						start: current.start,
					},
					timeline: current.timeline.clone(),
					finished: self.finished.clone(),
					live: live.clone(),
					cancel: cancelled,
				};
				let (rendition, id) = (rendition.clone(), self.next_id);
				self.readers.spawn_on(
					STREAMING.scope(self.playback.session.element.clone(), async move {
						let exit = reader.run().await;
						(rendition, id, exit)
					}),
					RUNTIME.handle(),
				);
				entry.reading = Reading::Reader(ReaderHandle { id, live, cancel });
			}
		}
	}

	/// The rendition's reader `id` exited on its own.
	fn exited(&mut self, rendition: Rendition, id: u64, exit: Exit) {
		let Some(entry) = self.renditions.get_mut(&rendition) else {
			return;
		};
		if entry.reading.reader().is_none_or(|reader| reader.id != id) {
			return;
		}
		if let Reading::Draining(_) = std::mem::replace(&mut entry.reading, Reading::Idle) {
			self.renditions.remove(&rendition);
		} else if let Exit::Unlisted = exit
			&& self.playback.session.pads.is_listed(&rendition)
		{
			// Its pad went while the rendition was delisted or disabled and listed again, which the
			// plan coalesced.
			self.play();
		}
	}
}

/// Why a [`Reader`] exited.
enum Exit {
	/// It is done with the identity.
	Done,
	/// It lost its pad: the catalog did not list the rendition when it went to claim one, or the
	/// pad ended first or under it. Its follower starts it again if the rendition is listed.
	Unlisted,
}

/// One rendition reading one identity: everything [`Follower::play`] hands a task it spawns.
struct Reader {
	playback: Playback,
	rendition: Rendition,
	shape: Shape,
	identity: moq_net::broadcast::Consumer,
	attached: Attached,
	timeline: Arc<Timeline>,
	/// The follower's [`Follower::finished`].
	finished: Finished,
	/// Shared with this reader's [`ReaderHandle::live`].
	live: Arc<AtomicBool>,
	cancel: watch::Receiver<bool>,
}

impl Reader {
	/// Subscribe to the track, then hand it to the rendition's pad to play until the track ends,
	/// errors, its identity stops serving, or `cancel` fires. The pad stays with the session
	/// either way.
	async fn run(self) -> Exit {
		let Reader {
			playback,
			rendition,
			shape,
			identity,
			attached,
			timeline,
			finished,
			live,
			mut cancel,
		} = self;
		let Session {
			element,
			max_delay,
			pads,
			shutdown,
		} = playback.session;
		let (kind, name) = (rendition.0, &rendition.1);

		// An identity that already played this track to its end on the pad would replay its last
		// group.
		if finished.contains(&rendition, &shape.track, attached) {
			return Exit::Done;
		}

		// Resolves once the publisher answers, with the track info or with an error (which is what
		// ending a broadcast produces for a name nobody served). A publisher that answers neither
		// leaves this waiting, so racing `cancel` keeps such a reader reapable, and holding the
		// wait here keeps it off every other rendition.
		// The catalog warmup reaches that much further back for a decoder to start clean. No min:
		// the pipeline's own latency is unknown here, so a missing group is waited for the max delay.
		let playout =
			moq_mux::container::Playout::new(moq_mux::container::Delay::default().with_max(max_delay), shape.warmup);
		let mut range = moq_net::track::Range::ALL;
		if !max_delay.is_zero() || !shape.warmup.is_zero() {
			range.order = moq_net::track::Order::Ascending;
		}
		let subscriber = tokio::select! {
			_ = cancel.changed() => return Exit::Done,
			subscriber = async {
				identity
					.track(&shape.track)?
					.subscribe(playout.subscription(range.into()))
					.await
			} => match subscriber {
				Ok(subscriber) => subscriber,
				// The identity went while subscribing: that is its end, not this rendition's.
				Err(_) if identity.is_closed() => return Exit::Done,
				Err(err) => {
					gst::warning!(CAT, "track {name} failed to subscribe: {err:?}");
					return Exit::Done;
				}
			}
		};
		let container = match moq_mux::catalog::hang::Wire::new(
			&shape.container,
			match kind {
				TrackKind::Video => moq_mux::container::Kind::Video,
				TrackKind::Audio => moq_mux::container::Kind::Audio,
			},
		) {
			Ok(container) => container,
			Err(err) => {
				gst::warning!(CAT, "ignoring rendition {name}: {err:?}");
				return Exit::Done;
			}
		};
		let track = playout.consumer(subscriber, container);

		// Only a rendition that gets this far claims a pad id.
		let play = Play {
			element: element.clone(),
			shape,
			track,
			identity,
			attached,
			timeline,
			finished,
			live,
			cancel,
			shutdown,
		};
		pads.play(&element, &rendition, play).await
	}
}

/// A [`Reader`]'s subscribed track, which the rendition's [`PadActor`] streams to its pad.
struct Play {
	element: glib::WeakRef<super::MoqSrc>,
	shape: Shape,
	track: moq_mux::container::Consumer<moq_mux::catalog::hang::Wire>,
	identity: moq_net::broadcast::Consumer,
	attached: Attached,
	timeline: Arc<Timeline>,
	finished: Finished,
	/// Shared with the reader's [`ReaderHandle::live`], set once the play has the pad.
	live: Arc<AtomicBool>,
	cancel: watch::Receiver<bool>,
	shutdown: watch::Receiver<bool>,
}

impl Play {
	/// Stream the track's frames to `pad` until the track ends, errors, its identity stops serving,
	/// or the reader is cancelled.
	async fn stream(self, pad: &gst::Pad, rendition: &Rendition, last: &mut Option<Pushed>) {
		let Play {
			element,
			shape,
			mut track,
			identity,
			attached,
			timeline,
			finished,
			mut cancel,
			..
		} = self;
		let (kind, name) = (rendition.0, &rendition.1);
		// Snapshot the boundary once: later frames in a group this play starts still belong to it.
		let info = identity.info();
		let through = last
			.as_ref()
			.filter(|previous| {
				Some(&previous.identity) == info.identity.as_ref()
					&& previous.path == info.path
					&& previous.track == shape.track
			})
			.map(|previous| previous.group);

		// Each play starts a new stream on the pad, which opusdec decodes from a fresh state.
		let mut clip = OpusClip::new(&shape.caps, shape.warmup);
		let mut first = true;
		loop {
			// The track wins over the cancel, so an end that arrived alongside one is still recorded.
			let read = {
				let mut cancelled = std::pin::pin!(cancel.changed());
				kio::wait(|waiter| match track.poll_read(waiter) {
					std::task::Poll::Ready(read) => std::task::Poll::Ready(Some(read)),
					std::task::Poll::Pending => waiter.poll_future(cancelled.as_mut()).map(|_| None),
				})
				.await
			};
			// The follower stopped this reader (the identity changed, the rendition was reshaped or
			// delisted, or the run ended).
			let Some(read) = read else {
				// The cancel may have beaten a wake the track gave itself, such as the one that
				// carries it from its last group to its end, so its end is looked for before this
				// play lets go: the same identity announced again would hand a new subscription
				// the track's last group.
				if track.drained() {
					finished.insert(rendition, &shape.track, attached, false);
				}
				return;
			};
			match read {
				Ok(Some(moq_mux::container::Read::Frame { frame, group, .. })) => {
					// A frame yields to a cancel, so a backlog never keeps a stopped reader playing.
					if cancel.has_changed().unwrap_or(true) {
						return;
					}
					if through.is_some_and(|last| group <= last) {
						continue;
					}
					// Nothing precedes group 0, and a group delivers from its frame 0 or not at
					// all, so a play that reads it first decodes from the encoder's first packet,
					// which has no history to warm up from.
					if first
						&& group == 0 && let Some(clip) = &mut clip
					{
						clip.track_start();
					}
					let mut buffer = match build_buffer(frame, kind) {
						Ok(buffer) => buffer,
						Err(err) => {
							if let Some(obj) = element.upgrade() {
								gst::element_error!(
									obj,
									gst::StreamError::Format,
									("track {name} has an invalid timestamp"),
									["{err:#}"]
								);
							}
							return;
						}
					};
					if let Some(clip) = &mut clip
						&& let Err(err) = clip.apply(buffer.get_mut().unwrap())
					{
						if let Some(obj) = element.upgrade() {
							gst::element_error!(
								obj,
								gst::StreamError::Format,
								("track {name} has an invalid Opus packet"),
								["{err:#}"]
							);
						}
						return;
					}
					let segment = first.then(|| {
						let base = element
							.upgrade()
							.and_then(|obj| obj.current_running_time())
							.unwrap_or(gst::ClockTime::ZERO);
						gst::event::Segment::new(timeline.segment(buffer.pts().unwrap(), base))
					});
					// pad.push() blocks until downstream accepts the buffer (full queues, a
					// clock-synced sink). block_in_place hands our sibling tasks to another
					// worker so a stalled downstream can't pin a runtime thread and starve
					// the session loop or other readers.
					let pushed = tokio::task::block_in_place(|| {
						if let Some(segment) = segment {
							pad.push_event(segment);
						}
						pad.push(buffer)
					});
					match pushed {
						Ok(_) => {
							if first {
								first = false;
								*last = info.identity.clone().map(|identity| Pushed {
									path: info.path.clone(),
									identity,
									track: shape.track.clone(),
									group,
								});
							} else if let Some(previous) = last {
								previous.group = group;
							}
						}
						Err(gst::FlowError::NotNegotiated) => {
							if let Some(obj) = element.upgrade() {
								gst::element_error!(
									obj,
									gst::StreamError::Format,
									("track {name} was not negotiated"),
									["caps {}", shape.caps]
								);
							}
							return;
						}
						Err(_) => return,
					}
				}
				// Gaps, ends, and read kinds added later carry no buffer.
				Ok(Some(_)) => {}
				// Recorded before the actor takes the next play, so a reshape on this identity
				// does not replay it, even when the identity closed before the end was read: the
				// same identity announced again would hand a new subscription its last group.
				Ok(None) => {
					finished.insert(rendition, &shape.track, attached, false);
					return;
				}
				// The track failing with its identity is that identity's end, which idles the
				// pad for the next one rather than ending the rendition.
				Err(_) if identity.is_closed() => return,
				// The identity may still hand a new subscription the groups already played,
				// such as a relay's copy cut off by its publisher's session closing.
				Err(err) => {
					gst::warning!(CAT, "track {name} failed: {err:?}");
					finished.insert(rendition, &shape.track, attached, true);
					return;
				}
			}
		}
	}
}

/// The track each of a follower's renditions last played to its end or failure on its pad, per
/// identity the follower keeps, by serial. A new subscription to an ended track replays its last
/// group, so a catalog update that still lists the rendition (a publisher's final snapshot lands
/// after its tracks end, or a disable and an enable) must not start it on that pad again. Another
/// identity carries a new track, and a pad that never played the track joins it like any late
/// subscriber.
/// An end holds for every return of its identity. A failure holds only for the start it happened
/// on: it may be the identity going away, seen before the identity reports closed, and the same
/// identity returning serves the track again.
/// Only the last track is kept, so the records stay bounded by the catalog: a rendition switched
/// back to a track it finished before another replays its last group. Shared with the plays,
/// since a play queued behind another on its pad learns this only once the other is done.
#[derive(Clone, Default)]
struct Finished(Arc<Mutex<HashMap<(Rendition, u64), Ended>>>);

/// A [`Finished`] record.
struct Ended {
	track: String,
	/// The [`Attached::start`] a failure happened on, or none for an end.
	failed: Option<u64>,
}

impl Finished {
	/// Record that the rendition's `track` ended, or `failed`, while `attached`.
	fn insert(&self, rendition: &Rendition, track: &str, attached: Attached, failed: bool) {
		self.0.lock().unwrap().insert(
			(rendition.clone(), attached.serial),
			Ended {
				track: track.to_string(),
				failed: failed.then_some(attached.start),
			},
		);
	}

	/// Whether the rendition's `track` already played out on its pad for a reader `attached`.
	fn contains(&self, rendition: &Rendition, track: &str, attached: Attached) -> bool {
		self.0
			.lock()
			.unwrap()
			.get(&(rendition.clone(), attached.serial))
			.is_some_and(|ended| ended.track == track && ended.failed.is_none_or(|start| start == attached.start))
	}

	/// Keep only the records `keep` accepts.
	fn retain(&self, keep: impl Fn(&Rendition, u64) -> bool) {
		self.0
			.lock()
			.unwrap()
			.retain(|(rendition, serial), _| keep(rendition, *serial));
	}
}

/// A sibling starts alongside the catalog, but a replacement has its own timestamp origin.
#[derive(Clone, Default)]
struct Timelines {
	common: Arc<Timeline>,
	siblings: HashMap<moq_net::Path, (Option<moq_net::Identity>, Arc<Timeline>)>,
}

impl Timelines {
	fn sibling(&mut self, path: &moq_net::Path, id: &Option<moq_net::Identity>) -> Arc<Timeline> {
		let timeline = match self.siblings.get(path) {
			None => self.common.clone(),
			Some((previous, timeline)) if id.is_some() && previous == id => return timeline.clone(),
			Some(_) => Arc::default(),
		};
		self.siblings.insert(path.clone(), (id.clone(), timeline.clone()));
		timeline
	}
}

/// The first decoded frame fixes one mapping for every rendition reading an identity.
#[derive(Default)]
struct Timeline(OnceLock<gst::FormattedSegment<gst::ClockTime>>);

impl Timeline {
	fn segment(&self, pts: gst::ClockTime, base: gst::ClockTime) -> &gst::FormattedSegment<gst::ClockTime> {
		self.0.get_or_init(|| {
			let mut segment = gst::FormattedSegment::new();
			segment.set_start(pts);
			segment.set_position(pts);
			segment.set_base(base);
			segment
		})
	}
}

/// Start a new stream on the pad: a fresh stream-start and the rendition's caps. The segment
/// waits for this pad's first buffer, then uses the run's shared mapping.
fn begin(pad: &gst::Pad, name: &str, caps: &gst::Caps) {
	pad.push_event(
		gst::event::StreamStart::builder(name)
			.group_id(gst::GroupId::next())
			.build(),
	);
	pad.push_event(gst::event::Caps::new(caps));
}

/// Preserve the broadcast timestamp at the common nanosecond scale used by GStreamer.
fn build_buffer(frame: moq_mux::container::Frame, kind: TrackKind) -> Result<gst::Buffer> {
	let mut buffer = gst::Buffer::from_slice(frame.payload);
	let buffer_mut = buffer.get_mut().unwrap();

	let pts =
		gst::ClockTime::try_from(Duration::try_from(frame.timestamp).context("an unscaled timestamp has no time")?)
			.context("timestamp exceeds GStreamer clock range")?;
	buffer_mut.set_pts(Some(pts));

	let mut flags = buffer_mut.flags();
	match kind {
		// Video carries the keyframe bit per frame; audio frames are all keyframes.
		TrackKind::Video if frame.keyframe => flags.remove(gst::BufferFlags::DELTA_UNIT),
		TrackKind::Video => flags.insert(gst::BufferFlags::DELTA_UNIT),
		TrackKind::Audio => flags.remove(gst::BufferFlags::DELTA_UNIT),
	}
	buffer_mut.set_flags(flags);

	Ok(buffer)
}

/// What moqsrc clips from the start of an Opus play: opusdec trims only what a buffer's
/// `GstAudioClippingMeta` asks for, never the OpusHead's pre-skip, and stamps each output at its
/// input's pts.
///
/// After the pre-skip it clips the catalog `warmup` too, the media the decoder needs before its
/// output is clean: every packet still reaches the decoder, but nothing decoded before the first
/// frame plus the warmup plays, as `moq-audio` presents a join. The clipped packets keep their
/// place on the shared timeline. A play from the track's first packet clips the pre-skip alone.
struct OpusClip {
	/// The OpusHead's pre-skip, in 48 kHz samples.
	total: u64,
	/// What the next packets still have to clip of the pre-skip.
	remaining: u64,
	/// What the next packets still have to clip of the warmup, in 48 kHz samples.
	warmup: u64,
}

impl OpusClip {
	/// The clip of an `audio/x-opus` caps' OpusHead pre-skip and the rendition's `warmup`, or `None`
	/// for other caps or nothing to clip.
	fn new(caps: &gst::CapsRef, warmup: Duration) -> Option<Self> {
		let structure = caps.structure(0).filter(|s| s.name() == "audio/x-opus")?;
		let total = structure
			.get_optional::<gst::Array>("streamheader")
			.ok()
			.flatten()
			.and_then(|headers| {
				let head = headers.first()?.get::<gst::Buffer>().ok()?;
				let head = head.map_readable().ok()?;
				let config = moq_mux::codec::opus::Config::parse(&mut head.as_slice()).ok()?;
				Some(u64::from(config.pre_skip))
			})
			.unwrap_or(0);
		// Rounded up, so presentation never starts inside the warmup. Capped like the delay it widens,
		// so an advertised warmup can't hold playback silent past the ceiling.
		let warmup = warmup.min(moq_mux::container::DELAY_MAX);
		let warmup = u64::try_from((warmup.as_nanos() * 48_000).div_ceil(1_000_000_000)).unwrap_or(u64::MAX);
		(total > 0 || warmup > 0).then_some(Self {
			total,
			remaining: total,
			warmup,
		})
	}

	/// Decode from the track's first packet: the pre-skip is all the priming its encoder declared,
	/// so no warmup is clipped.
	fn track_start(&mut self) {
		self.warmup = 0;
	}

	/// Clip this packet's share of the pre-skip and then of the warmup, and stamp it where its
	/// first kept sample plays. A packet's timestamp is where its decode would start without the
	/// pre-skip, so each one plays the pre-skip earlier, less what it clips of it, and later by
	/// what it clips of the warmup.
	fn apply(&mut self, buffer: &mut gst::BufferRef) -> Result<()> {
		let (mut clip, mut warm) = (0, 0);
		if self.remaining > 0 || self.warmup > 0 {
			let samples: u64 = moq_mux::codec::opus::packet_samples(&buffer.map_readable()?)
				.context("malformed Opus packet")?
				.into();
			clip = self.remaining.min(samples);
			self.remaining -= clip;
			warm = self.warmup.min(samples - clip);
			self.warmup -= warm;
			gst_audio::AudioClippingMeta::add(
				buffer,
				gst::format::Default::from_u64(clip + warm),
				gst::format::Default::ZERO,
			);
		}
		let time = |samples: u64| {
			samples
				.mul_div_round(gst::ClockTime::SECOND.nseconds(), 48_000)
				.map(gst::ClockTime::from_nseconds)
				.context("clip overflows the clock")
		};
		let (early, late) = (time(self.total - clip)?, time(warm)?);
		// Only a packet clipped whole can reach before zero, and it plays nothing.
		buffer.set_pts(buffer.pts().map(|pts| pts.saturating_add(late).saturating_sub(early)));
		Ok(())
	}
}

fn video_caps(config: &hang::catalog::VideoConfig) -> Result<gst::Caps> {
	use hang::catalog::VideoCodec;

	let caps = match &config.codec {
		VideoCodec::H264(h264) => {
			let mut builder = gst::Caps::builder("video/x-h264").field("alignment", "au");
			if let Some(description) = &config.description {
				builder = builder
					.field("stream-format", if h264.in_band { "avc3" } else { "avc" })
					.field("codec_data", gst::Buffer::from_slice(description.clone()));
			} else {
				builder = builder.field("stream-format", "byte-stream");
			}
			builder.build()
		}
		VideoCodec::H265(h265) => {
			let mut builder = gst::Caps::builder("video/x-h265").field("alignment", "au");
			match &config.description {
				Some(description) => {
					let format = if h265.in_band { "hev1" } else { "hvc1" };
					builder = builder
						.field("stream-format", format)
						.field("codec_data", gst::Buffer::from_slice(description.clone()));
				}
				None => {
					builder = builder.field("stream-format", "byte-stream");
				}
			}
			builder.build()
		}
		VideoCodec::AV1(_) => {
			let mut builder = gst::Caps::builder("video/x-av1");
			if let Some(description) = &config.description {
				builder = builder.field("codec_data", gst::Buffer::from_slice(description.clone()));
			}
			builder.build()
		}
		// VP8/VP9 are raw frame streams: gstreamer carries each frame as one buffer
		// and the decoders read configuration inline, so no codec_data is attached.
		VideoCodec::VP8 => gst::Caps::builder("video/x-vp8").build(),
		VideoCodec::VP9(_) => gst::Caps::builder("video/x-vp9").build(),
		other => bail!("unsupported video codec: {other:?}"),
	};
	Ok(caps)
}

// GStreamer's audio caps carry rate and channels as `int`: an unsigned field never intersects a
// decoder's template, so decodebin finds no decoder.
fn audio_caps(config: &hang::catalog::AudioConfig) -> Result<gst::Caps> {
	let rate = i32::try_from(config.sample_rate).context("sample rate out of range")?;
	let channels = i32::try_from(config.channel_count).context("channel count out of range")?;
	let caps = match &config.codec {
		hang::catalog::AudioCodec::AAC(_) => {
			let mut builder = gst::Caps::builder("audio/mpeg")
				.field("mpegversion", 4)
				.field("rate", rate)
				.field("channels", channels);
			if let Some(description) = &config.description {
				builder = builder
					.field("codec_data", gst::Buffer::from_slice(description.clone()))
					.field("stream-format", "raw");
			} else {
				builder = builder.field("stream-format", "adts");
			}
			builder.build()
		}
		hang::catalog::AudioCodec::Opus => opus_caps(config, rate, channels)?,
		hang::catalog::AudioCodec::Mp3 => gst::Caps::builder("audio/mpeg")
			.field("mpegversion", 1)
			.field("layer", 3)
			.field("rate", rate)
			.field("channels", channels)
			.build(),
		other => bail!("unsupported audio codec: {other:?}"),
	};
	Ok(caps)
}

/// An OpusTags packet (RFC 7845 §5.2) with no vendor and no comments.
const OPUS_TAGS: &[u8] = b"OpusTags\0\0\0\0\0\0\0\0";

/// The `audio/x-opus` caps opusdec and moqsink negotiate on: the stream layout as mapping fields,
/// which decodebin needs to pick a decoder, plus the catalog's OpusHead and an empty OpusTags as the
/// streamheader. opusdec reads the head, and so its output gain, only from a two-buffer streamheader.
fn opus_caps(config: &hang::catalog::AudioConfig, rate: i32, channels: i32) -> Result<gst::Caps> {
	let head = match &config.description {
		Some(description) => moq_mux::codec::opus::Config::parse(&mut description.as_ref())
			.context("Opus description is not an OpusHead")?,
		None => moq_mux::codec::opus::Config::new(config.sample_rate, config.channel_count),
	};
	anyhow::ensure!(
		head.channel_count == config.channel_count,
		"the catalog's {} Opus channels contradict its OpusHead's {}",
		config.channel_count,
		head.channel_count
	);
	let mut builder = gst::Caps::builder("audio/x-opus")
		.field("rate", rate)
		.field("channels", channels);
	builder = match &head.mapping {
		Some(mapping) => builder
			.field("channel-mapping-family", i32::from(mapping.family()))
			.field("stream-count", i32::from(mapping.streams()))
			.field("coupled-count", i32::from(mapping.coupled()))
			.field(
				"channel-mapping",
				gst::Array::new(mapping.table().iter().map(|&c| i32::from(c))),
			),
		// Family 0 is mono or stereo: one stream, coupled when stereo.
		None => {
			anyhow::ensure!(
				(1..=2).contains(&channels),
				"Opus family 0 carries 1 or 2 channels, not {channels}"
			);
			builder
				.field("channel-mapping-family", 0i32)
				.field("stream-count", 1i32)
				.field("coupled-count", channels - 1)
		}
	};
	if let Some(description) = &config.description {
		builder = builder.field(
			"streamheader",
			gst::Array::new([
				gst::Buffer::from_slice(description.clone()),
				gst::Buffer::from_slice(OPUS_TAGS),
			]),
		);
	}
	Ok(builder.build())
}

#[cfg(test)]
mod tests {
	use super::Timeline;
	use moq_net::Timestamp;
	use std::time::Duration;

	#[test]
	fn video_caps_preserve_nal_framing() {
		gst::init().unwrap();
		for (codec, format) in [
			("avc1.42001f", "avc"),
			("avc3.42001f", "avc3"),
			("hvc1.1.0.L93.00", "hvc1"),
			("hev1.1.0.L93.00", "hev1"),
		] {
			for description in [None, Some(bytes::Bytes::from_static(b"config"))] {
				let mut config = hang::catalog::VideoConfig::new(codec.parse::<hang::catalog::VideoCodec>().unwrap());
				config.description = description.clone();
				let caps = super::video_caps(&config).unwrap();
				let structure = caps.structure(0).unwrap();
				assert_eq!(
					structure.get::<String>("stream-format").unwrap(),
					if description.is_some() { format } else { "byte-stream" }
				);
				assert_eq!(structure.has_field("codec_data"), description.is_some());
			}
		}
	}

	#[test]
	fn aac_caps_follow_the_description_framing() {
		gst::init().unwrap();
		for description in [None, Some(bytes::Bytes::from_static(&[0x12, 0x08]))] {
			let mut config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 44_100, 1);
			config.description = description.clone();
			let caps = super::audio_caps(&config).unwrap();
			let structure = caps.structure(0).unwrap();
			assert_eq!(
				structure.get::<String>("stream-format").unwrap(),
				if description.is_some() { "raw" } else { "adts" }
			);
			assert_eq!(structure.has_field("codec_data"), description.is_some());
		}
	}

	/// opusdec's templates require the mapping fields as ints, so decodebin finds no decoder without them.
	#[test]
	fn opus_caps_carry_the_stream_layout() {
		gst::init().unwrap();
		for channels in [1, 2] {
			let head = moq_mux::codec::opus::Config::new(48_000, channels).with_pre_skip(312);
			for description in [None, Some(head.encode().unwrap())] {
				let mut config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, channels);
				config.description = description.clone();
				let caps = super::audio_caps(&config).unwrap();
				let structure = caps.structure(0).unwrap();
				assert_eq!(structure.get::<i32>("rate").unwrap(), 48_000);
				assert_eq!(structure.get::<i32>("channels").unwrap(), channels as i32);
				assert_eq!(structure.get::<i32>("channel-mapping-family").unwrap(), 0);
				assert_eq!(structure.get::<i32>("stream-count").unwrap(), 1);
				assert_eq!(structure.get::<i32>("coupled-count").unwrap(), channels as i32 - 1);
				let headers = structure.get_optional::<gst::Array>("streamheader").unwrap();
				let headers: Option<Vec<Vec<u8>>> = headers.map(|headers| {
					headers
						.iter()
						.map(|header| header.get::<gst::Buffer>().unwrap().map_readable().unwrap().to_vec())
						.collect()
				});
				assert_eq!(
					headers,
					description
						.as_ref()
						.map(|head| vec![head.to_vec(), super::OPUS_TAGS.to_vec()]),
					"opusdec ignores a streamheader without the OpusTags after the OpusHead"
				);
			}
		}
	}

	/// Every surround layout reaches opusdec as its family 1 mapping, RFC 7845's Vorbis order.
	#[test]
	fn surround_opus_caps_carry_the_family_1_mapping() {
		gst::init().unwrap();
		let layouts: [(u8, u8, &[u8]); 6] = [
			(2, 1, &[0, 2, 1]),
			(2, 2, &[0, 1, 2, 3]),
			(3, 2, &[0, 4, 1, 2, 3]),
			(4, 2, &[0, 4, 1, 2, 3, 5]),
			(4, 3, &[0, 4, 1, 2, 3, 5, 6]),
			(5, 3, &[0, 6, 1, 2, 3, 4, 5, 7]),
		];
		for (streams, coupled, table) in layouts {
			let channels = table.len() as u32;
			let mut head = moq_mux::codec::opus::Config::new(48_000, channels).with_pre_skip(312);
			head.mapping = Some(
				moq_mux::codec::opus::Mapping::new(moq_mux::codec::opus::mapping::Config {
					family: 1,
					streams,
					coupled,
					table,
				})
				.unwrap(),
			);
			let description = head.encode().unwrap();
			let mut config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, channels);
			config.description = Some(description.clone());
			let caps = super::audio_caps(&config).unwrap();
			let structure = caps.structure(0).unwrap();
			assert_eq!(structure.get::<i32>("channels").unwrap(), channels as i32);
			assert_eq!(structure.get::<i32>("channel-mapping-family").unwrap(), 1);
			assert_eq!(structure.get::<i32>("stream-count").unwrap(), i32::from(streams));
			assert_eq!(structure.get::<i32>("coupled-count").unwrap(), i32::from(coupled));
			let mapping: Vec<i32> = structure
				.get::<gst::Array>("channel-mapping")
				.unwrap()
				.iter()
				.map(|entry| entry.get::<i32>().unwrap())
				.collect();
			assert_eq!(
				mapping,
				table.iter().map(|&c| i32::from(c)).collect::<Vec<_>>(),
				"{channels} channels"
			);
			let head: gst::Buffer = structure
				.get::<gst::Array>("streamheader")
				.unwrap()
				.first()
				.unwrap()
				.get()
				.unwrap();
			assert_eq!(head.map_readable().unwrap().as_slice(), description.as_ref());
		}
	}

	/// opusdec only clips what a buffer's meta asks, one packet at a time, and stamps what's left
	/// at the packet's pts, so the pre-skip spreads over as many packets as it spans and every
	/// packet moves to where its first kept sample plays.
	#[test]
	fn opus_pre_skip_is_clipped_across_packets() {
		gst::init().unwrap();
		let mut config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		assert!(super::OpusClip::new(&super::audio_caps(&config).unwrap(), Duration::ZERO).is_none());
		config.description = Some(
			moq_mux::codec::opus::Config::new(48_000, 2)
				.with_pre_skip(312)
				.encode()
				.unwrap(),
		);
		let caps = super::audio_caps(&config).unwrap();

		// TOC configs 28 and 31: a 2.5 ms (120-sample) and a 20 ms (960-sample) CELT packet.
		for (toc, micros, expected) in [
			(0xe0, 2_500, &[(120, 0), (120, 0), (72, 0), (0, 1_000), (0, 3_500)][..]),
			(0xf8, 20_000, &[(312, 0), (0, 13_500)][..]),
		] {
			let mut pre_skip = super::OpusClip::new(&caps, Duration::ZERO).unwrap();
			for (index, &(clip, pts)) in expected.iter().enumerate() {
				let mut buffer = gst::Buffer::from_slice([toc]);
				let buffer = buffer.get_mut().unwrap();
				buffer.set_pts(gst::ClockTime::from_useconds(index as u64 * micros));
				pre_skip.apply(buffer).unwrap();
				let clipped = buffer.meta::<gst_audio::AudioClippingMeta>().map(|meta| {
					assert_eq!(meta.end(), gst::format::Default::ZERO.into());
					meta.start().value() as u64
				});
				assert_eq!(clipped.unwrap_or(0), clip, "packet {index} of {micros}us");
				assert_eq!(
					buffer.pts(),
					Some(gst::ClockTime::from_useconds(pts)),
					"packet {index} of {micros}us"
				);
			}
		}
	}

	/// After a join, the catalog warmup is clipped from the decoded output after the pre-skip, so
	/// the first sample that plays is the first frame plus the warmup, while every packet still
	/// reaches the decoder and keeps its place on the timeline. The track's first packet has no
	/// warmup to clip.
	#[test]
	fn opus_warmup_is_clipped_after_the_pre_skip() {
		gst::init().unwrap();
		let warmup = Duration::from_millis(80);
		let mut config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		let bare = super::audio_caps(&config).unwrap();
		config.description = Some(
			moq_mux::codec::opus::Config::new(48_000, 2)
				.with_pre_skip(312)
				.encode()
				.unwrap(),
		);
		let headed = super::audio_caps(&config).unwrap();
		assert!(super::OpusClip::new(&gst::Caps::new_empty_simple("video/x-h264"), warmup).is_none());
		let hour = super::OpusClip::new(&bare, Duration::from_secs(3600)).unwrap();
		assert_eq!(
			hour.warmup,
			moq_mux::container::DELAY_MAX.as_secs() * 48_000,
			"an hour of warmup clips only up to the ceiling"
		);

		// 20 ms (960-sample) CELT packets: (clipped samples, pts in microseconds) for each, after a
		// join, and from the track's first packet.
		for (caps, track_start, expected) in [
			(
				&bare,
				false,
				&[
					(960, 20_000),
					(960, 40_000),
					(960, 60_000),
					(960, 80_000),
					(0, 80_000),
					(0, 100_000),
				][..],
			),
			(
				&headed,
				false,
				&[
					(960, 13_500),
					(960, 33_500),
					(960, 53_500),
					(960, 73_500),
					(312, 80_000),
					(0, 93_500),
				][..],
			),
			(&bare, true, &[(0, 0), (0, 20_000)][..]),
			(&headed, true, &[(312, 0), (0, 13_500)][..]),
		] {
			let mut clip = super::OpusClip::new(caps, warmup).unwrap();
			if track_start {
				clip.track_start();
			}
			for (index, &(clipped, pts)) in expected.iter().enumerate() {
				let mut buffer = gst::Buffer::from_slice([0xf8u8]);
				let buffer = buffer.get_mut().unwrap();
				buffer.set_pts(gst::ClockTime::from_useconds(index as u64 * 20_000));
				clip.apply(buffer).unwrap();
				let meta = buffer
					.meta::<gst_audio::AudioClippingMeta>()
					.map(|meta| meta.start().value() as u64);
				assert_eq!(
					meta.unwrap_or(0),
					clipped,
					"packet {index} of {caps}, start {track_start}"
				);
				assert_eq!(
					buffer.pts(),
					Some(gst::ClockTime::from_useconds(pts)),
					"packet {index} of {caps}, start {track_start}"
				);
			}
		}
	}

	#[test]
	fn the_first_frame_fixes_the_segment_start_and_base() {
		gst::init().unwrap();
		let timeline = Timeline::default();
		let start = gst::ClockTime::from_seconds(10);
		let base = gst::ClockTime::from_seconds(3);
		let first = timeline.segment(start, base);
		assert_eq!(first.start(), Some(start));
		assert_eq!(first.position(), Some(start));
		assert_eq!(first.base(), Some(base));
		assert_eq!(
			timeline.segment(gst::ClockTime::from_seconds(9), gst::ClockTime::from_seconds(8)),
			first
		);
		assert_eq!(
			first.to_running_time(gst::ClockTime::from_seconds(12)),
			Some(gst::ClockTime::from_seconds(5))
		);
		assert_eq!(first.to_running_time(gst::ClockTime::from_seconds(9)), None);
		assert_eq!(
			Timeline::default().segment(start, gst::ClockTime::ZERO).base(),
			Some(gst::ClockTime::ZERO)
		);
	}

	#[test]
	fn an_unrepresentable_timestamp_is_refused() {
		gst::init().unwrap();
		let frame = moq_mux::container::Frame::new(Timestamp::from_scale(1 << 60, 1).unwrap(), bytes::Bytes::new())
			.with_keyframe(true);
		assert!(super::build_buffer(frame, super::TrackKind::Video).is_err());
	}
}

#[cfg(test)]
mod session_tests;
