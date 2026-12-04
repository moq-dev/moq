/// Whether a producer still publishes, or how it ended its track.
///
/// Another handle may end the track first, so the track alone can't say what this producer did:
/// its later calls report its own outcome.
#[derive(Default)]
pub(crate) enum State {
	#[default]
	Open,
	Finished,
	/// The first cause wins.
	Aborted(crate::Error),
}

impl State {
	/// Refuse the call once this producer ended the track.
	pub(crate) fn check(&self) -> crate::Result<()> {
		match self {
			Self::Open => Ok(()),
			Self::Finished => Err(moq_net::Error::Closed.into()),
			Self::Aborted(err) => Err(err.clone()),
		}
	}

	/// Record an abort, unless an earlier one already gave the cause.
	pub(crate) fn abort(&mut self, err: crate::Error) {
		if !matches!(self, Self::Aborted(_)) {
			*self = Self::Aborted(err);
		}
	}
}

/// The track a producer writes to: held while the producer may publish, and released once a
/// failure ends it.
///
/// A failure no caller can be handed (a guard's publish on drop, a log's first record) would
/// otherwise leave the track open, and its readers waiting on a publisher that never writes
/// again, until every clone of the producer drops. Releasing it ends them as dropping it does.
pub(crate) enum Raw {
	Held(moq_net::track::Producer),
	Released(Released),
}

/// What a released track still answers: the identity to subscribe by, and its demand.
pub(crate) struct Released {
	name: std::sync::Arc<str>,
	info: moq_net::track::Info,
	broadcast: moq_net::broadcast::Info,
	demand: moq_net::track::Demand,
}

impl Raw {
	/// The held track, or [`moq_net::Error::Closed`] once released.
	pub(crate) fn held(&self) -> std::result::Result<&moq_net::track::Producer, moq_net::Error> {
		match self {
			Self::Held(track) => Ok(track),
			Self::Released(_) => Err(moq_net::Error::Closed),
		}
	}

	/// Drop this handle's track, ending its readers unless another clone of it lives on.
	pub(crate) fn release(&mut self) {
		if let Self::Held(track) = self {
			let released = Released {
				name: track.name().into(),
				info: track.info().clone(),
				broadcast: track.broadcast().clone(),
				demand: track.demand(),
			};
			*self = Self::Released(released);
		}
	}

	/// Subscribe to the track. Once released, the subscriber ends as the released track's readers
	/// did, since nothing is left to subscribe to.
	pub(crate) fn subscribe(&self) -> moq_net::track::Subscriber {
		match self {
			Self::Held(track) => track.subscribe(None),
			Self::Released(released) => {
				// A stand-in under the same identity, dropped unfinished as the original was.
				let broadcast = released.broadcast.clone().produce();
				let track = broadcast
					.create_track(released.name.clone(), released.info.clone())
					.expect("a new broadcast holds no track");
				track.subscribe(None)
			}
		}
	}

	/// A watch-only handle to the track's demand, which reports the closure once released.
	pub(crate) fn demand(&self) -> moq_net::track::Demand {
		match self {
			Self::Held(track) => track.demand(),
			Self::Released(released) => released.demand.clone(),
		}
	}
}
