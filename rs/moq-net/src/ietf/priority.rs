//! Priority conversion between the IETF wire and the MoQ model.
//!
//! The wire is lower first, so `127 - priority` keeps one urgency with moq-lite's
//! `priority + 128`: the IETF byte is always `255 -` the lite byte. The unset priority 0
//! goes out as 127, one step off the draft's usual 128, to keep that.

/// The IETF priority an omitted SUBSCRIBER_PRIORITY or DEFAULT_PUBLISHER_PRIORITY stands for, as
/// the drafts define both, and the byte for a message that must carry a priority it was not given.
/// It reads as model priority -1, so a relay forwards an omitted priority as 128, not as unset 127.
pub(super) const DEFAULT_WIRE: u8 = 128;

/// Convert an IETF priority into the model's higher-first priority.
pub(super) const fn from_wire(priority: u8) -> i8 {
	(127 - priority as i16) as i8
}

/// Convert the model's higher-first priority into an IETF priority.
pub(super) const fn to_wire(priority: i8) -> u8 {
	(127 - priority as i16) as u8
}

#[cfg(test)]
mod tests;
