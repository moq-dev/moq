//! Ownership handles returned by finished media producers.

/// The internal pair whose field order is part of the ownership contract.
///
/// The catalog rendition is dropped first so its name is removed before the
/// track producer unlists the transport track.
pub(crate) struct Kept {
	pub(crate) _rendition: Option<Box<dyn Send + Sync>>,
	pub(crate) _track: moq_net::track::Producer,
}

/// Keeps finished tracks that were not retained by the catalog.
///
/// Dropping this handle releases the unretained tracks. A catalog-retained
/// track does not need a handle and is released by catalog history eviction.
#[must_use = "dropping it releases the unretained tracks"]
pub struct Hold {
	pub(crate) kept: Vec<Kept>,
}

impl Hold {
	pub(crate) fn one(kept: Kept) -> Self {
		Self { kept: vec![kept] }
	}

	/// Hold `kept`, or `None` when there is nothing to hold: an owner stores every hold it is
	/// given until its broadcast closes, so an empty one would only leak.
	pub(crate) fn new(kept: Vec<Kept>) -> Option<Self> {
		(!kept.is_empty()).then_some(Self { kept })
	}

	/// Move what `other` holds into `slot`.
	pub(crate) fn merge(slot: &mut Option<Self>, other: Option<Self>) {
		match (slot.as_mut(), other) {
			(Some(hold), Some(other)) => hold.kept.extend(other.kept),
			(None, other) => *slot = other,
			(Some(_), None) => {}
		}
	}
}
