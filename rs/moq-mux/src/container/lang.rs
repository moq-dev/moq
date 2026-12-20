//! ISO 639-2 language codes, as fMP4 `mdhd` and the TS `ISO_639_language_descriptor` carry them,
//! published as the BCP-47 tags `navigator.languages` matches.

/// The ISO 639-2/B codes whose /T form differs. ISO 639-3, all `isolang` knows, uses the /T form.
const BIBLIOGRAPHIC: [(&str, &str); 20] = [
	("alb", "sqi"),
	("arm", "hye"),
	("baq", "eus"),
	("bur", "mya"),
	("chi", "zho"),
	("cze", "ces"),
	("dut", "nld"),
	("fre", "fra"),
	("geo", "kat"),
	("ger", "deu"),
	("gre", "ell"),
	("ice", "isl"),
	("mac", "mkd"),
	("mao", "mri"),
	("may", "msa"),
	("per", "fas"),
	("rum", "ron"),
	("slo", "slk"),
	("tib", "bod"),
	("wel", "cym"),
];

/// The BCP-47 tag for an ISO 639-2 `code`: its ISO 639-1 code where one exists, else its
/// three-letter terminology code. `None` for `und` or anything but three ASCII letters.
pub(crate) fn iso639(code: &[u8]) -> Option<String> {
	let code: [u8; 3] = code.try_into().ok()?;
	if !code.iter().all(u8::is_ascii_alphabetic) {
		return None;
	}
	let code = std::str::from_utf8(&code.to_ascii_lowercase()).ok()?.to_owned();
	let code = match BIBLIOGRAPHIC.iter().find(|(b, _)| *b == code) {
		Some((_, t)) => (*t).to_owned(),
		None if code == "und" => return None,
		None => code,
	};
	match isolang::Language::from_639_3(&code).and_then(|lang| lang.to_639_1()) {
		Some(short) => Some(short.to_owned()),
		None => Some(code),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn maps_to_bcp47() {
		for (code, tag) in [
			(&b"eng"[..], Some("en")),
			(b"ENG", Some("en")),
			(b"fra", Some("fr")),
			(b"fre", Some("fr")),
			(b"ger", Some("de")),
			(b"chi", Some("zh")),
			(b"tib", Some("bo")),
			// No ISO 639-1 code: the three letters stand, in /T form.
			(b"yue", Some("yue")),
			(b"haw", Some("haw")),
			(b"zxx", Some("zxx")),
			(b"und", None),
			(b"UND", None),
			// mdhd's packed zero, and other non-codes.
			(b"```", None),
			(b"en", None),
			(b"engl", None),
			(b"e\0g", None),
		] {
			assert_eq!(iso639(code).as_deref(), tag, "{}", String::from_utf8_lossy(code));
		}
	}

	/// Every alias names a /T code that `isolang` knows, so none publishes untranslated, and no
	/// /B code survives as a tag.
	#[test]
	fn bibliographic_aliases_resolve() {
		for (b, t) in BIBLIOGRAPHIC {
			assert!(
				isolang::Language::from_639_3(b).is_none(),
				"{b} is not an ISO 639-3 code"
			);
			let lang = isolang::Language::from_639_3(t).expect(t);
			assert_eq!(iso639(b.as_bytes()), lang.to_639_1().map(str::to_owned), "{b}");
		}
	}
}
