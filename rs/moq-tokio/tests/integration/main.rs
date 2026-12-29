//! Every integration test, linked into one binary.
//!
//! Each `tests/*.rs` file is its own crate that links this package and its
//! dependencies again, so add new integration tests here as a module.
#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

#[macro_use]
#[path = "../contract/mod.rs"]
mod contract;

mod backend;
mod backends;
mod broadcast;
mod cids;
mod close_code;
mod congestion;
mod datagram_delivery;
mod datagram_tracks;
mod dialer;
mod failover;
mod fresh_port;
mod gro_arrival;
mod keylog;
mod local_reader;
mod max_age;
mod migrate;
mod peer_identity;
mod provider;
mod rebind;
mod receive_credit;
mod reconnect;
mod relay_fill;
mod reset_secret;
mod runtime;
mod sim;
mod sim_client;
mod stream_code;
mod stream_limits;
mod subscription_end_integrity;
mod support;
mod tokens;
mod track_stats;
mod unannounce;
mod websocket_upgrade;
mod worker;

/// Wait until some subscriber wants the track.
async fn wanted(mut demand: moq_net::track::Demand) -> moq_net::Result<()> {
	while !demand.wanted_changed().await? {}
	Ok(())
}

/// Wait until no subscriber wants the track.
async fn unwanted(mut demand: moq_net::track::Demand) -> moq_net::Result<()> {
	while demand.wanted_changed().await? {}
	Ok(())
}
