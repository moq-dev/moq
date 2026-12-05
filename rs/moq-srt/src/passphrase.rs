//! The passphrase an SRT connection encrypts with.

use std::fmt;
use std::str::FromStr;

use srt_protocol::settings::KeySettings;
use srt_tokio::options::{self, KeySize};

use crate::{Error, Result};

/// The passphrase an SRT connection encrypts with: both ends derive the AES key that wraps the
/// stream's keys from it, so a caller without it can neither publish nor play.
///
/// SRT takes 10 to 79 bytes. Its [`Debug`](fmt::Debug) output hides the text.
#[derive(Clone, PartialEq, Eq)]
pub struct Passphrase(options::Passphrase);

impl Passphrase {
	/// The shortest passphrase SRT takes, in bytes.
	pub const MIN: usize = 10;
	/// The longest passphrase SRT takes, in bytes.
	pub const MAX: usize = 79;

	/// The key settings for a connection whose caller advertised `key_size`.
	///
	/// srt-protocol panics when the size a listener keys with differs from the one the caller
	/// advertised, so the caller's is the only size used. A caller advertising none (libsrt
	/// without `pbkeylen`) wraps AES-128 keys, which is what `Unspecified` unwraps.
	pub(crate) fn key_settings(&self, key_size: KeySize) -> KeySettings {
		KeySettings {
			key_size,
			passphrase: self.0.clone(),
		}
	}

	/// The passphrase in srt-protocol's form, for a caller's socket options.
	pub(crate) fn options(&self) -> options::Passphrase {
		self.0.clone()
	}
}

impl TryFrom<String> for Passphrase {
	type Error = Error;

	fn try_from(text: String) -> Result<Self> {
		let len = text.len();
		if !(Self::MIN..=Self::MAX).contains(&len) {
			return Err(Error::InvalidPassphrase(len));
		}
		// srt-protocol checks the same bounds, so it can't refuse what passed above.
		text.try_into().map(Self).map_err(|_| Error::InvalidPassphrase(len))
	}
}

impl FromStr for Passphrase {
	type Err = Error;

	fn from_str(text: &str) -> Result<Self> {
		text.to_string().try_into()
	}
}

impl fmt::Debug for Passphrase {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("Passphrase(..)")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn srt_bounds_the_length() {
		for len in [Passphrase::MIN, Passphrase::MAX] {
			assert!("x".repeat(len).parse::<Passphrase>().is_ok(), "{len} bytes");
		}
		for len in [0, Passphrase::MIN - 1, Passphrase::MAX + 1] {
			assert!(
				matches!("x".repeat(len).parse::<Passphrase>(), Err(Error::InvalidPassphrase(n)) if n == len),
				"{len} bytes"
			);
		}
	}

	#[test]
	fn debug_hides_the_text() {
		let passphrase: Passphrase = "correct horse battery".parse().unwrap();
		assert_eq!(format!("{passphrase:?}"), "Passphrase(..)");
	}
}
