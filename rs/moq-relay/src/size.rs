//! A byte limit that can be turned off.

use std::fmt;
use std::str::FromStr;

/// A byte limit written as bytes (`8GiB`, `512MB`, `1073741824`), a percentage of the
/// memory this process can use (`10%`, honoring the cgroup limit when set), or `none`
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

	/// Whether this is an explicit zero.
	pub(crate) fn is_zero(&self) -> bool {
		match self.0 {
			None => false,
			Some(Amount::Bytes(bytes)) => bytes == 0,
			Some(Amount::Percent(percent)) => percent == 0.0,
		}
	}

	/// Refuse a zero for `key`, a bound where zero bytes is never useful: write `none` instead.
	pub(crate) fn nonzero(&self, key: &str) -> anyhow::Result<()> {
		anyhow::ensure!(
			!self.is_zero(),
			"{key} = 0 is refused: write \"none\" for no bound, or a size above zero"
		);
		Ok(())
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
mod tests {
	use super::*;

	#[test]
	fn parses_none_zero_bytes_and_percent() {
		assert_eq!("none".parse::<Size>().unwrap(), Size::NONE);
		assert_eq!("0".parse::<Size>().unwrap(), Size::from(0));
		assert!("0".parse::<Size>().unwrap().is_zero());
		assert!("0%".parse::<Size>().unwrap().is_zero());
		assert!("0GiB".parse::<Size>().unwrap().is_zero());
		assert!(!Size::NONE.is_zero());
		assert_eq!("8GiB".parse::<Size>().unwrap(), Size::from(8 << 30));
		assert_eq!("512MB".parse::<Size>().unwrap(), Size::from(512_000_000));
		assert_eq!("1073741824".parse::<Size>().unwrap(), Size::from(1 << 30));
		assert_eq!("none".parse::<Size>().unwrap().resolve().unwrap(), None);
		assert_eq!(Size::from(7).resolve().unwrap(), Some(7));
	}

	#[test]
	fn percent_resolves_against_memory() {
		assert_eq!("0%".parse::<Size>().unwrap().resolve().unwrap(), Some(0));
		let half = "50%".parse::<Size>().unwrap().resolve().unwrap().unwrap();
		let full = "100%".parse::<Size>().unwrap().resolve().unwrap().unwrap();
		assert!(half > 0);
		// Integer truncation makes 2*half at most `full`, never more.
		assert!(half <= full && full <= 2 * (half + 1));
	}

	#[test]
	fn rejects_garbage() {
		for value in ["lots", "-1%", "150%", "NaN%", "never", "-5", ""] {
			assert!(value.parse::<Size>().is_err(), "{value:?}");
		}
	}

	#[test]
	fn zero_is_refused_where_it_meant_none() {
		let err = Size::from(0).nonzero("cache.headroom").unwrap_err().to_string();
		assert!(err.contains("cache.headroom") && err.contains("\"none\""), "{err}");
		assert!(Size::NONE.nonzero("cache.headroom").is_ok());
		assert!(Size::from(1).nonzero("cache.headroom").is_ok());
	}

	/// What a config file holds reads back as the same size, and an integer reads as bytes.
	#[test]
	fn round_trips_through_toml() {
		#[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
		struct File {
			size: Size,
		}
		for size in [Size::NONE, Size::from(0), Size::from(1500), "12.5%".parse().unwrap()] {
			let file = File { size };
			let text = toml::to_string(&file).unwrap();
			assert_eq!(toml::from_str::<File>(&text).unwrap(), file, "{text}");
		}
		assert_eq!(
			toml::from_str::<File>("size = 268435456").unwrap(),
			File {
				size: Size::from(256 << 20)
			}
		);
		assert!(toml::from_str::<File>("size = -1").is_err());
	}
}
