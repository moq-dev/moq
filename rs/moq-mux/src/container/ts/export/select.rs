//! Select elementary streams on the catalog, before creating any subscriptions.

use std::collections::HashSet;

use hang::catalog::Reference;

use super::{Catalog, TELETEXT_DESCRIPTOR, catalog, dvb_dolby, psi};

/// An elementary stream kind recognized by the TS exporter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrackKind {
	/// Video renditions and whole PES packets with a recognized video stream type.
	Video,
	/// Audio renditions, LATM AAC and DVB Dolby audio.
	Audio,
	/// SCTE-35 splice information sections.
	Scte35,
	/// DVB teletext.
	Teletext,
}

/// One alternative accepted by [`Export::with_tracks`](super::Export::with_tracks).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrackFilter {
	/// Every automatically selectable elementary stream of this kind.
	Kind(TrackKind),
	/// Match the primary audio language or any ISO 639, teletext or DVB subtitle descriptor.
	/// Codes compare case-insensitively, without translating between two and three letters.
	Language {
		/// Restrict the match to this kind, or search every elementary stream.
		kind: Option<TrackKind>,
		/// The language code, for example `eng`.
		code: String,
	},
	/// The source PID recorded in [`mpegts.tracks`](catalog::Mpegts::tracks).
	Pid(u16),
	/// The exact catalog rendition or undecoded track name.
	Name(String),
}

impl TrackFilter {
	fn matches(&self, name: &str, kind: Option<TrackKind>, lang: Option<&str>, entry: Option<&catalog::Track>) -> bool {
		match self {
			Self::Kind(want) => kind == Some(*want),
			Self::Name(want) => name == want,
			Self::Pid(want) => entry.is_some_and(|entry| entry.pid == *want),
			Self::Language { kind: want, code } => {
				want.is_none_or(|want| kind == Some(want))
					&& (lang.is_some_and(|tag| {
						let primary = tag.split_once('-').map_or(tag, |(primary, _)| primary);
						primary.eq_ignore_ascii_case(code)
					}) || entry.is_some_and(|entry| entry.descriptors.iter().any(|d| language(d, code))))
			}
		}
	}
}

fn language(descriptor: &catalog::Descriptor, code: &str) -> bool {
	// ISO 13818-1 ISO_639_language_descriptor and EN 300 468 teletext/subtitling descriptors
	// all repeat fixed-width records whose first three bytes are the language.
	let width = match descriptor.tag {
		0x0a => 4,
		TELETEXT_DESCRIPTOR => 5,
		0x59 => 8,
		_ => return false,
	};
	descriptor
		.data
		.chunks_exact(width)
		.any(|record| record[..3].eq_ignore_ascii_case(code.as_bytes()))
}

fn undecoded(entry: &catalog::Track) -> Option<TrackKind> {
	if entry.verbatim.as_ref().is_some_and(|v| v.stream_type == 0x86) {
		return Some(TrackKind::Scte35);
	}
	match entry.pes_packet.as_ref()?.stream_type {
		stream_type if psi::is_video_stream_type(stream_type) => Some(TrackKind::Video),
		0x11 => Some(TrackKind::Audio),
		0x06 if dvb_dolby(&entry.descriptors) => Some(TrackKind::Audio),
		0x06 if entry.descriptors.iter().any(|d| d.tag == TELETEXT_DESCRIPTOR) => Some(TrackKind::Teletext),
		_ => None,
	}
}

/// Return the streams that are still offered but no longer wanted. A publisher retiring
/// a stream is different: its last frames can arrive after this snapshot.
pub(super) fn retain<E: catalog::Catalog>(
	filters: &[TrackFilter],
	catalog: &mut Catalog<E>,
	mpegts: &mut catalog::Mpegts,
) -> HashSet<String> {
	let mut excluded = HashSet::new();
	if filters.is_empty() && catalog.audio.renditions.values().all(|config| config.autoselect) {
		return excluded;
	}
	let mut keep = |name: &str, kind, lang: Option<&str>, entry: Option<&catalog::Track>, automatic: bool| {
		let matched = (filters.is_empty() && automatic)
			|| filters.iter().any(|filter| {
				(automatic || !matches!(filter, TrackFilter::Kind(_))) && filter.matches(name, kind, lang, entry)
			});
		if !matched {
			excluded.insert(name.to_owned());
		}
		matched
	};
	catalog.video.renditions.retain(|name, config| {
		keep(
			name,
			Some(TrackKind::Video),
			None,
			mpegts.tracks.get(config.track(name)),
			true,
		)
	});
	catalog.audio.renditions.retain(|name, config| {
		keep(
			name,
			Some(TrackKind::Audio),
			config.lang.as_deref(),
			mpegts.tracks.get(config.track(name)),
			config.autoselect,
		)
	});
	let decoded: HashSet<&str> = (catalog.video.renditions.iter().map(|(name, config)| config.track(name)))
		.chain(catalog.audio.renditions.iter().map(|(name, config)| config.track(name)))
		.collect();
	mpegts.tracks.retain(|name, entry| {
		if entry.verbatim.is_some() || entry.pes_packet.is_some() {
			keep(name, undecoded(entry), None, Some(entry), true)
		} else {
			decoded.contains(name.as_str())
		}
	});
	excluded
}

#[cfg(test)]
mod test;
