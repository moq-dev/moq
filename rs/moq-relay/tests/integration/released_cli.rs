//! The released command line, frozen.
//!
//! Every flag and environment variable a published `moq-relay` accepted, checked
//! against the parser this build actually has, until a breaking release drops it.
//!
//! Environment variables are the half a flag alias silently misses: an alias
//! renames the flag but leaves the variable behind, so a renamed arg keeps parsing
//! on the command line while quietly ignoring the environment. That is what this
//! pins.
//!
//! The list is the spellings the last main release actually shipped. Add to it
//! when a flag ships; only remove an entry when the spelling is deliberately
//! dropped, which is a breaking change to call out in the release notes.

use std::collections::{HashMap, HashSet};

/// `(flag, env)` for every released argument. `None` means it had no env var.
const RELEASED: &[(&str, Option<&str>)] = &[
	("auth-public", Some("MOQ_AUTH_PUBLIC")),
	("auth-public-publish", Some("MOQ_AUTH_PUBLIC_PUBLISH")),
	("auth-public-subscribe", Some("MOQ_AUTH_PUBLIC_SUBSCRIBE")),
	("cache-capacity", Some("MOQ_CACHE_CAPACITY")),
	("cache-duration", Some("MOQ_CACHE_DURATION")),
	("cache-headroom", Some("MOQ_CACHE_HEADROOM")),
	("cluster-connect", Some("MOQ_CLUSTER_CONNECT")),
	("cluster-node", Some("MOQ_CLUSTER_NODE")),
	("cluster-tier", Some("MOQ_CLUSTER_TIER")),
	("cluster-token", Some("MOQ_CLUSTER_TOKEN")),
	("internal-listen", Some("MOQ_INTERNAL_LISTEN")),
	("listen", Some("MOQ_LISTEN")),
	("log-level", Some("MOQ_LOG_LEVEL")),
	("stats-depth", Some("MOQ_STATS_DEPTH")),
	("stats-interval", Some("MOQ_STATS_INTERVAL")),
	("stats-node", Some("MOQ_STATS_NODE")),
	("stats-prefix", Some("MOQ_STATS_PREFIX")),
	("web-http-listen", Some("MOQ_WEB_HTTP_LISTEN")),
	("web-https-cert", Some("MOQ_WEB_HTTPS_CERT")),
	("web-https-key", Some("MOQ_WEB_HTTPS_KEY")),
	("web-https-listen", Some("MOQ_WEB_HTTPS_LISTEN")),
	("web-https-root", Some("MOQ_WEB_HTTPS_ROOT")),
	("web-ws", Some("MOQ_WEB_WS")),
];

/// Every flag name the parser accepts today, including aliases and hidden args.
fn flags(cmd: &usage_rs::argv::spec::CommandMeta<'_>) -> HashSet<String> {
	let mut out = HashSet::new();
	for flag in cmd.flags {
		for long in flag.flag.longs {
			out.insert((*long).to_string());
		}
	}
	for sub in cmd.subcommands {
		out.extend(flags(sub));
	}
	out
}

/// Every environment variable the parser reads, mapped to the flag that reads it.
fn envs(cmd: &usage_rs::argv::spec::CommandMeta<'_>) -> HashMap<String, String> {
	let mut out = HashMap::new();
	for flag in cmd.flags {
		let name = flag.flag.longs.first().copied().unwrap_or(flag.flag.name);
		for env in flag
			.env
			.into_iter()
			.chain(flag.extra.env_fallback.iter().copied())
			.chain(flag.extra.deprecated_env.iter().copied())
		{
			out.insert(env.to_string(), name.to_string());
		}
	}
	for sub in cmd.subcommands {
		out.extend(envs(sub));
	}
	out
}

#[test]
fn released_flags_still_parse() {
	let cmd = moq_relay::spec().root;
	let flags = flags(cmd);

	let missing: Vec<&str> = RELEASED
		.iter()
		.map(|(flag, _)| *flag)
		.filter(|flag| !flags.contains(*flag))
		.collect();

	assert!(
		missing.is_empty(),
		"released flags no longer parse: {missing:?}\nKeep a renamed spelling working until a breaking release drops it."
	);
}

#[test]
fn released_env_vars_are_still_read() {
	let cmd = moq_relay::spec().root;
	let envs = envs(cmd);

	let missing: Vec<&str> = RELEASED
		.iter()
		.filter_map(|(_, env)| *env)
		.filter(|env| !envs.contains_key(*env))
		.collect();

	assert!(
		missing.is_empty(),
		"released env vars are silently ignored: {missing:?}\nA flag alias carries the flag name only; keep the old variable as a fallback."
	);
}
