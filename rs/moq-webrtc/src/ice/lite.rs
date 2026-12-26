//! The checks an ICE-lite agent sends, so that its peer proves where it is.
//!
//! str0m sends none in ICE-lite mode, and takes any request the peer signed with USE-CANDIDATE as
//! the word on where to send media. But a signature does not prove the request's source, so a peer
//! could point its session at a third party. Nor could the mux tell a peer that re-offers from an
//! address from one that only claims it (see `server::mux`).
//!
//! So each signed request is answered with a check to its source, and str0m sees requests only from
//! the addresses that answered one. A check is no larger than a request, goes nowhere the
//! peer did not send from, and is never retransmitted, so nothing is amplified and the addresses in
//! an offer are never contacted.

use std::collections::VecDeque;
use std::net::SocketAddr;

use str0m::ice::{StunMessage, TransId};

/// The most addresses kept of each kind. A peer checks from a handful, and the one in use is the
/// most recent.
const MAX_PATHS: usize = 16;

/// The largest request kept, an Ethernet MTU. A real one is a few hundred bytes, but a peer can pad
/// one to 64 KiB, and each session keeps up to [`MAX_PATHS`].
const MAX_REQUEST: usize = 1_500;

/// A check's priority, that of the peer-reflexive candidate it could reveal (RFC 8445 section 7.1.1),
/// by the formula and type preference of section 5.1.2.
const PRIORITY: u32 = (110 << 24) | (65_535 << 8) | 255;

/// Where a peer has answered a check, and the requests that wait for it to.
#[derive(Default)]
pub(super) struct Paths {
	/// The addresses that answered one, least recently used first.
	proved: VecDeque<SocketAddr>,
	/// The latest request of each address that did not yet, least recent first.
	held: VecDeque<Held>,
}

struct Held {
	src: SocketAddr,
	/// The local candidate it reached.
	local: SocketAddr,
	data: Vec<u8>,
}

/// A check for the peer that signed `request`, whose own ICE password is `password`. `None` if the
/// request names the peer by more than str0m can write.
pub(super) fn check(request: &StunMessage<'_>, password: &str) -> Option<Vec<u8>> {
	let (ours, theirs) = request.split_username()?;
	let username = format!("{theirs}:{ours}");
	// An agent facing an ICE-lite one always controls, so no tie is ever broken.
	let check = StunMessage::binding_request(&username, TransId::new(), false, 0, PRIORITY, false);
	let hmac = rind_str0m::default_provider().sha1_hmac_provider;
	let mut buf = vec![0; 1024];
	let len = check
		.to_bytes(Some(password.as_bytes()), &mut buf, |key, payloads| {
			hmac.sha1_hmac(key, payloads)
		})
		.ok()?;
	buf.truncate(len);
	Some(buf)
}

impl Paths {
	/// Whether a signed request from `src` may pass, since the peer answered a check there. Otherwise
	/// it waits for [`Self::answered`], replacing an older one, unless it is over [`MAX_REQUEST`].
	pub fn request(&mut self, src: SocketAddr, local: SocketAddr, data: &[u8]) -> bool {
		if self.proved.contains(&src) {
			self.touch(src);
			return true;
		}
		self.held.retain(|held| held.src != src);
		if data.len() > MAX_REQUEST {
			return false;
		}
		self.held.push_back(Held {
			src,
			local,
			data: data.to_vec(),
		});
		if self.held.len() > MAX_PATHS {
			self.held.pop_front();
		}
		false
	}

	/// The peer answered a check at `src`: the request that waited for it, and the local candidate
	/// that one reached.
	pub fn answered(&mut self, src: SocketAddr) -> Option<(SocketAddr, Vec<u8>)> {
		self.touch(src);
		let at = self.held.iter().position(|held| held.src == src)?;
		self.held.remove(at).map(|held| (held.local, held.data))
	}

	fn touch(&mut self, src: SocketAddr) {
		self.proved.retain(|proved| *proved != src);
		self.proved.push_back(src);
		if self.proved.len() > MAX_PATHS {
			self.proved.pop_front();
		}
	}
}

#[cfg(test)]
mod test;
