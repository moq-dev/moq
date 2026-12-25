use super::*;

#[test]
fn parses_none_zero_bytes_and_percent() {
	assert_eq!("none".parse::<Size>().unwrap(), Size::NONE);
	assert_eq!("0".parse::<Size>().unwrap(), Size::from(0));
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
	// The whole is what this process can use: installed memory, or a tighter cgroup limit.
	assert_eq!(full, crate::cache::total_memory().unwrap());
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
	let err = Size::from(0).resolve_nonzero("cache.headroom").unwrap_err().to_string();
	assert!(err.contains("cache.headroom") && err.contains("\"none\""), "{err}");
	for zero in ["0", "0%", "0GiB", "0.0000000000001%"] {
		let size: Size = zero.parse().unwrap();
		assert!(size.resolve_nonzero("cache.headroom").is_err(), "{zero}");
	}
	assert_eq!(Size::NONE.resolve_nonzero("cache.headroom").unwrap(), None);
	assert_eq!(Size::from(1).resolve_nonzero("cache.headroom").unwrap(), Some(1));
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
