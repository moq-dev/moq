//! A byte limit that can be turned off.

use std::fmt;
use std::str::FromStr;

/// A byte limit written as bytes (`8GiB`, `512MB`, `1073741824`), a percentage of the
/// memory this process can use (`10%`, honoring the tightest cgroup memory limit when set), or `none`
/// to turn it off.
///
/// Zero means zero bytes, never no bound. A TOML file may also write bytes as an integer.
#[derive(Clone, Copy, Debug, PartialEq, serde_with::SerializeDisplay)]
pub struct Size(Option<Amount>);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Amount {
	Bytes(u64),
	/// Within `[0, 100]`.
	Percent(f64),
}

impl Size {
	/// No limit, written `none`.
	pub const NONE: Self = Self(None);

	/// The limit in bytes, reading memory for a percentage, or `None` for no limit.
	pub fn resolve(&self) -> anyhow::Result<Option<u64>> {
		Ok(match self.0 {
			None => None,
			Some(Amount::Bytes(bytes)) => Some(bytes),
			Some(Amount::Percent(percent)) => Some((crate::cache::total_memory()? as f64 * percent / 100.0) as u64),
		})
	}

	/// [`Self::resolve`], refusing a limit that comes to zero bytes for `key`, a bound where
	/// zero is never useful: write `none` instead.
	pub(crate) fn resolve_nonzero(&self, key: &str) -> anyhow::Result<Option<u64>> {
		let bytes = self.resolve()?;
		anyhow::ensure!(
			bytes != Some(0),
			"{key} = {self} is refused: write \"none\" for no bound, or a size above zero"
		);
		Ok(bytes)
	}
}

impl From<u64> for Size {
	fn from(bytes: u64) -> Self {
		Self(Some(Amount::Bytes(bytes)))
	}
}

impl From<Option<u64>> for Size {
	fn from(bytes: Option<u64>) -> Self {
		Self(bytes.map(Amount::Bytes))
	}
}

impl FromStr for Size {
	type Err = anyhow::Error;

	fn from_str(value: &str) -> Result<Self, Self::Err> {
		let fail = |reason: String| {
			anyhow::anyhow!(
				"invalid size {value:?}: {reason}; write bytes (\"8GiB\"), a percentage (\"10%\"), or \"none\""
			)
		};
		let trimmed = value.trim();
		if trimmed == "none" {
			return Ok(Self::NONE);
		}
		if let Some(percent) = trimmed.strip_suffix('%') {
			let percent: f64 = percent.trim().parse().map_err(|err| fail(format!("{err}")))?;
			if !(0.0..=100.0).contains(&percent) {
				return Err(fail(format!("a percentage must be within [0, 100], got {percent}")));
			}
			return Ok(Self(Some(Amount::Percent(percent))));
		}
		let size: bytesize::ByteSize = trimmed.parse().map_err(fail)?;
		Ok(size.as_u64().into())
	}
}

impl fmt::Display for Size {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self.0 {
			None => f.write_str("none"),
			Some(Amount::Bytes(bytes)) => write!(f, "{bytes}"),
			Some(Amount::Percent(percent)) => write!(f, "{percent}%"),
		}
	}
}

impl<'de> serde::Deserialize<'de> for Size {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		struct Visitor;

		impl serde::de::Visitor<'_> for Visitor {
			type Value = Size;

			fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
				f.write_str("bytes, a percentage of memory, or \"none\"")
			}

			fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Size, E> {
				value.parse().map_err(E::custom)
			}

			fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Size, E> {
				Ok(value.into())
			}

			fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Size, E> {
				u64::try_from(value)
					.map(Size::from)
					.map_err(|_| E::custom(format!("a size cannot be negative, got {value}")))
			}
		}

		deserializer.deserialize_any(Visitor)
	}
}

#[cfg(test)]
mod test;
