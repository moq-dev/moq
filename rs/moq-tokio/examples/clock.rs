//! Publish or subscribe to a clock track over MoQ.
//!
//! Each minute is its own group; each second is a frame within that group. The
//! first frame of every group is the `"YYYY-MM-DD HH:MM:"` prefix so subsequent
//! `"SS"` frames stay small. Useful as a tiny reference for [`moq_net`] and for
//! sanity-checking relay connectivity and latency.
//!
//! Run with:
//!
//! ```text
//! cargo run -p moq-tokio --example clock -- --connect https://relay.example.com/anon --broadcast clock publish
//! cargo run -p moq-tokio --example clock -- --connect https://relay.example.com/anon --broadcast clock subscribe
//! ```

use std::time::Duration;

use anyhow::Context;
use kio::clock::Wall;
use moq_net::frame::Frame;
use moq_net::*;

#[derive(usage_rs::Cli, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(name = "clock")]
#[usage(settings)]
struct Config {
	/// The name of the broadcast to publish or subscribe to.
	#[usage(long)]
	broadcast: String,

	/// The MoQ client configuration.
	#[usage(flatten)]
	client: moq_tokio::connect::Peer,

	/// The name of the clock track.
	#[usage(long, default = "seconds")]
	track: String,

	/// The log configuration.
	#[usage(flatten)]
	log: moq_tokio::Log,

	/// Whether to publish the clock or consume it.
	#[usage(subcommand)]
	role: Command,
}

#[derive(usage_rs::Subcommands, Clone)]
enum Command {
	Publish,
	Subscribe,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	// Rendered through `answer` rather than the generated `parse()`, which would echo a
	// malformed `--connect` URL whole.
	let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
	let argv: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsString::as_os_str).collect();
	let config = Config::parse_from(&argv)
		.unwrap_or_else(|err| moq_tokio::cli::answer(Config::spec(), Config::command(), &argv, err).exit());
	config.log.init()?;

	let url = config.client.target.url.clone().context("--connect is required")?;
	let client = config.client.init(Default::default())?;

	tracing::info!(url = %moq_tokio::RedactedUrl::new(&url), "connecting to server");

	let track = config.track;

	let origin = moq_tokio::origin::spawn();

	match config.role {
		Command::Publish => {
			// Created hidden, so it is announced only once the track exists and a
			// subscriber acting on the announcement finds it.
			let route = origin
				.route(&config.broadcast, moq_net::origin::RouteOptions::hidden())
				.context("failed to create broadcast")?;
			let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
			let track = route
				.broadcast()
				.create_track(track, info)
				.context("the track already exists")?;
			route.announce().context("failed to announce broadcast")?;
			let clock = Publisher::new(track);

			let reconnect = client.with_publisher(&origin).connect(url).await?;

			// Keep the result out of the `select!` arm (a `?` there would return
			// before the close below runs), so the broadcast is always closed.
			let result = tokio::select! {
				res = reconnect.closed() => res.map_err(Into::into),
				res = clock.run() => res,
			};

			// End the broadcast on exit.
			route.broadcast().close();
			result
		}
		Command::Subscribe => {
			let reconnect = client.with_subscriber(origin.clone()).connect(url).await?;

			// IETF MoQ + the current origin::Consumer API don't let us call
			// `session.consume_broadcast(&path)` directly, so loop on announces
			// instead. This also makes the subscriber reconnect-aware.
			tracing::info!(broadcast = %config.broadcast, "waiting for broadcast to be online");

			let path = moq_net::Path::new(&config.broadcast)?;
			let scope =
				moq_net::Prefixes::from(moq_net::Prefix::try_from(path.as_str()).context("invalid broadcast name")?);
			let consumer = origin
				.scope("", &scope)
				.context("not allowed to consume broadcast")?
				.consume();
			let mut announced = consumer.announced();

			let mut clock: Option<Subscriber> = None;

			loop {
				tokio::select! {
					Some(event) = announced.next() => match event {
						// A restart is a new broadcast: subscribe to it afresh.
						announce::Event::Present(update) => {
							tracing::info!(broadcast = %update.prefix, "broadcast is online, subscribing to track");
							let broadcast = consumer.request(&update.prefix, None).await?;
							let track = broadcast
								.track(&track)?.subscribe(None).await?;
							clock = Some(Subscriber::new(track));
						}
						announce::Event::Absent(update) => {
							tracing::warn!(broadcast = %update.prefix, "broadcast ended, waiting...");
						}
						_ => {}
					},
					res = reconnect.closed() => return Ok(res?),
					// Drops the previous subscriber on each new announce.
					Some(res) = async { Some(clock.take()?.run(|time| println!("{time}")).await) } => res.context("clock error")?,
				}
			}
		}
	}
}

struct Publisher {
	track: track::Producer,
}

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);

/// The time since the Unix epoch, on this host's clock.
fn unix_now() -> Duration {
	Wall::now().saturating_duration_since(Wall::UNIX_EPOCH)
}

/// The first whole second after `time`.
fn next_second(time: Duration) -> Duration {
	Duration::from_secs(time.as_secs()) + SECOND
}

/// The first whole minute after `time`.
fn next_minute(time: Duration) -> Duration {
	Duration::from_secs(time.as_secs() / 60 * 60) + MINUTE
}

/// `time` in the track's timescale.
fn millis(time: Duration) -> anyhow::Result<u64> {
	Ok(u64::try_from(time.as_millis())?)
}

/// `time` in UTC, as `"YYYY-MM-DD HH:MM:"`.
fn format_minute(time: Duration) -> String {
	let minutes = time.as_secs() / 60;
	let (days, hour, minute) = (minutes / 60 / 24, minutes / 60 % 24, minutes % 60);

	// `civil_from_days` from https://howardhinnant.github.io/date_algorithms.html, for days since
	// the epoch. Its years start in March, so a leap day comes last, and repeat every 400 (an era).
	let days = days + 719_468; // 0000-03-01 to 1970-01-01
	let (era, day) = (days / 146_097, days % 146_097);
	let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
	let day = day - (365 * year + year / 4 - year / 100);
	let month = (5 * day + 2) / 153; // 0 is March
	let day = day - (153 * month + 2) / 5 + 1;
	let (month, carry) = if month < 10 { (month + 3, 0) } else { (month - 9, 1) };
	let year = era * 400 + year + carry;

	format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:")
}

impl Publisher {
	fn new(track: track::Producer) -> Self {
		Self { track }
	}

	async fn run(self) -> anyhow::Result<()> {
		let mut now = unix_now();

		loop {
			// A group starts at its first frame, the minute's base, in the track's milliseconds.
			let mut group = self
				.track
				.append_group(Frame::new(Timestamp::from_millis(millis(now)?)?, format_minute(now)))?;

			let end = next_minute(now);
			while now < end {
				let seconds = format!("{:02}", now.as_secs() % 60);
				group.write_frame(Frame::new(Timestamp::from_millis(millis(now)?)?, seconds))?;

				let next = next_second(now);
				kio::clock::sleep(next - now).await;

				// Read the time again in case we overslept, but never publish a second twice.
				now = unix_now().max(next);
			}

			// End the group where the next one starts, and before starting it: a live subscriber
			// gives up on a group still open once a newer one exists.
			group.finish_at(millis(now)?)?;
		}
	}
}

struct Subscriber {
	track: track::Subscriber,
}

impl Subscriber {
	fn new(track: track::Subscriber) -> Self {
		Self { track }
	}

	/// Pass each time to `show` until the track ends.
	async fn run(mut self, mut show: impl FnMut(&str)) -> anyhow::Result<()> {
		while let Some(group) = self.track.recv_group().await? {
			// A group can fail alone, such as when a newer one supersedes it before its end
			// arrives. `recv_group` reports the track's own end or error.
			if let Err(err) = Self::read_group(group, &mut show).await {
				tracing::warn!(?err, "failed to read minute");
			}
		}

		Ok(())
	}

	async fn read_group(mut group: group::Consumer, show: &mut impl FnMut(&str)) -> anyhow::Result<()> {
		let base = group
			.read_frame()
			.await
			.context("failed to get first object")?
			.context("empty group")?;

		let base = String::from_utf8_lossy(&base.payload);

		while let Some(object) = group.read_frame().await? {
			let seconds = String::from_utf8_lossy(&object.payload);
			show(&format!("{base}{seconds}"));
		}

		Ok(())
	}
}

#[cfg(test)]
mod test {
	use super::*;
	use futures_util::FutureExt;
	use kio::clock::sim;

	/// 2026-12-25 15:49:58 UTC, two seconds before a rollover.
	const START: Duration = Duration::from_secs(1_798_213_798);

	fn create_track() -> (origin::Route, track::Producer) {
		let route = moq_tokio::origin::spawn()
			.route("clock", origin::RouteOptions::hidden())
			.unwrap();
		let info = track::Info::default().with_timescale(Timescale::MILLI);
		let track = route.broadcast().create_track("seconds", info).unwrap();
		(route, track)
	}

	/// Each minute has already ended cleanly when the next one starts.
	#[test]
	fn publisher_finishes_each_minute_before_the_next() {
		sim::run(async {
			sim::step_wall(Wall::from_unix_secs(START.as_secs()));
			let (_route, track) = create_track();
			let mut subscriber = track.subscribe(None);

			let read = async {
				let mut minute = subscriber.recv_group().await.unwrap().unwrap();
				subscriber.recv_group().await.unwrap().unwrap();

				let mut frames = Vec::new();
				while let Some(frame) = minute
					.read_frame()
					.now_or_never()
					.expect("the minute is still open")
					.unwrap()
				{
					frames.push(frame.payload);
				}
				assert_eq!(frames, ["2026-12-25 15:49:", "58", "59"]);
			};

			tokio::select! {
				res = Publisher::new(track).run() => panic!("the publisher exited: {res:?}"),
				_ = read => {}
			}
		});
	}

	/// A minute superseded while still open costs the subscriber that minute's tail, not the track.
	#[test]
	fn subscriber_survives_a_superseded_minute() {
		sim::run(async {
			sim::step_wall(Wall::from_unix_secs(START.as_secs()));
			let (_route, track) = create_track();
			let subscriber = Subscriber::new(track.subscribe(None));

			let publish = async {
				let base = Timestamp::from_millis(millis(START).unwrap()).unwrap();
				let mut stale = track.append_group(Frame::new(base, format_minute(START))).unwrap();
				stale.write_frame(Frame::new(base, "58")).unwrap();
				kio::clock::sleep(SECOND * 2).await;

				// Rolls over without ending the old minute, whose end then never arrives in time.
				let publisher = Publisher::new(track);
				tokio::select! {
					res = publisher.run() => panic!("the publisher exited: {res:?}"),
					_ = kio::clock::sleep(SECOND * 3 / 2) => {}
				}
				drop(stale);
			};

			let mut times = Vec::new();
			tokio::select! {
				res = subscriber.run(|time| times.push(time.to_string())) => panic!("the subscriber exited: {res:?}"),
				_ = publish => {}
			}
			assert_eq!(
				times,
				["2026-12-25 15:49:58", "2026-12-25 15:50:00", "2026-12-25 15:50:01"]
			);
		});
	}
}
