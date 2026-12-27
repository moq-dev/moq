//! The export over a real moq-net session: a recording cursor and the served playlists for a
//! publisher on the far side of one, through moq-hls's public API only.

#![cfg(feature = "server")]

mod burst;
mod conformance;
mod disconnect;
mod finish;
mod import;
mod open_segment;
mod player;
mod recording;
mod restart;
mod server;
mod support;

#[path = "../fixtures/history.rs"]
mod history;

#[tokio::test(start_paused = true)]
async fn shared_catalog_history() {
	history::join().await;
}
