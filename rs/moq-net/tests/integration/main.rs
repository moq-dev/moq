//! Integration tests without feature-enabling dependencies, linked into one binary.
//!
//! Tests needing JSON consumers or the `fuzz` module live in `moq-net-tests`.
//! Each `tests/*.rs` file is its own crate that links this package and its
//! dependencies again, so add new integration tests here as a module.
//! `send.rs` stays apart because it builds on another toolchain.
//! `group_charge.rs` stays apart because its counting global allocator would
//! apply to every test in the binary.
#![expect(
	deprecated,
	reason = "tests and benches end groups without a declared end until 0.23 removes the call"
)]

/// Run the listed tests of a module again with their moq-lite-07 sessions over Kixel links: those
/// of what a link does itself, such as claims, routes, grants, and PROBE, and one or more of each
/// stream and datagram they share.
#[cfg(feature = "async")]
macro_rules! over_a_link {
	($($test:ident),* $(,)?) => {
		mod over_a_link {
			$(#[test] fn $test() { crate::support::harness::over_links(super::$test) })*
		}
	};
}

mod auth;
#[cfg(all(feature = "async", feature = "unsafe", target_os = "linux", target_env = "gnu"))]
mod cache_oracle;
mod catalog_acquisition;
mod catalog_churn;
mod claim_jobs;
mod claim_refused_exact_route;
mod compress;
mod cross_identity;
mod datagram;
mod drop_record;
mod exact;
mod expired_window;
mod extensions;
mod failover_chain;
mod fetch_fanout;
mod fetch_pipeline;
mod finished_copy_history;
mod finished_history;
mod flights;
mod forgotten_skip;
mod goaway;
mod group_reset;
mod history_after_live;
mod idle_session;
mod ietf_keys;
mod implementation;
mod late_lower_group;
mod link_config;
mod live_join;
mod logs;
mod lost_proof;
mod max_age_cache;
mod mesh_sweep;
mod mesh_withdraw;
mod model;
mod nested_claim;
mod open_group_past_ceiling;
mod ordered_frames;
mod path_routes;
mod protocol_state;
mod publisher_accounting;
#[cfg(feature = "_kixel")]
mod push;
mod range_anchors;
mod range_table;
mod range_union_fit;
mod refused_with_skip;
mod relay_upstream_close;
mod remove_fetch;
mod request_caps;
mod route_audit;
mod route_backpressure;
mod route_change;
mod route_failover;
mod route_health;
mod route_race;
mod route_stats;
mod sealed_copy_tail;
mod session_close;
mod session_panic;
mod setup_negotiation;
mod silent_hangup;
mod slow_joiner;
mod startup_rtts;
mod stream_credit;
mod subscribe_answered;
mod subscribe_priority;
mod subscribe_ranges;
mod subscription_end_integrity;
#[cfg(feature = "async")]
mod support;
mod timestamp_ids;
mod tracks;
mod untimed;
mod waiting_time_start;
mod wide_key;
mod widened_max_age;

// `cache_oracle` replays each case in fresh processes.
#[cfg(all(feature = "async", feature = "unsafe", target_os = "linux", target_env = "gnu"))]
kio::clock::sim::replayable!();

/// A subscription under one staleness budget, as a subscription-wide max age once applied.
#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
pub(crate) trait WithMax {
	/// A range from the oldest or the latest group takes every group still within `max`, or
	/// every group for `None`; another live join takes `max`; a time start stays history.
	fn with_max(self, max: impl Into<Option<std::time::Duration>>) -> Self;
}

impl WithMax for moq_net::track::Subscription {
	fn with_max(mut self, max: impl Into<Option<std::time::Duration>>) -> Self {
		use moq_net::track::Start;
		let max = max.into();
		for range in &mut self.ranges {
			range.start = match range.start {
				Start::Oldest | Start::LATEST => match max {
					Some(max) => Start::Live {
						min: None,
						max: Some(max),
					},
					None => Start::Oldest,
				},
				Start::Live { .. } => Start::Live { min: None, max },
				start => start,
			};
		}
		self
	}
}
