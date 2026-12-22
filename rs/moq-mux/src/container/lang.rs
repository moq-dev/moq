//! ISO 639-2 language codes, as fMP4 `mdhd`, Matroska `Language`, and the TS
//! `ISO_639_language_descriptor` carry them, against the catalog's BCP-47 tags, which
//! `navigator.languages` matches.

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

/// The ISO 639-2 code that names no language.
pub(crate) const UNDETERMINED: &str = "und";

/// The ISO 639-2/T code, as `mdhd` states it, for the primary language of a BCP-47 `tag`: the
/// inverse of [`iso639`]. [`UNDETERMINED`] when there is no tag or its language has no such code.
pub(crate) fn terminology(tag: Option<&str>) -> String {
	let primary = tag.and_then(|tag| tag.split('-').next()).unwrap_or_default();
	// `iso639` settles case, the /B forms, and three-letter codes that have an ISO 639-1 one.
	let short = iso639(primary.as_bytes()).unwrap_or_else(|| primary.to_ascii_lowercase());
	match short.len() {
		2 => isolang::Language::from_639_1(&short).map_or(UNDETERMINED, |lang| lang.to_639_3()),
		3 if short.bytes().all(|c| c.is_ascii_lowercase()) => &short,
		_ => UNDETERMINED,
	}
	.to_owned()
}

/// [`terminology`] in the ISO 639-2/B form Matroska's `Language` takes (RFC 9559 section 12).
pub(crate) fn bibliographic(tag: Option<&str>) -> String {
	let code = terminology(tag);
	match BIBLIOGRAPHIC.iter().find(|(_, t)| *t == code) {
		Some((b, _)) => (*b).to_owned(),
		None => code,
	}
}

/// Whether `tag` splits into subtags of the length and alphabet BCP-47 allows.
pub(crate) fn well_formed(tag: &str) -> bool {
	tag.split('-')
		.all(|subtag| (1..=8).contains(&subtag.len()) && subtag.bytes().all(|c| c.is_ascii_alphanumeric()))
}

#[cfg(test)]
mod test;
