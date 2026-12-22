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

#[test]
fn maps_from_bcp47() {
	for (tag, t, b) in [
		(Some("en"), "eng", "eng"),
		(Some("es"), "spa", "spa"),
		(Some("es-419"), "spa", "spa"),
		(Some("EN-gb"), "eng", "eng"),
		(Some("fr-CA"), "fra", "fre"),
		(Some("zh-Hant-TW"), "zho", "chi"),
		// Three letters pass through, in the form each container takes.
		(Some("ger"), "deu", "ger"),
		(Some("yue"), "yue", "yue"),
		(Some("eng"), "eng", "eng"),
		(None, "und", "und"),
		(Some(""), "und", "und"),
		(Some("und"), "und", "und"),
		(Some("UND"), "und", "und"),
		// No language, or none with a code.
		(Some("x-private"), "und", "und"),
		(Some("qq"), "und", "und"),
		(Some("english"), "und", "und"),
		(Some("e1g"), "und", "und"),
		(Some("日"), "und", "und"),
		(Some("é"), "und", "und"),
	] {
		assert_eq!(terminology(tag), t, "{tag:?}");
		assert_eq!(bibliographic(tag), b, "{tag:?}");
	}
}

/// Every language with an ISO 639-1 code comes back as itself from either form.
#[test]
fn two_letter_codes_round_trip() {
	let mut count = 0;
	for (first, second) in (b'a'..=b'z').flat_map(|a| (b'a'..=b'z').map(move |b| (a, b))) {
		let tag = String::from_utf8(vec![first, second]).unwrap();
		if isolang::Language::from_639_1(&tag).is_none() {
			continue;
		}
		assert_eq!(iso639(terminology(Some(&tag)).as_bytes()).as_ref(), Some(&tag));
		assert_eq!(iso639(bibliographic(Some(&tag)).as_bytes()).as_ref(), Some(&tag));
		count += 1;
	}
	assert!(count > 180, "{count}");
}
