//! The ICE side of a str0m peer connection: one UDP socket, its candidates, and
//! the loop that drives an [`str0m::Rtc`](str0m::Rtc) over it. The socket is
//! either the agent's own or a port shared with other stacks ([`Transmit`]).
//!
//! str0m is sans-IO, so [`Agent::next`] alternates between feeding it datagrams
//! and timeouts and draining what it produces (transmits, events, the next
//! timeout).
//!
//! str0m requires every mutation of an `Rtc` to be followed by draining its output
//! to a timeout before the next one. The agent owns that cycle: [`Agent::rtc`] is
//! read only, and the [`RtcMut`] guard from [`Agent::rtc_mut`] drains when dropped,
//! queueing the events for [`Agent::next`].
//!
//! A dual-stack socket (`[::]`) reports an IPv4 peer as an IPv4-mapped IPv6
//! address and refuses a send to a real `V4` destination. Neither form leaks past
//! this module: inbound sources are unmapped by [`canonical`], since ICE pairs
//! candidates by address family, and each [`Transmit`] maps outbound destinations
//! back for its real socket.

mod agent;
mod wire;

pub(crate) use agent::{Agent, Error, canonical};
pub(crate) use wire::{INBOX, Inbound, Packet, Pin, Sending, Socket, Transmit, udp};
