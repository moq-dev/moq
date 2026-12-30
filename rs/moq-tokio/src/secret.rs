//! A 32-byte secret an operator configures as a file, such as `cluster.lan.secret`
//! or `listen.reset.secret`.

use std::fmt;
use std::path::{Path, PathBuf};

/// A secret file could not be read or decoded.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The file does not hold exactly 64 hexadecimal characters.
	#[error("secret file {0} must hold exactly 64 hexadecimal characters (`openssl rand -hex 32`)")]
	Invalid(PathBuf),

	/// The file could not be read.
	#[error("failed to read secret file {0}")]
	Read(PathBuf, #[source] std::io::Error),

	/// The key itself was given where its file belongs. The error never repeats it.
	#[error(
		"the secret must be the path of a file holding it, not the key itself (`openssl rand -hex 32 > secret.key`)"
	)]
	Inline,
}

/// A random 32-byte secret.
///
/// Anyone watching what it keys can brute-force a weak one offline, so generate
/// it (`openssl rand -hex 32`) rather than choosing one. `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret([u8; 32]);

impl Secret {
	/// Read a secret from a file holding 64 hexadecimal characters, optionally
	/// followed by one newline, as `openssl rand -hex 32` writes it.
	pub fn read(path: impl AsRef<Path>) -> Result<Self, Error> {
		let path = path.as_ref();
		let contents = std::fs::read(path).map_err(|err| match is_key(path) {
			true => Error::Inline,
			false => Error::Read(path.to_path_buf(), err),
		})?;
		let hex = contents.strip_suffix(b"\n").unwrap_or(&contents);
		let mut secret = [0; 32];
		hex::decode_to_slice(hex, &mut secret).map_err(|_| match is_key(path) {
			true => Error::Inline,
			false => Error::Invalid(path.to_path_buf()),
		})?;
		Ok(Self(secret))
	}

	/// The secret for one `label`ed role, which reveals neither this one nor another role's.
	#[cfg(any(feature = "_relay", test))]
	pub(crate) fn derive(&self, provider: &crate::crypto::Provider, label: &str) -> Result<Self, crate::tls::Error> {
		let sha = crate::crypto::sha(provider)?;
		let mut secret = [0; 32];
		sha.extract(&self.0)
			.expand_slice(&[b"moq-tokio secret role ", label.as_bytes()], &mut secret)
			.expect("32 bytes fit HKDF-SHA256");
		Ok(Self(secret))
	}

	/// The secret's 32 bytes.
	pub fn as_bytes(&self) -> &[u8; 32] {
		&self.0
	}
}

/// Whether `path` spells a key, so an error never prints it into a log.
/// A trailing newline counts: a key read from a file into an environment variable has one.
fn is_key(path: &Path) -> bool {
	let mut key = [0; 32];
	path.to_str()
		.is_some_and(|path| hex::decode_to_slice(path.trim_end(), &mut key).is_ok())
}

/// A secret file's path for `Debug`, which prints a key given where its file belongs
/// as `[redacted]`. `moq-relay` traces the whole resolved config, so a
/// derived `Debug` over the path would write the key into the log.
pub(crate) struct Redacted<'a>(pub(crate) &'a Path);

impl fmt::Debug for Redacted<'_> {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match is_key(self.0) {
			true => formatter.write_str("[redacted]"),
			false => self.0.fmt(formatter),
		}
	}
}

impl From<[u8; 32]> for Secret {
	fn from(secret: [u8; 32]) -> Self {
		Self(secret)
	}
}

impl fmt::Debug for Secret {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str("Secret([redacted])")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

	#[test]
	fn debug_never_prints_the_bytes() {
		let secret = Secret::from([0xab; 32]);
		assert_eq!(format!("{secret:?}"), "Secret([redacted])");
	}

	/// The file `openssl rand -hex 32 > secret.key` writes decodes with or
	/// without its newline, and anything else is refused.
	#[test]
	fn read_requires_exactly_64_hex_characters() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("secret.key");

		for valid in [format!("{KEY}\n"), KEY.to_string()] {
			std::fs::write(&path, valid).unwrap();
			let secret = Secret::read(&path).unwrap();
			assert_eq!(secret.as_bytes()[31], 0x1f);
		}

		// Empty, short, raw bytes, non-hex, and a byte too few or too many.
		let invalid: [&[u8]; 6] = [b"", b"\n", &[0x5a; 32], &[b'x'; 64], &[b'0'; 62], &[b'0'; 66]];
		for contents in invalid {
			std::fs::write(&path, contents).unwrap();
			assert!(matches!(Secret::read(&path), Err(Error::Invalid(_))), "{contents:?}");
		}
		for contents in [format!("{KEY}\n\n"), format!(" {KEY}"), format!("{KEY}\r\n")] {
			std::fs::write(&path, &contents).unwrap();
			assert!(matches!(Secret::read(&path), Err(Error::Invalid(_))), "{contents:?}");
		}

		assert!(matches!(
			Secret::read(dir.path().join("missing.key")),
			Err(Error::Read(..))
		));
	}

	/// A key given where its file belongs is refused without echoing it, as an
	/// upgrade from the inline form would otherwise print it into the log.
	#[test]
	fn an_inline_key_is_refused_without_echoing_it() {
		let err = Secret::read(KEY).unwrap_err();
		assert!(matches!(err, Error::Inline), "{err:?}");
		assert!(!err.to_string().contains(KEY) && !format!("{err:?}").contains(KEY));

		// With the trailing newline a file's contents carry.
		let with_newline = format!("{KEY}\n");
		let err = Secret::read(&with_newline).unwrap_err();
		assert!(matches!(err, Error::Inline), "{err:?}");
	}

	/// A config's `Debug` never prints an inline key, nor hides a real path.
	#[test]
	fn debug_redacts_an_inline_key_only() {
		assert_eq!(format!("{:?}", Redacted(Path::new(KEY))), "[redacted]");
		assert_eq!(format!("{:?}", Redacted(Path::new("secret.key"))), "\"secret.key\"");
	}

	/// The secret a role derives, computed outside this crate: changing it would leave
	/// connections open across an upgrade unanswered.
	#[test]
	fn derive_produces_a_fixed_secret_for_a_role() {
		let secret = Secret::from([0x5a; 32]);
		let derived = secret.derive(&crate::crypto::provider(), "cluster").unwrap();
		assert_eq!(
			hex::encode(derived.as_bytes()),
			"1ce7c3a5a04c7b48a716f8f450d08f8b754aa448972fb37ef08a640f0ca5e76e"
		);
	}
}
