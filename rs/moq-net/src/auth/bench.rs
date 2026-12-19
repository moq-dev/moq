//! A session combining many tokens' grants, for the `claims` bench's `tokens`.

use bytes::Bytes;

use super::{Credential, Grant, Link};
use crate::Prefixes;

/// A session holding `tokens` granted tokens, each its own region, whose peer re-grants one.
pub struct TokenBench {
	pub(crate) link: Link,
	duplex: bool,
	/// The token the peer re-grants.
	id: u64,
	/// Whether its grant holds the extra region now.
	widened: bool,
	/// The region a re-grant adds and drops.
	extra: Prefixes,
	/// Held so every token stays presented.
	_credentials: Vec<Credential>,
}

impl TokenBench {
	/// `tokens` tokens, each granted `t/<n>`, whose peer re-grants the first with `extra` added
	/// and dropped again.
	pub(crate) fn new(tokens: usize, extra: &str, duplex: bool) -> Self {
		let link = Link::new(true);
		let mut credentials = Vec::new();
		for n in 0..tokens {
			let credential = (link.present(Bytes::from(format!("t{n}")), true)).expect("the token is presented");
			let token = credential.presented.id;
			link.open(token);
			link.granted(token, Self::grant([format!("t/{n}")], duplex));
			credentials.push(credential);
		}
		let extra = std::iter::once(crate::Prefix::try_from(extra).expect("a valid prefix")).collect();
		Self {
			link,
			duplex,
			id: credentials.first().expect("at least one token").presented.id,
			widened: false,
			extra,
			_credentials: credentials,
		}
	}

	/// The re-grant moves what the session covers: its region is no token's.
	pub fn moving(tokens: usize) -> Self {
		Self::new(tokens, "x", false)
	}

	/// The re-grant moves nothing: another token already covers its region.
	pub fn covered(tokens: usize) -> Self {
		Self::new(tokens, "t/1/x", false)
	}

	/// One AUTH_OK re-granting the token, flipping its extra region.
	pub fn regrant(&mut self) {
		self.widened = !self.widened;
		let mut prefixes: Vec<String> = vec!["t/0".to_string()];
		if self.widened {
			prefixes.extend(self.extra.iter().map(|prefix| prefix.to_string()));
		}
		self.link.granted(self.id, Self::grant(prefixes, self.duplex));
	}

	fn grant(subscribe: impl IntoIterator<Item = String>, duplex: bool) -> Grant {
		let mut grant = Grant::default();
		grant.publish = Prefixes::new();
		grant.subscribe = (subscribe.into_iter())
			.map(|prefix| crate::Prefix::try_from(prefix.as_str()).expect("a valid prefix"))
			.collect();
		if duplex {
			grant.publish = grant.subscribe.clone();
		}
		grant.expires = None;
		grant
	}
}
