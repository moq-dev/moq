//! moq-lite-07 delivery interop: one publisher and one subscriber session through the relay.
//!
//! The publisher serves a millisecond track `clock` whose groups start every second, each
//! ending at the next with four frames 250 ms apart, every frame's payload its own timestamp.
//! Group 6000 is retracted, and the newest, 7000, declares no end. It also lists an untimed,
//! compressed track `spare` and a datagram track `clock`. The subscriber checks, in order, on one session: the TRACKS listing, a time
//! range, a multi-range subscription, a group fetch, a range across the retracted group, the
//! latest group, a bounded live join reaching back by its max age, a live join following the live
//! edge, a SUBSCRIBE_UPDATE widening it, a refresh, the listing's removals, and the track's
//! declared end.
//!
//! The subscriber prints `live`, `tracks`, and `end` on stdout for the harness to pass to the
//! publisher's stdin, and the harness adds `clean end` once the subscriber's read is clean.
//! Keep the scenario, every range's parameters, and the listing in step with
//! `test/interop/clients/js-native/lite07.ts`.
//!
//!     interop-lite07 publish|subscribe URL BROADCAST

#![expect(
	deprecated,
	reason = "interop covers groups that end without a declared end, as released peers send them"
)]

use std::{collections::BTreeSet, time::Duration};

use anyhow::{Context, bail, ensure};
use moq_net::{
	Timescale, Timestamp,
	broadcast::{Kind, Listed, TracksEvent},
	frame::Frame,
	track::{Order, Position, Range, Start, Subscription},
};
use tokio::io::AsyncBufReadExt;

const VERSION: &str = "moq-lite-07";
/// Each group's span, and the spacing of its frames.
const SPAN: u64 = 1000;
const FRAMES: [u64; 4] = [0, 250, 500, 750];
/// The groups written before any subscriber, the retracted one, and the track's end.
const HISTORY: [u64; 7] = [0, 1000, 2000, 3000, 4000, 5000, 7000];
const RETRACTED: u64 = 6000;
const LATEST: u64 = 7000;
const LIVE: u64 = 8000;
const REFRESHED: u64 = 9000;
const END: u64 = 10000;

/// The listing every subscriber must see, sorted.
const LISTING: [&str; 3] = [
	"datagrams clock priority=2 timescale=1000",
	"track clock priority=3 timescale=1000 max_age=none refresh=1000/0 compression=none",
	"track spare priority=1 timescale=none max_age=500 refresh=none/none compression=deflate",
];

fn at(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).expect("a small timestamp")
}

/// Append the group starting at `start`, ending it at the next second.
fn append(track: &moq_net::track::Producer, start: u64) -> anyhow::Result<()> {
	write(track, start)?.finish_at(start + SPAN)?;
	Ok(())
}

/// Append the group starting at `start` with all its frames, leaving it open.
fn write(track: &moq_net::track::Producer, start: u64) -> anyhow::Result<moq_net::group::Producer> {
	let mut group = track.append_group(Frame::new(at(start), start.to_string()))?;
	for offset in &FRAMES[1..] {
		group.write_frame(Frame::new(at(start + offset), (start + offset).to_string()))?;
	}
	Ok(group)
}

/// Read one whole group, checking every frame's timestamp and payload.
async fn read(group: &mut moq_net::group::Consumer) -> anyhow::Result<u64> {
	let start = group.start;
	ensure!(start.is_multiple_of(SPAN), "group {start} is not on a second");
	for offset in FRAMES {
		let frame = group
			.read_frame()
			.await?
			.with_context(|| format!("short group {start}"))?;
		let want = start + offset;
		ensure!(
			frame.timestamp == at(want),
			"frame {want} stamped {:?}",
			frame.timestamp
		);
		ensure!(
			frame.payload[..] == *want.to_string().as_bytes(),
			"wrong payload at {want}"
		);
	}
	ensure!(group.read_frame().await?.is_none(), "extra frame in group {start}");
	Ok(start)
}

/// Read every group a bounded subscription delivers, until it ends.
async fn drain(mut track: moq_net::track::Subscriber) -> anyhow::Result<BTreeSet<u64>> {
	let mut seen = BTreeSet::new();
	while let Some(mut group) = track.recv_group().await? {
		let start = read(&mut group).await?;
		ensure!(seen.insert(start), "group {start} delivered twice");
	}
	Ok(seen)
}

fn range(start: Start, end: Option<u64>, priority: i8, order: Order) -> Range {
	Range::from(start)
		.with_end(end)
		.with_priority(priority)
		.with_order(order)
}

fn subscription(ranges: impl IntoIterator<Item = Range>) -> Subscription {
	Subscription::default().with_ranges(ranges)
}

fn describe(name: &str, info: &Listed) -> String {
	let opt = |value: Option<String>| value.unwrap_or_else(|| "none".to_string());
	match info {
		Listed::Track(info) => format!(
			"track {name} priority={} timescale={} max_age={} refresh={}/{} compression={}",
			info.priority,
			opt(info.timescale.map(|scale| scale.to_string())),
			opt(info.max_age.map(|age| age.as_millis().to_string())),
			opt(info.refresh.ratio.map(|ratio| ratio.to_string())),
			opt(info.refresh.interval.map(|interval| interval.as_millis().to_string())),
			match info.compression {
				moq_net::track::Compression::None => "none",
				moq_net::track::Compression::Deflate => "deflate",
				_ => "other",
			},
		),
		Listed::Datagrams(info) => format!(
			"datagrams {name} priority={} timescale={}",
			info.priority,
			opt(info.timescale.map(|scale| scale.to_string())),
		),
		_ => format!("unknown {name}"),
	}
}

fn kind(kind: Kind) -> &'static str {
	match kind {
		Kind::Track => "track",
		Kind::Datagrams => "datagrams",
		_ => "unknown",
	}
}

/// The next listing change, as `<event> <kind> <name>`.
async fn change(tracks: &mut moq_net::broadcast::Tracks) -> anyhow::Result<String> {
	Ok(match tracks.next().await?.context("listing ended")? {
		TracksEvent::Removed { kind: k, name, .. } => format!("removed {} {name}", kind(k)),
		TracksEvent::Finished { kind: k, name, .. } => format!("finished {} {name}", kind(k)),
		other => bail!("unexpected listing event: {other:?}"),
	})
}

async fn command(
	commands: &mut tokio::io::Lines<impl tokio::io::AsyncBufRead + Unpin>,
	want: &str,
) -> anyhow::Result<()> {
	let got = commands.next_line().await?;
	ensure!(got.as_deref() == Some(want), "expected command {want:?}, got {got:?}");
	Ok(())
}

async fn publish(client: moq_tokio::Client, url: url::Url, path: &str) -> anyhow::Result<()> {
	let origin = moq_tokio::origin::spawn();
	let route = origin.route(path, moq_net::origin::RouteOptions::hidden())?;
	let broadcast = route.broadcast();
	let mut track = broadcast
		.create_track(
			"clock",
			moq_net::track::Info::default()
				.with_timescale(Timescale::MILLI)
				.with_priority(3)
				.with_max_age(None)
				// A ratio no join reaches, so only an explicit refresh asks, at once.
				.with_refresh(
					moq_net::track::Refresh::default()
						.with_ratio(1000)
						.with_interval(Duration::ZERO),
				),
		)
		.context("the track already exists")?;
	let spare = broadcast
		.create_track(
			"spare",
			moq_net::track::Info::default()
				.with_priority(1)
				.with_max_age(Duration::from_millis(500))
				.with_compression(moq_net::track::Compression::Deflate),
		)
		.context("the track already exists")?;
	let datagrams = broadcast
		.create_datagrams(
			"clock",
			moq_net::datagram::Info::default()
				.with_timescale(Timescale::MILLI)
				.with_priority(2),
		)
		.context("the datagram track already exists")?;
	for start in HISTORY {
		if start == LATEST {
			// Retracted while open: never produced, so its start is skipped for good.
			track
				.append_group(Frame::new(at(RETRACTED), RETRACTED.to_string()))?
				.skip();
		}
		if start == LATEST {
			// The newest group declares no end, so the wall clock never ages it out while the
			// track pauses: the latest join finds it however long the earlier steps take.
			write(&track, start)?.finish()?;
		} else {
			append(&track, start)?;
		}
	}
	route.announce()?;
	let session = client.clone().with_publisher(&origin).connect(url).await?;
	let mut commands = tokio::io::BufReader::new(tokio::io::stdin()).lines();

	command(&mut commands, "live").await?;
	append(&track, LIVE)?;
	let demand = track.demand();
	demand.refresh().await?;
	append(&track, REFRESHED)?;
	eprintln!("lite07 refreshed");

	command(&mut commands, "tracks").await?;
	// Dropping a track's producer unlists it unfinished; finishing a datagram track finishes it.
	drop(spare);
	datagrams.finish();

	command(&mut commands, "end").await?;
	track.finish_at(Position::group(END))?;
	// A track that declared its end leaves the listing finished once its producer is released.
	drop(track);

	// A finished track is not a drained transport: hold the session until the reader is done.
	command(&mut commands, "clean end").await?;
	broadcast.close();
	session.close().await?;
	eprintln!("lite07 acknowledged");
	Ok(())
}

async fn subscribe(client: moq_tokio::Client, url: url::Url, path: &str) -> anyhow::Result<()> {
	let origin = moq_tokio::origin::spawn();
	let consumer = origin.consume();
	let session = client.clone().with_subscriber(origin).connect(url).await?;
	let broadcast = consumer
		.follow(path, None)?
		.available()
		.await?
		.context("went offline before serving")?;
	let remote = broadcast.track("clock")?;

	// TRACKS: every listed track with its info, then SYNCED.
	let mut tracks = broadcast.tracks()?;
	let mut listed = Vec::new();
	loop {
		match tracks.next().await?.context("listing ended before syncing")? {
			TracksEvent::Added { name, info, .. } => listed.push(describe(&name, &info)),
			TracksEvent::Synced => break,
			other => bail!("unexpected listing event before syncing: {other:?}"),
		}
	}
	listed.sort();
	ensure!(listed == LISTING, "wrong listing: {listed:?}");
	eprintln!("lite07 step=tracks ok");

	// A time range: the group containing each end, every frame's timestamp intact.
	let seen = drain(
		remote
			.subscribe(subscription([range(
				Start::Time(2500),
				Some(4200),
				1,
				Order::Ascending,
			)]))
			.await?,
	)
	.await?;
	ensure!(seen == BTreeSet::from([2000, 3000, 4000]), "time range read {seen:?}");
	eprintln!("lite07 step=time ok");

	// Two ranges of their own priority and order: the oldest group, and one in the middle.
	let seen = drain(
		remote
			.subscribe(subscription([
				range(Start::Oldest, Some(0), 0, Order::Descending),
				range(Start::Time(5000), Some(5999), 5, Order::Ascending),
			]))
			.await?,
	)
	.await?;
	ensure!(seen == BTreeSet::from([0, 5000]), "multi-range read {seen:?}");
	eprintln!("lite07 step=ranges ok");

	// One group by its exact start.
	let mut group = remote.fetch_group(3000, None).await?;
	ensure!(read(&mut group).await? == 3000, "fetched the wrong group");
	eprintln!("lite07 step=fetch ok");

	// A bounded range across the retracted group ends only once its start is accounted for. It
	// ends at the newest group's own start, the one time that group, declaring no end, provably holds.
	let seen = drain(
		remote
			.subscribe(subscription([range(
				Start::Time(5000),
				Some(LATEST),
				0,
				Order::Ascending,
			)]))
			.await?,
	)
	.await?;
	ensure!(
		seen == BTreeSet::from([5000, 7000]),
		"range across the retracted group read {seen:?}"
	);
	eprintln!("lite07 step=skip ok");

	// The default subscription joins the latest group.
	let mut latest = remote.subscribe(None).await?;
	let mut group = latest.recv_group().await?.context("no latest group")?;
	ensure!(
		read(&mut group).await? == LATEST,
		"joined {} rather than the latest",
		group.start
	);
	drop(latest);
	eprintln!("lite07 step=latest ok");

	// A live join whose max age reaches past every group, however long the earlier steps took.
	let reaching = Start::Live {
		min: None,
		max: Some(Duration::from_secs(3600)),
	};
	let seen = drain(
		remote
			.subscribe(subscription([range(reaching, Some(LATEST), 0, Order::Ascending)]))
			.await?,
	)
	.await?;
	ensure!(seen == BTreeSet::from(HISTORY), "max age read {seen:?}");
	eprintln!("lite07 step=age ok");

	// A live join follows the live edge.
	let live = range(Start::LATEST, None, 2, Order::Descending);
	let mut track = remote.subscribe(subscription([live])).await?;
	let mut group = track.recv_group().await?.context("live join ended")?;
	ensure!(
		read(&mut group).await? == LATEST,
		"live join delivered group {}",
		group.start
	);
	println!("live");
	let mut group = track.recv_group().await?.context("live join ended")?;
	ensure!(read(&mut group).await? == LIVE, "live join missed group {LIVE}");
	eprintln!("lite07 step=live ok");

	// Retune the live range and add a history range: only the newly covered group arrives.
	track.update(subscription([
		live.with_priority(4),
		range(Start::Time(1000), Some(1000), 0, Order::Ascending),
	]))?;
	let mut group = track.recv_group().await?.context("update ended the subscription")?;
	ensure!(
		read(&mut group).await? == 1000,
		"widening delivered {} for 1000",
		group.start
	);
	eprintln!("lite07 step=update ok");

	// An explicit refresh asks the publisher for a newer group, whatever the ratio.
	track.refresh().await?;
	let mut group = track.recv_group().await?.context("refresh ended the subscription")?;
	ensure!(
		read(&mut group).await? == REFRESHED,
		"refresh delivered {}",
		group.start
	);
	eprintln!("lite07 step=refresh ok");

	println!("tracks");
	let mut changes = BTreeSet::from([change(&mut tracks).await?, change(&mut tracks).await?]);
	ensure!(
		changes
			== BTreeSet::from([
				"finished datagrams clock".to_string(),
				"removed track spare".to_string()
			]),
		"wrong listing changes: {changes:?}"
	);
	eprintln!("lite07 step=listing ok");

	println!("end");
	ensure!(track.recv_group().await?.is_none(), "a group past the end");
	ensure!(track.finished().await? == Position::group(END), "wrong declared end");
	eprintln!("lite07 step=end ok");

	// The publisher released the track after declaring its end, so it leaves the listing finished.
	changes.clear();
	changes.insert(change(&mut tracks).await?);
	ensure!(
		changes == BTreeSet::from(["finished track clock".to_string()]),
		"wrong listing change at the end: {changes:?}"
	);
	eprintln!("lite07 step=unlisted ok");

	eprintln!("lite07 clean tracks,time,ranges,fetch,skip,latest,age,live,update,refresh,listing,end,unlisted");
	session.close().await?;
	Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
	let args: Vec<_> = std::env::args().collect();
	ensure!(args.len() == 4, "usage: interop-lite07 publish|subscribe URL BROADCAST");
	let url: url::Url = args[2].parse()?;
	let mut config = moq_tokio::connect::Config::default();
	config.version.push(VERSION.parse().map_err(anyhow::Error::msg)?);
	config.websocket.enabled = Some(false);
	let client = config.init(Default::default())?.with_reconnect(false);
	match args[1].as_str() {
		"publish" => publish(client.clone(), url, &args[3]).await?,
		"subscribe" => subscribe(client.clone(), url, &args[3]).await?,
		role => bail!("unknown role: {role}"),
	}
	// Dropping only queues the QUIC close; send it before the runtime stops.
	client.close().await;
	Ok(())
}
