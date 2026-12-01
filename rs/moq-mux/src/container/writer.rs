use moq_net::frame::Frame;
/// Where a [`Container`](super::Container) writes a group's frames: the group, or the track whose
/// next group the first frame creates, keyed by that frame's timestamp.
pub struct Writer<'a> {
	track: &'a moq_net::track::Producer,
	group: &'a mut Option<moq_net::group::Producer>,
	/// The fill handler a test creates the group through, out of order, instead of appending.
	#[cfg(test)]
	requests: Option<&'a moq_net::track::Requests>,
}

impl<'a> Writer<'a> {
	/// Write into `group`, appending one to `track` with the first frame while it is `None`.
	pub fn new(track: &'a moq_net::track::Producer, group: &'a mut Option<moq_net::group::Producer>) -> Self {
		Self {
			track,
			group,
			#[cfg(test)]
			requests: None,
		}
	}

	/// [`Self::new`], creating the group through `requests` so a test can write groups out of order.
	#[cfg(test)]
	pub(crate) fn creating(
		track: &'a moq_net::track::Producer,
		group: &'a mut Option<moq_net::group::Producer>,
		requests: Option<&'a moq_net::track::Requests>,
	) -> Self {
		Self { track, group, requests }
	}

	/// Write a frame, appending the group to the track with it when it is the first.
	pub fn write_frame<B: moq_net::IntoBytes>(
		&mut self,
		timestamp: moq_net::Timestamp,
		data: B,
	) -> moq_net::Result<()> {
		match self.group {
			Some(group) => group.write_frame(Frame::new(timestamp, data)),
			None => {
				#[cfg(test)]
				if let Some(requests) = self.requests {
					*self.group = Some(requests.create_group(Frame::new(timestamp, data))?);
					return Ok(());
				}
				*self.group = Some(self.track.append_group(Frame::new(timestamp, data))?);
				Ok(())
			}
		}
	}

	/// The newest timestamp the group holds, `None` before its first frame.
	pub fn latest(&self) -> Option<moq_net::Timestamp> {
		self.group.as_ref().and_then(|group| group.latest())
	}

	/// How many frames the group holds.
	pub fn frame_count(&self) -> usize {
		self.group.as_ref().map_or(0, |group| group.frame_count())
	}

	/// The track's timescale, which every frame timestamp is converted into.
	pub fn timescale(&self) -> Option<moq_net::Timescale> {
		self.track.info().timescale
	}
}
