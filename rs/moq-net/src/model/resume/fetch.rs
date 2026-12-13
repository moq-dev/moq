use super::*;

/// A fetch of one group through whichever route serves the logical track.
pub(in super::super) struct Fetching {
	pub(super) route: Consumer,
	pub(super) key: u64,
	pub(super) options: track::FetchOptions,
	pub(super) logical: kio::Consumer<track::TrackState>,
	/// The fetch in flight, and the copy it went to.
	pub(super) pending: Option<Asked>,
	/// The generation of a finished track's last copy that failed this fetch, which leaves
	/// it to the copy served after the end.
	pub(super) left: Option<u64>,
}

/// Which copy a fetch went to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
	/// The serving copy of a route generation.
	Serving(u64),
	/// A staged copy, by stage id: its info is still in flight.
	Staged(u64),
}

pub(super) struct Asked {
	pub(super) target: Target,
	pub(super) fetch: kio::Pending<track::Fetching>,
	/// What a staged copy answered, held until that copy is spliced.
	pub(super) answer: Option<Result<group::Consumer>>,
	/// The route's [`news`](Route::news) when it was asked.
	pub(super) news: u64,
}

impl Fetching {
	/// How the staged copy last asked failed the fetch, if it did.
	pub(super) fn staged_failure(&mut self, waiter: &kio::Waiter) -> Option<Error> {
		let asked = self.pending.as_mut()?;
		if !matches!(asked.target, Target::Staged(_)) {
			return None;
		}
		if asked.answer.is_none()
			&& let Poll::Ready(result) = kio::Task::poll(&mut *asked.fetch, waiter)
		{
			asked.answer = Some(result);
		}
		match &asked.answer {
			Some(Err(err)) => Some(err.clone()),
			_ => None,
		}
	}

	/// Whether the serving copy or the staged one changed since the snapshot of `generation`
	/// and `staged`.
	pub(super) fn moved(&self, generation: u64, staged: Option<u64>) -> bool {
		let route = self.route.state.read();
		route.generation != generation || route.staged.as_ref().map(|(id, _)| *id) != staged
	}

	/// Poll for the serving copy or the staged one to change, or for no front to be left to
	/// change it.
	pub(super) fn poll_moved(&self, generation: u64, staged: Option<u64>, waiter: &kio::Waiter) -> Poll<()> {
		match self.route.state.poll(waiter, |route| {
			let moved = route.generation != generation || route.staged.as_ref().map(|(id, _)| *id) != staged;
			match moved || !route.phase.moves() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}) {
			Poll::Pending => Poll::Pending,
			Poll::Ready(_) => Poll::Ready(()),
		}
	}
}

impl kio::Task for Fetching {
	type Output = Result<group::Consumer>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		loop {
			let (generation, serving, staged, spliced, news) = {
				let route = self.route.state.read();
				(
					route.generation,
					route.answering().map(|(generation, copy)| (generation, copy.clone())),
					route.staged.clone(),
					route.spliced,
					route.news,
				)
			};
			// A finished track's last copy that failed this fetch leaves it to the copy served
			// after the end.
			let serving = match serving {
				Some((last, _)) if last != generation && self.left == Some(last) => {
					self.route.state.read().copy.clone().map(|copy| (generation, copy))
				}
				serving => serving,
			};
			let staged_id = staged.as_ref().map(|(id, _)| *id);
			// A fetch sent to a staged copy carries on once that copy is spliced.
			if let Some(asked) = &mut self.pending
				&& serving.is_some()
				&& let Target::Staged(id) = asked.target
				&& spliced == Some(id)
			{
				asked.target = Target::Serving(generation);
			}
			// The serving copy answers; with none, the copy whose info is in flight is asked
			// at once rather than a round trip later, and judged once it is spliced.
			let (target, copy) = match (serving, staged) {
				(Some((generation, serving)), _) => (Target::Serving(generation), serving),
				(None, Some((id, copy))) if self.route.moves() => (Target::Staged(id), copy),
				(None, _) => {
					if self.route.moves() {
						ready!(self.poll_moved(generation, staged_id, waiter));
						continue;
					}
					// The route moved since the snapshot, as the front left it.
					if self.moved(generation, staged_id) {
						continue;
					}
					// A fetch whose staged copy failed reports that failure once no route
					// follows, as one the serving copy failed does.
					if let Some(err) = self.staged_failure(waiter) {
						return Poll::Ready(Err(err));
					}
					return match self.route.end() {
						Some(Some(Err(err))) => Poll::Ready(Err(err)),
						_ => Poll::Ready(Err(Error::Stream(StreamError::NotFound))),
					};
				}
			};
			// Re-read whenever the route moved past the snapshot, even if no front is left to
			// move it again: the copy served last may answer what the snapshot's cannot.
			if self.poll_moved(generation, staged_id, waiter).is_ready() && self.moved(generation, staged_id) {
				continue;
			}
			// The same copy is asked again only when it withdrew the fetch and the table moved
			// since while its route still wins, as the front asks a track stranded on it.
			let stale = |asked: &Asked| {
				asked.target != target
					|| (asked.news != news && matches!(&asked.answer, Some(Err(err)) if err.unroutable()))
			};
			if self.pending.as_ref().is_none_or(stale) {
				self.pending = Some(Asked {
					target,
					fetch: copy.fetch_range(self.key, self.options.clone()),
					answer: None,
					news,
				});
			}
			let asked = self.pending.as_mut().expect("asked above");
			let result = match asked.answer.take() {
				Some(result) => result,
				None => match kio::Task::poll(&mut *asked.fetch, waiter) {
					Poll::Ready(result) => result,
					Poll::Pending => {
						return match self.route.end() {
							Some(Some(Err(err))) => Poll::Ready(Err(err)),
							_ => Poll::Pending,
						};
					}
				},
			};
			// Never handed out before its copy's info passes the front's check.
			let Target::Serving(served) = target else {
				asked.answer = Some(result);
				return match self.route.end() {
					Some(Some(Err(err))) => Poll::Ready(Err(err)),
					_ => Poll::Pending,
				};
			};
			let serving = copy;
			return match result {
				Ok(group) => {
					// The copy may have widened its fill; the caller still reads only its range.
					let group = group
						.with_range(self.options.options.frame_start..)
						.with_end(self.options.end);
					let handoff = group.handoff();
					let news = Some(asked.news);
					Poll::Ready(Ok(group.with_recover(Recover {
						key: self.key,
						reader: None,
						route: self.route.watch(),
						generation: served,
						copy: serving.clone(),
						handoff,
						lease: None,
						out: None,
						logical: Some(self.logical.clone()),
						fetch: None,
						news,
						recovering: false,
						judged: false,
						excusing: false,
						live: Arc::default(),
						stale_under: None,
					})))
				}
				// A finished track's last copy failed: the copy served after the end is already
				// there, whether or not a front may still replace it.
				Err(err) if (err.retryable() || copy_failed(&serving)) && served != generation => {
					self.left = Some(served);
					continue;
				}
				// The route failed: ask the next one, unless none will come and none came since
				// the snapshot, which a front may have spliced just before concluding. Kept as
				// the answer, since the same copy is never asked twice.
				Err(err)
					if (err.retryable() || copy_failed(&serving))
						&& (self.route.moves() || self.moved(generation, staged_id)) =>
				{
					let unroutable = err.unroutable();
					if let Some(asked) = &mut self.pending {
						asked.answer = Some(Err(err));
					}
					// A withdrawal is asked again on news since the ask.
					let asked = self.pending.as_ref().map_or(news, |asked| asked.news);
					if unroutable
						&& self
							.route
							.state
							.poll(waiter, |route| match route.news != asked {
								true => Poll::Ready(()),
								false => Poll::Pending,
							})
							.is_ready()
					{
						continue;
					}
					ready!(self.poll_moved(generation, staged_id, waiter));
					continue;
				}
				Err(err) => Poll::Ready(Err(err)),
			};
		}
	}
}
