//! A viewer of the still track holds the same decode as a live rung.

use crate::{Error, catalog::Derived, decoded, pipeline::VideoState};
use moq_video::thumbnail::{Options, Producer, Rotation, Timing};

pub(crate) enum Thumbnail {
	Off,
	Waiting,
	Live(Box<Live>),
}

pub(crate) struct Live {
	producer: Producer,
	options: Options,
	reader: Option<decoded::Consumer>,
}

impl Thumbnail {
	pub(crate) fn follow(
		&mut self,
		video: &VideoState,
		output: &moq_net::broadcast::Producer,
		derived: &mut Derived,
	) -> Result<(), Error> {
		if matches!(self, Self::Off) {
			return Ok(());
		}
		let Some(source) = video.size() else { return Ok(()) };
		let snapshot = derived.producer.snapshot();
		let rotation = Rotation::from_degrees(snapshot.video.rotation.unwrap_or_default());
		let mut options = Options::preview_oriented(source, rotation, snapshot.video.flip.unwrap_or_default());
		options.timing = Timing::Frame;
		if matches!(self, Self::Live(current) if current.options == options) {
			return Ok(());
		}
		if let Self::Live(old) = std::mem::replace(self, Self::Off) {
			drop(old.producer.finish()?);
		}
		*self = Self::Live(Box::new(Live {
			options: options.clone(),
			producer: Producer::new(output, &derived.producer, options)?,
			reader: None,
		}));
		derived.observe(output)
	}

	/// Keep the pull handle across catalogue edits and release it as soon as demand ends.
	pub(crate) async fn run(&mut self, video: &VideoState) -> Result<(), Error> {
		let Self::Live(still) = self else {
			return std::future::pending().await;
		};
		let mut demand = still.producer.demand();
		loop {
			while !demand.wanted() {
				still.reader = None;
				still.producer.clear();
				demand.wanted_changed().await?;
			}
			let reader = match &mut still.reader {
				Some(reader) => reader,
				None => match video.pictures() {
					Some(pictures) => still.reader.insert(pictures),
					None => {
						tracing::warn!("thumbnail unavailable: no video is being decoded");
						return Ok(());
					}
				},
			};
			tokio::select! {
				changed = demand.wanted_changed() => { changed?; }
				frame = reader.next() => match frame {
					Some(frame) => still.producer.update(frame),
					None => return Ok(()),
				},
				result = still.producer.refresh() => result?,
			}
		}
	}

	pub(crate) fn finish(&mut self) -> Result<Option<moq_video::thumbnail::Finished>, Error> {
		match std::mem::replace(self, Self::Off) {
			Self::Live(still) => Ok(Some(still.producer.finish()?)),
			_ => Ok(None),
		}
	}
}
