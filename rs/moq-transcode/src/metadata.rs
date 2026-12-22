//! Group timing for the output's metadata readers, read from a source track's own timing.
//!
//! A rung's metadata carries its source groups' boundaries and no frames. Neither the video
//! encoder, which may skip or reorder pictures, nor the audio packetizer keeps source frame
//! ordinals, so no frame prefix is known before encoding. Nothing here opens a codec or adds
//! demand to a rung's payload track.

#[cfg(test)]
mod test;

use std::future::Future;
use std::task::Poll;

use moq_net::track::{Order, Range, Start, Subscription};
use moq_net::{broadcast, group, meta, track};

use crate::feed::SUPERSEDED;
use crate::rung::{Ended, GROUP_STALL, Retire, until_live, until_wanted};

/// The track a metadata track takes its timing from.
#[derive(Clone)]
pub(crate) struct Timing {
	/// Looked up per read, since a held track handle is interest in the source.
	pub broadcast: broadcast::Consumer,
	pub name: String,
	/// The scale of both tracks, `None` for a scale-less one.
	pub scale: Option<moq_net::Timescale>,
	/// Whether the output's payload is this very track, so its frame timestamps hold too.
	pub same: bool,
	/// Fires as the rung retires: nothing new is followed, and what is open still lands.
	pub retire: Retire,
	/// Fires once the source catalog has finished.
	pub ending: Retire,
}

enum Step {
	Skip(Option<std::ops::Range<u64>>),
	Group(moq_net::Result<Option<meta::Group>>),
}

type Job = Box<dyn FnMut(&kio::Waiter) -> Poll<()> + Send>;

fn job(future: impl Future<Output = ()> + Send + 'static) -> Job {
	let mut future = Box::pin(future);
	Box::new(move |waiter| waiter.poll_future(future.as_mut()))
}

/// Run `work` to its end with `jobs` running beside it.
async fn beside<T>(jobs: &mut kio::Tasks<Job>, work: impl Future<Output = T>) -> T {
	let mut work = std::pin::pin!(work);
	kio::wait(|waiter| {
		let _ = jobs.poll(waiter);
		waiter.poll_future(work.as_mut())
	})
	.await
}

/// Run `jobs` until none is left.
async fn finish(jobs: &mut kio::Tasks<Job>) {
	kio::wait(|waiter| jobs.poll(waiter)).await
}

impl Timing {
	/// Serve the accepted metadata track `producer`, live edge and history, until it closes,
	/// its rung retires, or the source ends.
	pub(crate) async fn serve(self, producer: track::Producer, requests: track::Requests) {
		let (drainer, draining) = Retire::channel();
		let mut fills = kio::Tasks::new();
		let ended = {
			let live = self.live(&producer, requests.clone());
			tokio::pin!(live);
			loop {
				tokio::select! {
					biased;
					ended = &mut live => break ended,
					() = finish(&mut fills), if !fills.is_empty() => {}
					fill = requests.requested_fill() => match fill {
						Ok(Some(fill)) => fills.push(job(self.clone().fill(fill, draining.clone()))),
						Ok(None) | Err(_) => return,
					},
				}
			}
		};
		// As for payload, history asked for before the end or the retirement still lands. The
		// end is only known once no fill can add a group.
		let finished = matches!(ended, Ended::Finished);
		if matches!(ended, Ended::Unfinished) && (self.same || !self.ending.is_fired()) {
			return;
		}
		drainer.send_replace(true);
		while let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&kio::Waiter::noop()) {
			fills.push(job(self.clone().fill(fill, draining.clone())));
		}
		drop(requests);
		finish(&mut fills).await;
		if finished {
			let _ = producer.finish();
		}
	}

	async fn subscribe(&self, range: Range) -> moq_net::Result<meta::Subscriber> {
		let track = match self.same {
			// The payload copy, already on this broadcast.
			true => self.broadcast.meta(&self.name)?,
			false => self.broadcast.timestamps(&self.name)?,
		};
		track.subscribe(Subscription::default().with_ranges([range])).await
	}

	/// [`Self::follow`] the live edge until it ends or the rung retires, and let the groups it
	/// opened land.
	async fn live(&self, producer: &track::Producer, claims: track::Requests) -> Ended {
		// A group ends beside the next one opening, or never, so none waits for another.
		let mut copies = kio::Tasks::new();
		let mut retire = self.retire.clone();
		let ended = tokio::select! {
			biased;
			() = retire.fired() => Ended::Retired,
			ended = self.follow(producer, claims, &mut copies) => ended,
		};
		// Someone else's open track must not hold up the shutdown.
		if !(self.same && matches!(ended, Ended::Unfinished)) {
			finish(&mut copies).await;
		}
		ended
	}

	/// Follow the live edge while a subscription reaches it, opening each output group as its
	/// source group opens.
	///
	/// Groups go through `claims`, which skips nothing below them: an earlier group stays owed
	/// to whoever asks for it, for [`Self::fill`] to serve.
	async fn follow(&self, producer: &track::Producer, claims: track::Requests, copies: &mut kio::Tasks<Job>) -> Ended {
		let mut ending = self.ending.clone();
		let mut edge = None;
		loop {
			tokio::select! {
				biased;
				() = finish(copies), if !copies.is_empty() => continue,
				wanted = until_live(producer, true, edge) => if wanted.is_err() {
					return Ended::Unfinished;
				},
				() = self.broadcast.closed() => return Ended::Unfinished,
				() = ending.fired() => return Ended::Unfinished,
			}
			let join = Range::from(Start::Live {
				min: Some(std::time::Duration::ZERO),
				max: Some(SUPERSEDED),
			});
			let mut source = tokio::select! {
				source = beside(copies, self.subscribe(join.with_order(Order::Ascending))) => match source {
					Ok(source) => source.ordered(),
					Err(err) => return self.lost(err),
				},
				unused = until_live(producer, false, edge) => match unused {
					Ok(()) => continue,
					Err(_) => return Ended::Unfinished,
				},
			};
			let (mut skipping, mut ended) = (true, false);
			loop {
				tokio::select! {
					biased;
					unused = until_live(producer, false, edge) => match unused {
						Ok(()) => break,
						Err(_) => return Ended::Unfinished,
					},
					step = kio::wait(|waiter| {
						let _ = copies.poll(waiter);
						if skipping && let Poll::Ready(groups) = source.poll_next_skip(waiter) {
							return Poll::Ready(Step::Skip(groups));
						}
						source.poll_next_group(waiter).map(Step::Group)
					}) => match step {
						Step::Skip(Some(groups)) => claims.skip_groups(groups),
						Step::Skip(None) => skipping = false,
						Step::Group(Ok(Some(group))) => {
							edge = edge.max(Some(group.start));
							// A fill may have beaten the live edge to it.
							if claims.has_group(group.start) {
								continue;
							}
							let target = self.stamp(group.start).and_then(|start| claims.create_metadata(start));
							match target {
								Ok(target) => copies.push(job(copy(group, target, self.same))),
								Err(err) => tracing::debug!(%err, group = group.start, "refused a source group's timing"),
							}
						}
						Step::Group(Ok(None)) => {
							if let Err(err) = beside(copies, source.finished()).await {
								return self.lost(err);
							}
							return Ended::Finished;
						}
						Step::Group(Err(err)) => return self.lost(err),
					},
					// The output's own tracks end before the catalog does. One that has not is
					// someone else's, and must not hold up the shutdown.
					() = ending.fired(), if self.same && !ended => {
						ended = source.poll_finished(&kio::Waiter::noop()).is_ready();
						if !ended {
							return Ended::Unfinished;
						}
					},
				}
			}
		}
	}

	fn lost(&self, err: moq_net::Error) -> Ended {
		tracing::debug!(%err, track = self.name, "source timing ended");
		Ended::Unfinished
	}

	fn stamp(&self, start: u64) -> moq_net::Result<moq_net::Timestamp> {
		match self.scale {
			Some(scale) => {
				let overflow = |_| moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch);
				moq_net::Timestamp::new(start, scale).map_err(overflow)
			}
			None => Ok(moq_net::Timestamp::unscaled(start)),
		}
	}

	/// Serve one fill from the source's own history, in one read rather than a group at a time:
	/// the groups cost next to nothing to hold. Returns once its readers took or left it.
	async fn fill(self, fill: track::FillGroups, mut draining: Retire) {
		let mut retire = self.retire.clone();
		let mut watch = fill.clone();
		let taken = async move { while watch.wanted_changed().await.is_some() {} };
		tokio::pin!(taken);
		let mut copies = kio::Tasks::new();
		let served = {
			let serve = self.answer(&fill, &mut copies);
			tokio::select! {
				result = serve => Some(result),
				() = &mut taken => None,
				// The source may not produce the rest in the time a retired rung has left.
				() = async { retire.fired().await; kio::clock::sleep(GROUP_STALL).await } => {
					Some(Err(moq_net::Error::Stream(moq_net::StreamError::NotFound)))
				}
			}
		};
		if let Some(Err(err)) = &served {
			tracing::debug!(%err, track = self.name, "could not read the source's timing");
			fill.refuse_groups(fill.floor()..fill.end(), err.clone());
		}
		// The live edge leaves a group to the fill holding it, so each is copied to its end.
		finish(&mut copies).await;
		if served.is_some() {
			// The cache holds what a reader has yet to take only while the fill lives.
			tokio::select! {
				() = taken => {}
				() = draining.fired() => {}
			}
		}
	}

	/// Answer every group `fill` owes, each copied by a task of `copies`.
	async fn answer(&self, fill: &track::FillGroups, copies: &mut kio::Tasks<Job>) -> moq_net::Result<()> {
		let start = fill.start().group;
		// The first key not answered yet.
		let mut next = start;
		if fill.frame_start(start) != 0 {
			// Without frames there is nothing to continue a reader's head with.
			fill.refuse_groups(
				start..start + 1,
				moq_net::Error::Stream(moq_net::StreamError::NotSupported),
			);
			next += 1;
			if next == fill.end() {
				return Ok(());
			}
		}
		let accept = |group: meta::Group, copies: &mut kio::Tasks<Job>| -> moq_net::Result<()> {
			if let Some(target) = fill.accept(group.start, None)? {
				copies.push(job(copy(group, target, self.same)));
			}
			Ok(())
		};
		let range = |from: u64, last: u64| {
			Range::from(Start::Time(from))
				.with_end(last)
				.with_priority(fill.priority())
				.with_order(Order::Ascending)
		};

		let mut source = beside(copies, self.subscribe(range(next, fill.end() - 1)))
			.await?
			.ordered();
		let mut found = beside(copies, source.next_group()).await?;
		// A time start is answered by the newest group from the floor through it, which the
		// source passes over when the time lies in the pause after that group.
		if fill.is_time_start() && next == start && found.as_ref().is_none_or(|group| group.start != start) {
			let held = match &found {
				Some(group) if group.start < start => found.clone(),
				_ => beside(copies, self.newest(fill.floor(), start, fill.priority())).await?,
			};
			match held.filter(|held| held.start >= fill.floor()) {
				Some(held) => accept(held, copies)?,
				None => fill.drop_groups(start..start + 1),
			}
			next = start + 1;
		}
		while let Some(group) = found {
			if group.start >= next {
				// Keys are media times, so most name no group.
				fill.drop_groups(next..group.start);
				next = group.start + 1;
				accept(group, copies)?;
			}
			found = beside(copies, source.next_group()).await?;
		}
		fill.drop_groups(next..fill.end());
		Ok(())
	}

	/// The newest source group starting from `from` through `time`.
	async fn newest(&self, from: u64, time: u64, priority: i8) -> moq_net::Result<Option<meta::Group>> {
		let range = |from: u64, order| {
			Range::from(Start::Time(from))
				.with_end(time)
				.with_priority(priority)
				.with_order(order)
		};
		// Arrival order alone does not prove a group the newest, so read on from it in key order.
		let mut read = self.subscribe(range(from, Order::Descending)).await?;
		let candidate = loop {
			match read.recv_group().await? {
				Some(group) if (from..=time).contains(&group.start) => break group.start,
				Some(_) => {}
				None => return Ok(None),
			}
		};
		let mut read = self.subscribe(range(candidate, Order::Ascending)).await?.ordered();
		let mut newest = None;
		while let Some(group) = read.next_group().await? {
			if (from..=time).contains(&group.start) {
				newest = Some(group);
			}
		}
		Ok(newest)
	}
}

/// Resolves once a group has had no reader for [`GROUP_STALL`].
async fn unread(mut demand: group::Demand) {
	loop {
		while demand.wanted_changed().await.unwrap_or(false) {}
		tokio::select! {
			biased;
			changed = demand.wanted_changed() => if changed.is_err() { return },
			() = kio::clock::sleep(GROUP_STALL) => return,
		}
	}
}

/// Copy a source group's end, and its frames' timestamps where they are the output's too. A
/// group the source loses, or nobody reads, is dropped unfinished and costs no other: a later
/// reader asks for it again.
async fn copy(mut source: meta::Group, mut target: group::Producer, frames: bool) {
	let start = source.start;
	let unread = unread(target.demand());
	let result = async {
		while let Some(frame) = source.next_frame().await? {
			if frames {
				target.write_timestamp(frame.timestamp)?;
			}
		}
		match source.end() {
			Some(end) => target.finish_at(end),
			None => target.finish(),
		}
		.map(drop)
	};
	tokio::select! {
		biased;
		result = result => if let Err(err) = result {
			tracing::debug!(%err, group = start, "lost a source group's timing");
		},
		() = unread => tracing::debug!(group = start, "left a group's timing nobody reads"),
	}
}

/// Serve the metadata of a track published on `output` itself, such as a catalog, which the
/// output's timestamp-only metadata would otherwise leave to nobody.
pub(crate) async fn mirror(output: broadcast::Consumer, request: track::Request, ending: Retire) {
	let name = request.name().to_string();
	let demand = request.demand();
	let info = async { output.track(&name)?.info().await };
	let info = tokio::select! {
		info = info => match info {
			Ok(info) => info,
			Err(err) => return request.reject(err),
		},
		_ = until_wanted(&demand, false) => return,
	};
	// Only a rung retires.
	let (_serving, retire) = Retire::channel();
	let timing = Timing {
		broadcast: output,
		name,
		scale: info.timescale,
		same: true,
		retire,
		ending,
	};
	let requests = request.requests();
	let producer = request.accept(info);
	timing.serve(producer, requests).await;
}
