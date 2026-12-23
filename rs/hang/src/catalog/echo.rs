use serde::{Deserialize, Serialize};

/// The relative broadcast prefix under which viewers may publish feedback.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[deprecated(note = "Replaced by `hang::feedback` over `LISTEN`/`PUBLISH` in 0.23.0.")]
pub struct Echo {
	/// The feedback prefix relative to the broadcast serving this catalog.
	pub path: moq_net::path::Relative,
}

#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
impl Echo {
	/// Solicit feedback under a prefix relative to the catalog's broadcast.
	#[expect(deprecated, reason = "serves the deprecated `.echo` APIs until 0.23.0 removes them")]
	pub fn new(path: impl Into<moq_net::path::Relative>) -> Self {
		Self { path: path.into() }
	}
}
