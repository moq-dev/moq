//! cargo run -p moq-tokio --example pubsub
//! Add a relay URL to run the two ends on separate connections instead of one local origin.

use anyhow::Context;
use moq_net::{Timestamp, frame::Frame, origin, track};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	let source = moq_tokio::origin::spawn();
	let (_route, _finished) = publish(&source)?;

	if let Some(url) = std::env::args().nth(1) {
		let url = url::Url::parse(&url)?;
		let sink = moq_tokio::origin::spawn();
		let mut client = moq_tokio::connect::Config::default().init(Default::default())?;
		if let Some(token) = std::env::var_os("MOQ_TOKEN") {
			client = client.with_credentials(vec![token.to_str().context("invalid token encoding")?.parse()?]);
		}
		let publisher = client.clone().with_publisher(&source).connect(url.clone()).await?;
		let subscriber = client.clone().with_subscriber(sink.clone()).connect(url).await?;
		let result = tokio::select! {
			result = read(sink.consume()) => result,
			result = publisher.closed() => anyhow::bail!("publisher ended early: {result:?}"),
			result = subscriber.closed() => anyhow::bail!("subscriber ended early: {result:?}"),
		};
		let (sent, received) = tokio::join!(publisher.close(), subscriber.close());
		client.close().await;
		result?;
		sent?;
		received?;
	} else {
		read(source.consume()).await?;
	}
	Ok(())
}

// Keep both handles while serving late readers. The route owns the broadcast.
fn publish(origin: &origin::Producer) -> anyhow::Result<(origin::Route, track::Finished)> {
	let route = origin.route("greeting", origin::RouteOptions::hidden())?;
	let info = track::Info::default().with_max_age(None);
	let chat = route.broadcast().create_track("chat", info).context("track exists")?;
	route.announce()?;

	// Untimed groups use consecutive keys. Finish each before opening the next.
	let group = chat.append_group(Frame::new(Timestamp::unscaled(0), "hello"))?;
	group.finish_at(1)?;
	let group = chat.append_group(Frame::new(Timestamp::unscaled(1), "world"))?;
	group.finish_at(2)?;
	Ok((route, chat.finish()?))
}

async fn read(consumer: origin::Consumer) -> anyhow::Result<()> {
	let mut following = consumer.follow("greeting", None)?;
	let broadcast = following.available().await?.context("greeting offline")?;
	// Ask for older groups first, then read them in order even if delivery races.
	let range = track::Range::ALL.with_order(track::Order::Ascending);
	let mut groups = broadcast.track("chat")?.subscribe(range).await?.ordered();
	for expected in ["hello", "world"] {
		let mut group = groups.next_group().await?.context("missing group")?;
		let frame = group.read_frame().await?.context("missing message")?;
		anyhow::ensure!(frame.payload == expected, "unexpected message");
		println!("{expected}");
		anyhow::ensure!(group.read_frame().await?.is_none(), "extra message");
	}
	anyhow::ensure!(groups.next_group().await?.is_none(), "extra group");
	Ok(())
}

#[cfg(test)]
#[test]
fn replay_finished_track() {
	kio::clock::sim::run(async {
		let origin = moq_tokio::origin::spawn();
		let (_route, _finished) = publish(&origin).unwrap();
		read(origin.consume()).await.unwrap();
	});
}
