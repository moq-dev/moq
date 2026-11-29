/// One fetched group, holding the live subscription that delivers it, when one does, until
/// dropped: the group carries no demand of its own, so without it the upstream feed could end
/// before the group's last frames arrive.
pub struct Fetched {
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
/// The newest needs a live subscription to learn its start, since a fetch can only retrieve a
/// start already known. Once known it is fetched rather than read off the subscription, so an
/// evicted group is retrieved from upstream instead of waited on forever, except on a
/// [live-only](moq_net::track::Info::live_only) copy, which can't be fetched and is read off
/// the subscription instead. Fails before returning when the group can never be served:
/// [`moq_net::Error::NotFound`] locally, including a track that ends before any group, or
/// [`moq_net::StreamError::NotFound`] from upstream.
pub async fn fetch_group(track: &moq_net::track::Consumer, start: Option<u64>) -> moq_net::Result<Fetched> {
	if let Some(start) = start {
		let group = track.fetch_group(start, None).await?;
		return Ok(Fetched { group, _feed: None });
	}

	let mut subscriber = track.subscribe(None).await?;
	if subscriber.info().live_only() {
		let group = subscriber.recv_group().await?.ok_or(moq_net::Error::NotFound)?;
		return Ok(Fetched {
			group,
			_feed: Some(subscriber),
		});
	}
	// The largest names the newest group, even an empty one, possibly before it arrives.
	match subscriber.largest().await {
		Some(largest) => {
			let group = track.fetch_group(largest.group, None).await?;
			Ok(Fetched { group, _feed: None })
		}
		None => Err(moq_net::Error::NotFound),
	}
}

#[cfg(test)]
mod test {
	use super::*;
	use futures::FutureExt;

	/// A newest group whose first frame is still arriving is still the newest group.
	#[test]
	fn the_newest_group_can_be_arriving() {
		let broadcast = moq_net::broadcast::Info::default().produce();
		let track = broadcast.create_track("t", moq_net::track::Info::default()).unwrap();
		let mut first = track.append_group(moq_net::Timestamp::unscaled(0), &b"a"[..]).unwrap();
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
	}
}
