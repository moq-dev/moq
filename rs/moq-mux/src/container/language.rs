//! The ISO 639-2 language codes fMP4's `mdhd` (terminology) and Matroska's `Language`
//! (bibliographic) take, from a catalog's BCP 47 tag.

/// ISO 639-1 codes with their ISO 639-2/T equivalent, sorted for a binary search.
#[rustfmt::skip]
const ALPHA2: &[(&str, &str)] = &[
	("aa", "aar"), ("ab", "abk"), ("ae", "ave"), ("af", "afr"), ("ak", "aka"), ("am", "amh"),
	("an", "arg"), ("ar", "ara"), ("as", "asm"), ("av", "ava"), ("ay", "aym"), ("az", "aze"),
	("ba", "bak"), ("be", "bel"), ("bg", "bul"), ("bi", "bis"), ("bm", "bam"), ("bn", "ben"),
	("bo", "bod"), ("br", "bre"), ("bs", "bos"), ("ca", "cat"), ("ce", "che"), ("ch", "cha"),
	("co", "cos"), ("cr", "cre"), ("cs", "ces"), ("cu", "chu"), ("cv", "chv"), ("cy", "cym"),
	("da", "dan"), ("de", "deu"), ("dv", "div"), ("dz", "dzo"), ("ee", "ewe"), ("el", "ell"),
	("en", "eng"), ("eo", "epo"), ("es", "spa"), ("et", "est"), ("eu", "eus"), ("fa", "fas"),
	("ff", "ful"), ("fi", "fin"), ("fj", "fij"), ("fo", "fao"), ("fr", "fra"), ("fy", "fry"),
	("ga", "gle"), ("gd", "gla"), ("gl", "glg"), ("gn", "grn"), ("gu", "guj"), ("gv", "glv"),
	("ha", "hau"), ("he", "heb"), ("hi", "hin"), ("ho", "hmo"), ("hr", "hrv"), ("ht", "hat"),
	("hu", "hun"), ("hy", "hye"), ("hz", "her"), ("ia", "ina"), ("id", "ind"), ("ie", "ile"),
	("ig", "ibo"), ("ii", "iii"), ("ik", "ipk"), ("io", "ido"), ("is", "isl"), ("it", "ita"),
	("iu", "iku"), ("ja", "jpn"), ("jv", "jav"), ("ka", "kat"), ("kg", "kon"), ("ki", "kik"),
	("kj", "kua"), ("kk", "kaz"), ("kl", "kal"), ("km", "khm"), ("kn", "kan"), ("ko", "kor"),
	("kr", "kau"), ("ks", "kas"), ("ku", "kur"), ("kv", "kom"), ("kw", "cor"), ("ky", "kir"),
	("la", "lat"), ("lb", "ltz"), ("lg", "lug"), ("li", "lim"), ("ln", "lin"), ("lo", "lao"),
	("lt", "lit"), ("lu", "lub"), ("lv", "lav"), ("mg", "mlg"), ("mh", "mah"), ("mi", "mri"),
	("mk", "mkd"), ("ml", "mal"), ("mn", "mon"), ("mr", "mar"), ("ms", "msa"), ("mt", "mlt"),
	("my", "mya"), ("na", "nau"), ("nb", "nob"), ("nd", "nde"), ("ne", "nep"), ("ng", "ndo"),
	("nl", "nld"), ("nn", "nno"), ("no", "nor"), ("nr", "nbl"), ("nv", "nav"), ("ny", "nya"),
	("oc", "oci"), ("oj", "oji"), ("om", "orm"), ("or", "ori"), ("os", "oss"), ("pa", "pan"),
	("pi", "pli"), ("pl", "pol"), ("ps", "pus"), ("pt", "por"), ("qu", "que"), ("rm", "roh"),
	("rn", "run"), ("ro", "ron"), ("ru", "rus"), ("rw", "kin"), ("sa", "san"), ("sc", "srd"),
	("sd", "snd"), ("se", "sme"), ("sg", "sag"), ("si", "sin"), ("sk", "slk"), ("sl", "slv"),
	("sm", "smo"), ("sn", "sna"), ("so", "som"), ("sq", "sqi"), ("sr", "srp"), ("ss", "ssw"),
	("st", "sot"), ("su", "sun"), ("sv", "swe"), ("sw", "swa"), ("ta", "tam"), ("te", "tel"),
	("tg", "tgk"), ("th", "tha"), ("ti", "tir"), ("tk", "tuk"), ("tl", "tgl"), ("tn", "tsn"),
	("to", "ton"), ("tr", "tur"), ("ts", "tso"), ("tt", "tat"), ("tw", "twi"), ("ty", "tah"),
	("ug", "uig"), ("uk", "ukr"), ("ur", "urd"), ("uz", "uzb"), ("ve", "ven"), ("vi", "vie"),
	("vo", "vol"), ("wa", "wln"), ("wo", "wol"), ("xh", "xho"), ("yi", "yid"), ("yo", "yor"),
	("za", "zha"), ("zh", "zho"), ("zu", "zul"),
];

/// The ISO 639-2/T code for a BCP 47 tag's primary language subtag, or `und`.
///
/// A two-letter subtag maps through ISO 639-1; a three-letter one already is a 639-2/T or 639-3
/// code. Region, script, and variant subtags have no place in either field and are dropped.
pub(crate) fn iso639(tag: Option<&str>) -> String {
	let primary = tag
		.and_then(|tag| tag.split(['-', '_']).next())
		.unwrap_or_default()
		.to_ascii_lowercase();
	if !primary.bytes().all(|byte| byte.is_ascii_lowercase()) {
		return "und".to_string();
	}
	match primary.len() {
		2 => ALPHA2
			.binary_search_by_key(&primary.as_str(), |(alpha2, _)| alpha2)
			.map_or("und", |index| ALPHA2[index].1)
			.to_string(),
		3 => primary,
		_ => "und".to_string(),
	}
}

/// ISO 639-2/T codes whose bibliographic (B) form differs, sorted for a binary search.
#[rustfmt::skip]
const BIBLIOGRAPHIC: &[(&str, &str)] = &[
	("bod", "tib"), ("ces", "cze"), ("cym", "wel"), ("deu", "ger"), ("ell", "gre"), ("eus", "baq"),
	("fas", "per"), ("fra", "fre"), ("hye", "arm"), ("isl", "ice"), ("kat", "geo"), ("mkd", "mac"),
	("mri", "mao"), ("msa", "may"), ("mya", "bur"), ("nld", "dut"), ("ron", "rum"), ("slk", "slo"),
	("sqi", "alb"), ("zho", "chi"),
];

/// The ISO 639-2/B code for a BCP 47 tag's primary language subtag, or `und`: [`iso639`] with
/// the bibliographic form where it differs, as Matroska's `Language` takes.
pub(crate) fn iso639_bibliographic(tag: Option<&str>) -> String {
	let code = iso639(tag);
	BIBLIOGRAPHIC
		.binary_search_by_key(&code.as_str(), |(terminology, _)| terminology)
		.map_or(code, |index| BIBLIOGRAPHIC[index].1.to_string())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn table_is_sorted() {
		assert!(ALPHA2.windows(2).all(|pair| pair[0].0 < pair[1].0));
		assert!(BIBLIOGRAPHIC.windows(2).all(|pair| pair[0].0 < pair[1].0));
	}

	#[test]
	fn matroska_takes_bibliographic_codes() {
		for (tag, code) in [
			(Some("fr-CA"), "fre"),
			(Some("de"), "ger"),
			(Some("zho"), "chi"),
			(Some("en"), "eng"),
			(None, "und"),
		] {
			assert_eq!(iso639_bibliographic(tag), code, "{tag:?}");
		}
	}

	#[test]
	fn bcp47_tags_map_to_iso639_2t() {
		for (tag, code) in [
			(Some("en"), "eng"),
			(Some("es-419"), "spa"),
			(Some("ZH-Hant-TW"), "zho"),
			(Some("de"), "deu"),
			(Some("yue"), "yue"),
			(Some("und"), "und"),
			(Some("x-private"), "und"),
			(Some("e1"), "und"),
			(Some(""), "und"),
			(None, "und"),
		] {
			assert_eq!(iso639(tag), code, "{tag:?}");
		}
	}
}
