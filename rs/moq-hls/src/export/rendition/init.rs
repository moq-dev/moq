//! Building, caching, and serving the init segment of the current publisher run.

use std::sync::{Arc, Weak};
use std::task::{Poll, ready};

use bytes::Bytes;
use moq_mux::container::fmp4::Muxer;

use super::super::Sources;
use super::Rendition;
use super::config::Config;
use super::media::Media;
use super::read::{GroupRead, GroupTrack};
use crate::Result;

/// A built init segment, with the content hash that versions its URL (`init.{hash}.mp4`).
///
/// Hashing the bytes rather than a list of catalog fields covers every input that shapes the
/// init, and lets two edges serving the same rendition agree on the URL without coordinating.
pub(super) struct Init {
	pub(super) bytes: Bytes,
	pub(super) hash: String,
}

impl Init {
	pub(super) fn new(bytes: Bytes) -> Self {
		// 64 bits: the URL only has to tell apart the inits one rendition name ever carries.
		let hash = rind::digest::digest(&rind::digest::SHA256, &bytes).as_ref()[..8]
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect();
		Self { bytes, hash }
	}
}

/// The publisher run a rendition lists: the label its segment URLs carry and the init built
/// from its media. Read and replaced together, so a render never pairs one run's label with
/// another run's init.
#[derive(Clone, Default)]
pub(super) struct Run {
	pub(super) generation: Option<Arc<str>>,
	pub(super) init: Option<Arc<Init>>,
	/// Bumped by every restart, so an init build that straddles one isn't cached for the new run.
	pub(super) epoch: u64,
}

/// Admits one init build at a time; the others wait for it.
#[derive(Clone, Default)]
pub(super) struct Building(kio::Shared<bool>);

/// A held [`Building`], released on drop.
struct Built(kio::Shared<bool>);

impl Building {
	/// Hold it now, unless a build already does.
	fn try_hold(&self) -> Option<Built> {
		let mut held = self.0.lock();
		if *held {
			return None;
		}
		*held = true;
		Some(Built(self.0.clone()))
	}

	/// Hold it once no build does.
	fn poll_hold(&self, waiter: &kio::Waiter) -> Poll<Built> {
		let mut held = ready!(self.0.poll(waiter, |held| match **held {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}));
		*held = true;
		Poll::Ready(Built(self.0.clone()))
	}

	fn is_held(&self) -> bool {
		*self.0.read()
	}
}

impl Drop for Built {
	fn drop(&mut self) {
		*self.0.lock() = false;
	}
}

impl Rendition {
	/// List every segment URL under `generation` from now on, keeping the run's rows and init.
	pub(crate) fn label_run(&self, generation: Option<Arc<str>>) {
		self.run_mut().generation = generation;
	}

	pub(super) fn run(&self) -> Run {
		self.run.read().clone()
	}

	pub(super) fn run_mut(&self) -> kio::Mut<'_, Run> {
		self.run
			.write()
			.unwrap_or_else(|_| unreachable!("the run is never closed"))
	}

	/// Poll until the current run's init is built.
	pub(crate) fn poll_init(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self.run.poll_ref(waiter, |run| match run.init {
			Some(_) => Poll::Ready(()),
			None => Poll::Pending,
		}) {
			Poll::Ready(_) => Poll::Ready(()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// The generation every segment URL currently carries.
	pub(crate) fn generation(&self) -> Option<Arc<str>> {
		self.run().generation
	}

	/// A muxer for this rendition's normalized config.
	///
	/// No field a publisher edits in place reaches it: a framerate would pick the timescale and a
	/// bitrate the AAC descriptor, so edges that built the rendition before and after an edit
	/// would serve different bytes under one URL. Each segment times its last sample
	/// from its own row instead.
	pub(crate) fn muxer(&self) -> Result<Muxer> {
		Ok(match &self.config {
			Config::Video(config) => Muxer::video(config)?,
			Config::Audio(config) => Muxer::audio(config)?,
		})
	}

	/// The CMAF init segment served at `init.{hash}.mp4`, built on first request and cached.
	///
	/// `None` when it cannot be built yet, or `hash` (a [`Resource::Init`](super::super::Resource::Init)
	/// hash) names any other bytes, so a URL never serves an init it does not describe.
	///
	/// For inline-parameter-set codecs (no catalog `description`), the parameter sets are
	/// resolved by fetching the newest listed segment's first group. A bound track's retained
	/// media remains usable after its broadcast ends or is replaced; replacement media is never
	/// read.
	pub async fn init(&self, hash: &str) -> Result<Option<Bytes>> {
		Ok(self.init_with_sources(hash).await?.map(|(body, _)| body))
	}

	/// [`init`](Self::init) and its media binding or, while unresolved, its catalog.
	pub(crate) async fn init_with_sources(&self, hash: &str) -> Result<Option<(Bytes, Sources)>> {
		if self.is_minted() {
			return Ok(None);
		}
		// A predecessor's segments still served map its init, which was built before any playlist
		// listed them (see `media_playlist`), so it is served without building this identity's.
		// Only the identity supplying the bytes is authorized: a denied one leaves them to this
		// identity, which may have the same config.
		for rendition in self.lineage() {
			// Its grace may pass before the next listing releases it.
			if rendition.live.removed() && rendition.live.served() == 0 {
				continue;
			}
			if let Some(init) = rendition.built_init(&rendition.run()).filter(|init| init.hash == hash)
				&& !rendition.is_minted()
				&& rendition.authorize().is_ok()
			{
				return Ok(Some((init.bytes.clone(), rendition.sources())));
			}
		}
		// A recorded init also says where it was read from, which no live one does.
		if let Some((hash, first)) = hash.split_once('.') {
			let Ok(first) = first.parse() else {
				return Ok(None);
			};
			return self.under(&self.config)?.recorded_init(hash, first).await;
		}
		let mut load = LoadInit::default();
		let init = kio::wait(|waiter| load.poll(self, waiter)).await?;
		Ok(init
			.filter(|init| init.hash == hash)
			.map(|init| (init.bytes.clone(), self.sources())))
	}

	/// The current CMAF init segment, whatever its hash, built on first request and cached.
	/// `load` holds the progress across polls, starting from [`LoadInit::default`].
	pub(crate) fn poll_latest_init(&self, waiter: &kio::Waiter, load: &mut LoadInit) -> Poll<Result<Option<Bytes>>> {
		let init = ready!(load.poll(self, waiter))?;
		Poll::Ready(Ok(init.map(|init| init.bytes.clone())))
	}

	/// `run`'s init if it is already built, or can be without media: an out-of-band codec
	/// builds its init straight from the catalog.
	pub(super) fn built_init(&self, run: &Run) -> Option<Arc<Init>> {
		if let Some(init) = &run.init {
			return Some(init.clone());
		}
		// A muxer error surfaces from a `LoadInit`, which builds from media.
		let bytes = self.muxer().ok()?.init().ok()??;
		Some(self.cache_init(run.epoch, bytes))
	}

	/// Cache `bytes` as the init of the run numbered `epoch`, unless a restart has since
	/// replaced that run.
	pub(super) fn cache_init(&self, epoch: u64, bytes: Bytes) -> Arc<Init> {
		let mut run = self.run_mut();
		if run.epoch != epoch {
			return Arc::new(Init::new(bytes));
		}
		run.init.get_or_insert_with(|| Arc::new(Init::new(bytes))).clone()
	}

	/// Build the init in the background unless it is built or a build is already running, so a
	/// later [`representation`](Self::representation) lists this rendition without any render
	/// waiting on its media.
	///
	/// The build never holds the rendition itself, and ends when the rendition drops, so
	/// one stuck on an open group cannot keep a torn-down export's state alive.
	pub(crate) fn start_init(self: &Arc<Self>) {
		let Ok(binding) = self.authorize() else {
			return;
		};
		if self.media.is_minted() {
			return;
		}
		let run = self.run();
		if self.built_init(&run).is_some() {
			return;
		}
		// Taken before spawning, so renders never queue tasks behind a build stuck on an open group.
		let Some(building) = self.building.try_hold() else {
			return;
		};
		let read = match self.muxer().map(|muxer| self.init_read(muxer)) {
			Ok(Some(read)) => read,
			Ok(None) => return,
			Err(err) => {
				tracing::warn!(rendition = %self.name, %err, "failed to build init segment");
				return;
			}
		};
		let build = self.fanout.spawn(InitBuild {
			_building: building,
			read,
			media: self.media.clone(),
			binding,
			rendition: Arc::downgrade(self),
			name: self.name.clone(),
			epoch: run.epoch,
		});
		*self.build.lock().expect("build lock poisoned") = Some(build);
	}

	/// Whether the init is missing while a build of it is running, so a later render may list
	/// this rendition.
	pub(crate) fn init_pending(&self) -> bool {
		self.run().init.is_none() && self.building.is_held()
	}

	/// The listed groups an inline-codec init is read from, or `None` while none is listed.
	fn init_read(&self, muxer: Muxer) -> Option<InitRead> {
		let groups = self.live.init_groups();
		(!groups.is_empty()).then(|| InitRead::new(muxer, groups))
	}
}

/// Loads the current run's init, building and caching it from media if needed.
#[derive(Default)]
pub(crate) struct LoadInit(Loading);

#[derive(Default)]
#[expect(
	clippy::large_enum_variant,
	reason = "one per init load, and the reading variant is the working state"
)]
enum Loading {
	#[default]
	Start,
	/// Waiting for any other build to finish.
	Holding(Arc<moq_mux::Binding>),
	/// Reading media for the init, holding the build.
	Reading {
		binding: Arc<moq_mux::Binding>,
		_building: Built,
		epoch: u64,
		read: InitRead,
	},
	Done,
}

impl LoadInit {
	pub(super) fn poll(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Result<Option<Arc<Init>>>> {
		let result = ready!(self.0.poll(rendition, waiter));
		// Releases the build as the load returns.
		self.0 = Loading::Done;
		Poll::Ready(result)
	}
}

impl Loading {
	fn poll(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Result<Option<Arc<Init>>>> {
		loop {
			match self {
				Self::Start => {
					let binding = rendition.authorize()?;
					if rendition.media.is_minted() {
						return Poll::Ready(Ok(None));
					}
					// A transmuxed segment can cache the init while another bootstrap holds
					// `building`, blocked on an unfinished group.
					if let Some(init) = rendition.run().init {
						return Poll::Ready(Ok(Some(init)));
					}
					*self = Self::Holding(binding);
				}
				Self::Holding(binding) => {
					let building = ready!(rendition.building.poll_hold(waiter));
					let run = rendition.run();
					if let Some(init) = run.init {
						return Poll::Ready(Ok(Some(init)));
					}
					// An out-of-band codec builds its init straight from the catalog; an inline one
					// returns `None` until a keyframe group is read.
					let muxer = rendition.muxer()?;
					if let Some(bytes) = muxer.init()? {
						return Poll::Ready(Ok(Some(rendition.cache_init(run.epoch, bytes))));
					}
					let Some(read) = rendition.init_read(muxer) else {
						return Poll::Ready(Ok(None));
					};
					*self = Self::Reading {
						binding: binding.clone(),
						_building: building,
						epoch: run.epoch,
						read,
					};
				}
				Self::Reading {
					binding, epoch, read, ..
				} => {
					let Some(bytes) = ready!(read.poll(waiter, &rendition.media, binding))? else {
						return Poll::Ready(Ok(None));
					};
					return Poll::Ready(Ok(Some(rendition.cache_init(*epoch, bytes))));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				Self::Done => panic!("polled a finished init load"),
			}
		}
	}
}

/// Builds an init in the background, holding the build until it ends; see
/// [`Rendition::start_init`].
struct InitBuild {
	_building: Built,
	read: InitRead,
	media: Arc<Media>,
	binding: Arc<moq_mux::Binding>,
	rendition: Weak<Rendition>,
	name: String,
	epoch: u64,
}

impl kio::Task for InitBuild {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		match ready!(self.read.poll(waiter, &self.media, &self.binding)) {
			Ok(Some(bytes)) => {
				if let Some(rendition) = self.rendition.upgrade() {
					rendition.cache_init(self.epoch, bytes);
				}
			}
			Ok(None) => {}
			Err(err) => tracing::warn!(rendition = %self.name, %err, "failed to build init segment"),
		}
		Poll::Ready(())
	}
}

/// An inline-codec init still to be read from media: owned, so a background build waits on it
/// without holding its rendition.
pub(super) struct InitRead {
	muxer: Muxer,
	/// Groups to try in order (see [`segments::Producer::init_groups`](super::super::segments::Producer::init_groups)): a complete group first,
	/// since reading an open one waits for the publisher to finish it.
	groups: std::vec::IntoIter<u64>,
	track: Option<GroupTrack>,
	/// The group being read.
	group: Option<GroupRead>,
}

impl InitRead {
	pub(super) fn new(muxer: Muxer, groups: Vec<u64>) -> Self {
		Self {
			muxer,
			groups: groups.into_iter(),
			track: None,
			group: None,
		}
	}

	/// Read the groups until one yields the init.
	pub(super) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		media: &Media,
		binding: &moq_mux::Binding,
	) -> Poll<Result<Option<Bytes>>> {
		let track = match &self.track {
			Some(track) => track,
			None => match ready!(media.poll_group_track(binding, waiter, false))? {
				Some(track) => self.track.insert(track),
				None => return Poll::Ready(Ok(None)),
			},
		};
		loop {
			let read = match &mut self.group {
				Some(read) => read,
				None => match self.groups.next() {
					Some(sequence) => self.group.insert(GroupRead::lookup(track, sequence)),
					None => return Poll::Ready(Ok(None)),
				},
			};
			let read = ready!(read.poll(waiter, &mut self.muxer, &track.broadcast))?;
			self.group = None;
			// A group gone, before or mid-read, leaves the next candidate to try.
			if read.is_err() {
				continue;
			}
			if let Some(bytes) = self.muxer.init()? {
				return Poll::Ready(Ok(Some(bytes)));
			}
		}
	}
}
