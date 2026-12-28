//! cargo run -p moq-json --example state_and_log
use moq_json::{snapshot, stream, window};
use moq_net::{Timescale, Timestamp, track};
use serde_json::{Value, json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
	pollster::block_on(run())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let info = track::Info::default().with_timescale(Timescale::MILLI);
	let start = Timestamp::from_secs(1)?;

	// Snapshot takes a track::Consumer so it can resubscribe for the latest state.
	let state = broadcast
		.create_track("state", info.clone().with_compression(track::Compression::Deflate))
		.ok_or("state exists")?;
	let mut states = snapshot::Consumer::<Value>::new(state.consume(), Default::default());
	let mut state = snapshot::Producer::new(state, Default::default());
	state.update(&json!({"online": true}), start)?;
	let _state = state.finish()?;
	assert_eq!(states.next().await?.ok_or("missing state")?.value["online"], true);

	// Stream and Window take a track::Subscriber. The reader chooses the subscription.
	let log = broadcast.create_track("log", info.clone()).ok_or("log exists")?;
	let mut records = stream::Consumer::<String>::new(log.subscribe(None), Default::default());
	let mut log = stream::Producer::new(log, Default::default());
	log.append(&"hello", start)?;
	log.append(&"world", Timestamp::from_secs(2)?)?;
	let _log = log.finish()?;
	assert_eq!(records.next().await?.ok_or("missing first record")?.value, "hello");
	assert_eq!(records.next().await?.ok_or("missing second record")?.value, "world");
	assert!(records.next().await?.is_none());

	let chat = broadcast.create_track("chat", info).ok_or("chat exists")?;
	let mut events = window::Consumer::<String>::new(chat.subscribe(None), Default::default());
	let mut chat = window::Producer::new(chat, Default::default());
	chat.push(&"hello", start)?;
	let _chat = chat.finish()?;
	let event = events.next().await?.ok_or("missing chat message")?;
	assert!(matches!(event.value, window::Event::Checkpoint { records, .. } if records == ["hello"]));
	Ok(())
}

#[cfg(test)]
#[test]
fn state_and_log_round_trip() {
	main().unwrap();
}
