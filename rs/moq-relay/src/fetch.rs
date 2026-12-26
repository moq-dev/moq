/// One fetched group, holding the live subscription that delivers it, when one does, until
/// dropped: the group carries no demand of its own, so without it the upstream feed could end
/// before the group's last frames arrive.
pub(crate) struct Fetched {
	/// The group, readable while this lives.
	pub group: moq_net::group::Consumer,
	_feed: Option<moq_net::track::Subscriber>,
}

impl std::ops::Deref for Fetched {
	type Target = moq_net::group::Consumer;

	fn deref(&self) -> &Self::Target {
		&self.group
	}
}

impl std::ops::DerefMut for Fetched {
	fn deref_mut(&mut self) -> &mut Self::Target {
		&mut self.group
	}
}

/// Fetch one group of `track`: the one that starts at `start`, or the newest when `None`.
///
/// The newest needs a live subscription to learn its start, kept while the group is read (see
/// [`moq_net::track::Subscriber::newest_group`]). Fails before returning when the group can
/// never be served: `moq_net::Error::Stream(StreamError::NotFound)` locally, including a track that ends before
/// any group, or [`moq_net::StreamError::NotFound`] from upstream. A group past the live edge
/// of a track fed over lite-07 is waited for until it is produced.
pub(crate) async fn fetch_group(track: &moq_net::track::Consumer, start: Option<u64>) -> moq_net::Result<Fetched> {
	if let Some(start) = start {
		let group = track.fetch_group(start, None).await?;
		return Ok(Fetched { group, _feed: None });
	}

	let mut subscriber = track.subscribe(None).await?;
	let group = subscriber
		.newest_group()
		.await?
		.ok_or(moq_net::Error::Stream(moq_net::StreamError::NotFound))?;
	Ok(Fetched {
		group,
		_feed: Some(subscriber),
	})
}

#[cfg(test)]
mod test {
	use super::*;
	use futures_util::FutureExt;
	use moq_net::frame::Frame;

	/// A newest group whose first frame is still arriving is still the newest group, and keeps
	/// arriving while it is read.
	#[test]
	fn the_newest_group_can_be_arriving() {
		let broadcast = moq_net::broadcast::Info::default().produce();
		let track = broadcast.create_track("t", moq_net::track::Info::default()).unwrap();
		let first = track
			.append_group(Frame::new(moq_net::Timestamp::unscaled(0), &b"a"[..]))
			.unwrap();
		first.finish().unwrap();
		let _arriving = track
			.append_frame(moq_net::frame::Info {
				timestamp: moq_net::Timestamp::unscaled(1),
				size: 1,
			})
			.unwrap();

		let handle = broadcast.consume().track("t").unwrap();
		let group = fetch_group(&handle, None)
			.now_or_never()
			.expect("the newest group is cached")
			.unwrap();
		assert_eq!(group.start, 1);
		// The subscription that feeds the arriving group stays until the group is let go.
		assert!(track.subscription().is_some());
		drop(group);
		assert!(track.subscription().is_none());
	}
}
