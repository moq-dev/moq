//! The passphrase an SRT connection encrypts with.

use std::fmt;
use std::str::FromStr;

use kodecs_srt::options::{self, KeySize as SrtKeySize, MediaDirection};
use kodecs_srt::settings::KeySettings;

use crate::{Error, Result};

/// The passphrase an SRT connection encrypts with: both ends derive the AES key that wraps the
/// stream's keys from it, so a caller without it can neither publish nor play.
///
/// SRT takes 10 to 79 bytes. Its [`Debug`](fmt::Debug) output hides the text.
#[derive(Clone)]
pub struct Passphrase(options::Passphrase);

/// The AES key length used for an encrypted SRT connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeySize {
	/// AES-128, the SRT default.
	#[default]
	Aes128,
	/// AES-192.
	Aes192,
	/// AES-256.
	Aes256,
}

/// Encryption settings for an SRT connection.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Encryption {
	/// The passphrase used to derive the AES key.
	pub passphrase: Passphrase,
	/// The AES key length a caller encrypts with, or the shortest a listener accepts from its
	/// callers, refusing the rest during the handshake. The default accepts every length.
	pub key_size: KeySize,
}

impl Encryption {
	/// Encrypt with the default AES-128 key length.
	pub fn new(passphrase: Passphrase) -> Self {
		Self {
			passphrase,
			key_size: KeySize::default(),
		}
	}
}

impl Passphrase {
	/// The shortest passphrase SRT takes, in bytes.
	pub const MIN: usize = 10;
	/// The longest passphrase SRT takes, in bytes.
	pub const MAX: usize = 79;
}

impl KeySize {
	pub(crate) fn as_str(self) -> &'static str {
		match self {
			Self::Aes128 => "aes-128",
			Self::Aes192 => "aes-192",
			Self::Aes256 => "aes-256",
		}
	}
}

impl Encryption {
	/// The key settings for an accepted connection carrying media `direction` from here, which
	/// refuse a caller whose keys are shorter than `key_size`.
	pub(crate) fn key_settings(&self, direction: MediaDirection) -> KeySettings {
		let (passphrase, key_size) = self.options();
		KeySettings {
			direction,
			key_size,
			passphrase,
		}
	}

	/// The passphrase and key size in kodecs-srt's form.
	pub(crate) fn options(&self) -> (options::Passphrase, SrtKeySize) {
		let key_size = match self.key_size {
			KeySize::Aes128 => SrtKeySize::AES128,
			KeySize::Aes192 => SrtKeySize::AES192,
			KeySize::Aes256 => SrtKeySize::AES256,
		};
		(self.passphrase.0.clone(), key_size)
	}
}

impl TryFrom<String> for Passphrase {
	type Error = Error;

	fn try_from(text: String) -> Result<Self> {
		let len = text.len();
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
