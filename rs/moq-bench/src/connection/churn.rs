//! The publisher and its viewers share a schedule, but each viewer still waits for
//! the relay to announce the exact generation before it can start reading.
use super::*;
use kio::clock::{self, Instant};
use moq_net::{Timestamp, origin};
use rand::distr::{Distribution, weighted::WeightedIndex};

#[cfg(test)]
mod test;

pub(crate) struct Plan {
	publishers: u64,
	start: Instant,
	ranks: [WeightedIndex<f64>; 2],
}

impl Plan {
	pub(crate) fn new(publishers: u64, start: Instant) -> Self {
		Self {
			publishers,
			start,
			ranks: std::array::from_fn(|class| {
				WeightedIndex::new(
					(class as u64..publishers)
						.step_by(2)
						.enumerate()
						.map(|(rank, _)| 1.0 / (rank + 1) as f64),
				)
				.expect("each class has a publisher")
			}),
		}
	}

	pub(crate) fn assign(&self, index: u64, rng: &mut impl RngExt) -> Slot {
		let publisher = if index < self.publishers {
			index
		} else {
			let class = (index - self.publishers) % 2;
			2 * self.ranks[class as usize].sample(rng) as u64 + class
		};
		Slot {
			publisher,
			start: self.start,
			publishers: self.publishers,
		}
	}
}

#[derive(Clone, Copy)]
pub(crate) struct Slot {
	publisher: u64,
	publishers: u64,
	start: Instant,
}

pub(super) struct Driver {
	pub index: u64,
	pub namespace: String,
	pub rolled: Rolled,
	pub publish: origin::Producer,
	pub consume: origin::Consumer,
	pub config: Arc<crate::Config>,
	pub stats: Arc<Stats>,
}

impl Slot {
	pub(crate) fn targets(self, index: u64) -> (u64, u64) {
		if index == self.publisher {
			(1, 0)
		} else {
			(0, if self.media() { 2 } else { 1 })
		}
	}

	fn media(self) -> bool {
		self.publisher.is_multiple_of(2)
	}

	// Stagger withdrawals over the first lifetime after ramp. A delayed task
	// skips expired generations instead of replaying a backlog of withdrawals.
	fn generation(self, now: Instant, lifetime: u64) -> (u64, Instant) {
		let first = self.start.saturating_add(
			Duration::from_millis(lifetime).mul_f64((self.publisher + 1) as f64 / self.publishers as f64),
		);
		if now < first {
			return (0, first);
		}
		let elapsed = (now - first).as_millis() as u64;
		(
			1 + elapsed / lifetime,
			first.saturating_add(Duration::from_millis(elapsed - elapsed % lifetime + lifetime)),
		)
	}

	pub(super) async fn run(self, driver: Driver) -> anyhow::Result<()> {
		let Driver {
			index,
			namespace,
			rolled,
			publish,
			consume,
			config,
			stats,
		} = driver;
		let (lifetime, rejoin) = if self.media() {
			(config.media_lifetime_ms, config.media_rejoin_ms)
		} else {
			(config.chat_lifetime_ms, config.chat_rejoin_ms)
		};
		loop {
			let (generation, end) = self.generation(clock::now(), lifetime);
			let path = format!("{namespace}/{}/{generation}", self.publisher);
			let work = async {
				if index == self.publisher {
					let route = publish.route(path.as_str(), origin::RouteOptions::hidden())?;
					let broadcast = route.broadcast();
					let published = Published::new(stats.clone());
					let _active = Gauge::inc(&stats.broadcasts);
					if self.media() {
						let info = track::Info::default()
							.with_timescale(moq_net::Timescale::MILLI)
							.with_max_age(None);
						let video = broadcast
							.create_track("video", info.clone())
							.ok_or_else(|| anyhow::anyhow!("duplicate video"))?;
						let audio = broadcast
							.create_track("audio", info)
							.ok_or_else(|| anyhow::anyhow!("duplicate audio"))?;
						route.announce()?;
						let sound = Rolled {
							fps: 50,
							frame_size: 300,
							group_size: 4,
							..rolled
						};
						tokio::try_join!(
							produce_track(index, &path, rolled, video, &published),
							produce_track(index, &path, sound, audio, &published)
						)?;
						Ok(())
					} else {
						let chat = broadcast
							.create_track("chat", track::Info::default().with_max_age(None))
							.ok_or_else(|| anyhow::anyhow!("duplicate chat"))?;
						route.announce()?;
						bursts(chat, config.burst, &published).await
					}
				} else {
					let broadcast = consume
						.follow(path.as_str(), None)?
						.available()
						.await?
						.ok_or_else(|| anyhow::anyhow!("missing churn broadcast"))?;
					let mut sequence = Sequence::new(&stats);
					loop {
						let read = async {
							if self.media() {
								// Replaying the full delay budget at each rejoin would dominate latency and throughput.
								let [video, audio] = [broadcast.track("video")?, broadcast.track("audio")?];
								tokio::try_join!(
									drain_track(from_latest(&video, track::Order::Descending), &stats),
									drain_track(from_latest(&audio, track::Order::Descending), &stats)
								)?;
							} else {
								lossless(broadcast.track("chat")?, &mut sequence).await?;
							}
							anyhow::bail!("churn track ended before withdrawal")
						};
						tokio::select! {
							result = read => return result,
							_ = clock::sleep(Duration::from_millis(rejoin)) => {}
						}
						// Stay off the track for a burst so rejoining exercises FETCH even on loopback.
						clock::sleep(BURST_INTERVAL).await;
					}
				}
			};
			tokio::select! {
				biased;
				_ = clock::sleep_until(end) => {},
				result = work => if clock::now() < end { return result }
			}
		}
	}
}

const BURST_INTERVAL: Duration = Duration::from_millis(200);

async fn bursts(chat: track::Producer, burst: u64, published: &Published) -> anyhow::Result<()> {
	let mut ticker = clock::interval(BURST_INTERVAL);
	ticker.set_missed_tick_behavior(clock::MissedTickBehavior::Delay);
	let mut key = 0u64;
	loop {
		ticker.tick().await;
		for _ in 0..burst {
			let mut payload = [0u8; 300];
			payload[..8].copy_from_slice(&key.to_be_bytes());
			let group = chat.append_group(Frame::new(Timestamp::unscaled(key), Bytes::copy_from_slice(&payload)))?;
			group.finish_at(key + 1)?;
			published.stats.frame_sent(payload.len());
			key += 1;
		}
		published.establish();
	}
}

/// Every group from the latest on, without replaying those retained before it.
async fn from_latest(source: &track::Consumer, order: track::Order) -> anyhow::Result<track::Ordered> {
	let asking = |start| track::Subscription::default().with_ranges([track::Range::from(start).with_order(order)]);
	let mut reader = source.subscribe(asking(track::Start::LATEST)).await?.ordered();
	if let Some(latest) = reader.largest().await {
		reader.update(asking(track::Start::Time(latest.group)))?;
	}
	Ok(reader)
}

async fn lossless(source: track::Consumer, sequence: &mut Sequence<'_>) -> anyhow::Result<()> {
	let stats = sequence.stats;
	let _active = Gauge::inc(&stats.subscriptions);
	let mut reader = from_latest(&source, track::Order::Ascending).await?;

	let mut established = None;
	while let Some(item) = reader.next_item().await? {
		let (keys, mut live) = match item {
			track::Item::Group(group) => (
				group.start
					..group
						.start
						.checked_add(1)
						.ok_or_else(|| anyhow::anyhow!("invalid group key"))?,
				Some(group),
			),
			track::Item::Gap { range, .. } => (range, None),
			_ => continue,
		};
		// Rejoining at the live edge can repeat the last group or jump over a burst.
		// Every missing key since the first join must still be readable from history.
		let next = sequence.last.map_or(keys.start, |last| last + 1);
		for key in next..keys.end {
			let bytes = if key == keys.start
				&& let Some(group) = live.take()
			{
				message(group, key).await.ok()
			} else {
				None
			};
			let size = match bytes {
				Some(size) => size,
				None => {
					use anyhow::Context;
					let fetched = source
						.fetch_group(key, None)
						.await
						.with_context(|| format!("unrecoverable lossless gap at group {key}"))?;
					let size = message(fetched, key).await?;
					stats.groups_recovered.fetch_add(1, Ordering::Relaxed);
					size
				}
			};
			stats.messages.fetch_add(1, Ordering::Relaxed);
			stats.frame_recv(size);
			stats.groups_recv.fetch_add(1, Ordering::Relaxed);
			sequence.reached(key, true)?;
			established.get_or_insert_with(|| Gauge::inc(&stats.subscriptions_established));
		}
	}
	Ok(())
}

async fn message(mut group: group::Consumer, key: u64) -> anyhow::Result<usize> {
	let frame = group
		.read_frame()
		.await?
		.ok_or_else(|| anyhow::anyhow!("empty message"))?;
	anyhow::ensure!(
		frame.payload.starts_with(&key.to_be_bytes()) && group.read_frame().await?.is_none(),
		"invalid message {key}"
	);
	Ok(frame.payload.len())
}
