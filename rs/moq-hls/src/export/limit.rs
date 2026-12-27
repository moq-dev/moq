//! What one served broadcast may cost, in one place.
//!
//! hang limits a single catalog. All the includes of a broadcast share one [`Cost`] besides, and
//! every playlist's text has a cap.

use moq_mux::catalog::hang::Catalog;

/// The most renditions one catalog lists, which hang enforces.
pub(super) const RENDITIONS: usize = 256;
/// Twice the most JSON one catalog takes, which hang enforces: a [`Cost`] counts the catalog as
/// written again, which can take a little more.
const BYTES: usize = 2 * 1024 * 1024;
/// How many full catalogs the includes of one broadcast may cost together.
///
/// So 16 includes may each be as large as any catalog, and each of the 256 a catalog may name still
/// has room for a ladder of 16 renditions.
const CATALOGS: usize = 16;

/// The longest multivariant playlist or manifest, in bytes. The entries that don't fit are left out.
///
/// A full catalog's names are listed once within 4 MiB even percent-encoded, which leaves as much
/// for the query on each entry.
pub const MASTER: usize = 8 * 1024 * 1024;
/// The longest media playlist, in bytes. A longer one is refused, since a player can't tell that
/// segments are missing.
///
/// It leaves each segment of the longest recording one playlist lists 512 bytes, query included.
pub const MEDIA: usize = 64 * 1024 * 1024;
/// The longest query a playlist repeats, in bytes: the length of a URI every HTTP server should
/// support (RFC 9110 4.1).
#[cfg(feature = "server")]
pub const QUERY: usize = 8000;

/// What an include makes a server hold and list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Cost {
	/// Video and audio renditions.
	pub renditions: usize,
	/// The catalog's JSON.
	pub bytes: usize,
}

impl Cost {
	/// The most each of `includes` may cost.
	///
	/// It depends on the root catalog alone, so every server lists the same includes, and none takes
	/// another's share. Includes of one broadcast count each, since each is listed. One whose catalog
	/// ended under a larger share is listed only within its share now.
	pub fn share(includes: usize) -> Self {
		let includes = includes.max(1);
		Self {
			renditions: RENDITIONS.min(CATALOGS * RENDITIONS / includes),
			bytes: BYTES.min(CATALOGS * BYTES / includes),
		}
	}

	/// What listing `catalog` costs.
	pub fn new(catalog: &Catalog) -> Self {
		let mut json = Count(0);
		Self {
			renditions: catalog.video.renditions.len() + catalog.audio.renditions.len(),
			// One that can't be written has no size to admit it by.
			bytes: serde_json::to_writer(&mut json, catalog).map_or(usize::MAX, |()| json.0),
		}
	}

	pub fn fits(self, share: Self) -> bool {
		self.renditions <= share.renditions && self.bytes <= share.bytes
	}
}

/// Counts what is written to it.
struct Count(usize);

impl std::io::Write for Count {
	fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
		self.0 += bytes.len();
		Ok(bytes.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

/// The room left for a playlist's entries.
pub(crate) struct Room {
	left: usize,
	/// How many entries didn't fit.
	refused: usize,
}

impl Room {
	pub fn new(bytes: usize) -> Self {
		Self {
			left: bytes,
			refused: 0,
		}
	}

	/// Take room for an entry of `bytes`, or count it as refused. A shorter one may still fit after.
	pub fn take(&mut self, bytes: usize) -> bool {
		let left = self.left.checked_sub(bytes);
		match left {
			Some(left) => self.left = left,
			None => self.refused += 1,
		}
		left.is_some()
	}

	/// Whether `least` bytes fit, or else count an entry that long as refused before it is built.
	pub fn holds(&mut self, least: usize) -> bool {
		let holds = least <= self.left;
		self.refused += usize::from(!holds);
		holds
	}

	/// Log the entries that didn't fit, if any.
	pub fn warn(&self, playlist: &'static str) {
		if self.refused > 0 {
			tracing::warn!(
				playlist,
				left_out = self.refused,
				"playlist is too long; leaving entries out"
			);
		}
	}
}

#[cfg(test)]
mod test;
