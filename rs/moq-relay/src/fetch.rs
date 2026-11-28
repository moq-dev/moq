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
/// The newest is read off a live subscription, the one request every copy answers, including
/// one received over moq-lite-05/06, whose upstream can't be asked by key. Fails before
/// returning when the group can never be served: [`moq_net::Error::NotFound`] locally,
/// including a track that ends before any group, or [`moq_net::StreamError::NotFound`] from
/// upstream.
pub async fn fetch_group(track: &moq_net::track::Consumer, start: Option<u64>) -> moq_net::Result<Fetched> {
	if let Some(start) = start {
		let group = track.fetch_group(start, None).await?;
		return Ok(Fetched { group, _feed: None });
	}

	let mut subscriber = track.subscribe(None).await?;
	let group = subscriber.recv_group().await?.ok_or(moq_net::Error::NotFound)?;
	Ok(Fetched {
		group,
		_feed: Some(subscriber),
	})
}
