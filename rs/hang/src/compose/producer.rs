use super::Compose;
use crate::Result;

/// Writes composition states to a [`TRACK`](super::TRACK): a snapshot opening each group, then
/// merge patches.
pub struct Producer {
	// `Compose`'s `Serialize` checks each state as it writes it.
	inner: moq_json::snapshot::Producer<Compose>,
}

impl Producer {
	/// Publish to `track`, created with [`Compose::default_track_info`] or another timed info.
	///
	/// Fails with [`Error::UntimedCompose`](crate::Error::UntimedCompose) if the track has no
	/// timescale, since every state takes effect at its timestamp.
	pub fn new(track: moq_net::track::Producer) -> Result<Self> {
		if track.info().timescale.is_none() {
			return Err(crate::Error::UntimedCompose);
		}
		Ok(Self {
			inner: moq_json::snapshot::Producer::new(track, Default::default()),
		})
	}

	/// Publish `compose` taking effect at `at` on the composition clock; an unchanged state writes nothing.
	///
	/// Fails with [`Error::Json`](crate::Error::Json) for a state readers would refuse, writing
	/// nothing.
	pub fn update(&mut self, compose: &Compose, at: moq_net::Timestamp) -> Result<()> {
		self.inner.update(compose, at).map_err(super::json_error)?;
		Ok(())
	}

	/// End the track cleanly, returning the handle that keeps the last state for a late viewer.
	pub fn finish(self) -> Result<moq_json::snapshot::Finished<Compose>> {
		self.inner.finish().map_err(super::json_error)
	}
}
