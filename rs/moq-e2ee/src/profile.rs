use std::fmt;
use std::str::FromStr;

use crate::error::Error;

/// The versioned format a credential protects payloads and names under.
///
/// The application names it beside the credential on its own channel. Parsing any other
/// label is refused, so a credential never falls back to another format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Profile {
	/// `moq-e2ee-01` from draft-lcurley-moq-e2ee-01.
	E2ee01,
}

impl Profile {
	/// The profile label, also the HKDF salt.
	pub fn as_str(&self) -> &'static str {
		match self {
			Self::E2ee01 => "moq-e2ee-01",
		}
	}
}

impl FromStr for Profile {
	type Err = Error;

	/// Parse a profile label.
	///
	/// # Errors
	///
	/// [`Error::Profile`] for any label but `moq-e2ee-01`.
	fn from_str(label: &str) -> Result<Self, Self::Err> {
		match label {
			"moq-e2ee-01" => Ok(Self::E2ee01),
			_ => Err(Error::Profile),
		}
	}
}

impl fmt::Display for Profile {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_str())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn refuses_other_labels() {
		assert_eq!("moq-e2ee-01".parse::<Profile>().unwrap(), Profile::E2ee01);
		assert_eq!(Profile::E2ee01.to_string(), "moq-e2ee-01");
		for label in ["moq-e2ee-00", "moq-e2ee-01-wip", "MOQ-E2EE-01", ""] {
			assert!(matches!(label.parse::<Profile>(), Err(Error::Profile)), "{label}");
		}
	}
}
