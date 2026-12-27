//! The ICE side of a str0m peer connection: one UDP socket, its candidates, and
//! the loop that drives an [`str0m::Rtc`](str0m::Rtc) over it.
//!
//! str0m is sans-IO, so [`Agent::drive`] alternates between feeding it datagrams
//! and timeouts and draining what it produces (transmits, events, the next
//! timeout).
//!
//! str0m requires every mutation of an `Rtc` to be followed by draining its output
//! to a timeout before the next one. The agent owns that cycle: [`Agent::rtc`] is
//! read only, and the [`RtcMut`] guard from [`Agent::rtc_mut`] drains when dropped,
//! queueing the events for [`Agent::drive`].
//!
//! A dual-stack socket (`[::]`) reports an IPv4 peer as an IPv4-mapped IPv6
//! address and refuses a send to a real `V4` destination. Neither form leaks past
//! this module: inbound sources are unmapped by [`canonical`], since ICE pairs
//! candidates by address family, and outbound destinations are mapped back.

use std::sync::LazyLock;

mod agent;
mod answer;
mod lite;
mod sources;
#[cfg(test)]
pub(crate) use sources::MAX_CANDIDATES;
mod wire;
#[cfg(feature = "test-support")]
pub(crate) use wire::Receive;

/// Keeps suppression from outliving its scope: tracing decides once whether anything wants a
/// callsite, and asks only the current dispatcher while no second one is registered, so one first
/// reached under suppression would never log for the sessions that want it.
static SECOND: LazyLock<tracing::Dispatch> =
	LazyLock::new(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));

/// str0m 0.26 debug-logs raw events with their entire plaintext payload before
/// returning them. Scope suppression to the synchronous poll, including the
/// second poll used to pair an encrypted transmit with its raw event.
pub(crate) fn poll_output(rtc: &mut str0m::Rtc, raw_packets: bool) -> Result<str0m::Output, str0m::RtcError> {
	if raw_packets {
		LazyLock::force(&SECOND);
		tracing::dispatcher::with_default(&tracing::Dispatch::none(), || rtc.poll_output())
	} else {
		rtc.poll_output()
	}
}

pub(crate) use agent::{Agent, Error, SocketError, canonical};
pub(crate) use answer::Answer;
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) use answer::ffmpeg_reply;
pub(crate) use wire::{INBOX, Inbound, Link, Packet, Pin, Sender, Socket, Transmit, reader};

/// Keep one count per send path, regardless of how often the peer changes address.
#[derive(Default)]
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq, Hash))]
pub(crate) struct SendFailures(u64);

impl SendFailures {
	pub(crate) fn report(&mut self, dst: std::net::SocketAddr, err: std::io::Error) {
		self.0 = self.0.saturating_add(1);
		let failures = self.0;
		if failures.is_power_of_two() {
			let suppressed = (failures / 2).saturating_sub(1);
			tracing::warn!(%err, %dst, failures, suppressed, "send failed");
		}
	}
}
