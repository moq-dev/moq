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

mod agent;
mod answer;
mod wire;
#[cfg(feature = "test-support")]
pub(crate) use wire::Receive;

/// str0m 0.26 debug-logs raw events with their entire plaintext payload before
/// returning them. Scope suppression to the synchronous poll, including the
/// second poll used to pair an encrypted transmit with its raw event.
pub(crate) fn poll_output(rtc: &mut str0m::Rtc, raw_packets: bool) -> Result<str0m::Output, str0m::RtcError> {
	if raw_packets {
		tracing::dispatcher::with_default(&tracing::Dispatch::none(), || rtc.poll_output())
	} else {
		rtc.poll_output()
	}
}

#[cfg(test)]
pub(crate) use agent::Driver;
pub(crate) use agent::{Agent, Error, SocketError, canonical};
pub(crate) use wire::{INBOX, Inbound, Link, Packet, Pin, Sender, Socket, Transmit, reader};

/// Only answers to connectivity checks can belong to a pending claimant.
/// A Binding Indication is a keepalive for the current address holder.
pub(crate) fn binding_response(message: &str0m::ice::StunMessage<'_>) -> bool {
	message.is_successful_binding_response() || message.is_failed_binding_response()
}
