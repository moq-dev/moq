//! A container export ends where its publishers end the content: once the catalog and the
//! rendition's track finish, each exporter reads the track to its last frame and ends, in process
//! and across a session, with either catalog format, whether the track is on the catalog's own
//! broadcast or a sibling's. A broadcast going offline is no end: media written after it still
//! arrives. A publisher that leaves the track or the catalog unfinished aborts it, which still
//! fails the export.

use std::time::Duration;

use crate::catalog::CatalogFormat;
use crate::container::test_util::{Link, Moving, SPS, marked_frame, marks};
use crate::import::ContainerFormat;

const CONTAINERS: [ContainerFormat; 5] = [
	ContainerFormat::Flv,
	ContainerFormat::Mkv,
	ContainerFormat::Ts,
	ContainerFormat::Fmp4,
	ContainerFormat::Mp4,
];

/// Two GOPs, so the last frame trails a group that already closed.
const FRAMES: u64 = 45;

/// The mark [`marked_frame`] carries for frame `index`: nonzero, and distinct per frame.
fn mark(index: u64) -> u8 {
	u8::try_from(index + 1).unwrap()
}

/// How the publisher leaves once its input ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
	/// Finish the catalog and the media track.
	Finish,
	/// Finish the catalog but leave the media track unfinished.
	AbortMedia,
	/// Finish the media track but leave the catalog unfinished.
	AbortCatalog,
}

/// Where the export reads the broadcast.
#[derive(Clone, Copy, Debug)]
enum Path {
	Local,
	/// Through a moq-lite session into another origin, as through a relay.
	Remote,
}

/// Every exporter behind one read loop, collecting the bytes it writes.
enum Export {
	Flv(Box<crate::container::flv::Export<crate::catalog::Consumer>>),
	Mkv(Box<crate::container::mkv::Export<crate::catalog::Consumer>>),
	Ts(Box<crate::container::ts::Export<crate::catalog::Consumer>>),
	Fmp4(Box<crate::container::fmp4::Export<crate::catalog::Consumer>>),
	Mp4(Box<crate::container::mp4::Export<crate::catalog::Consumer>>),
}

impl Export {
	async fn new(container: ContainerFormat, catalog: CatalogFormat, source: crate::Source) -> Self {
		let catalog = source.catalog::<()>(catalog).await.expect("catalog consumer");
		match container {
			ContainerFormat::Flv => Self::Flv(Box::new(crate::container::flv::Export::new(source, catalog))),
			ContainerFormat::Mkv => Self::Mkv(Box::new(crate::container::mkv::Export::new(source, catalog))),
			ContainerFormat::Ts => Self::Ts(Box::new(
				crate::container::ts::Export::new(source, catalog)
					.with_delay(crate::container::export::Delay::Fixed(Duration::from_secs(10)))
					.unwrap(),
			)),
			ContainerFormat::Fmp4 => Self::Fmp4(Box::new(crate::container::fmp4::Export::new(source, catalog))),
			ContainerFormat::Mp4 => Self::Mp4(Box::new(crate::container::mp4::Export::new(source, catalog))),
		}
	}

	/// The next chunk's bytes, `None` once the export ends.
	fn poll_next(&mut self, waiter: &kio::Waiter) -> std::task::Poll<crate::Result<Option<Vec<u8>>>> {
		match self {
			Self::Flv(export) => export
				.poll_next(waiter)
				.map_ok(|chunk| chunk.map(|bytes| bytes.to_vec())),
			Self::Mkv(export) => export
				.poll_next(waiter)
				.map_ok(|chunk| chunk.map(|bytes| bytes.to_vec())),
			Self::Ts(export) => export
				.poll_next(waiter)
				.map_ok(|chunk| chunk.map(|frame| frame.payload.to_vec())),
			Self::Fmp4(export) => export
				.poll_next_chunk(waiter)
				.map_ok(|chunk| chunk.map(|chunk| chunk.data().to_vec())),
			Self::Mp4(export) => export
				.poll_next(waiter)
				.map_ok(|chunk| chunk.map(|bytes| bytes.to_vec())),
		}
	}

	/// Read what the export has ready, or how it ended if it already did.
	async fn settle(&mut self, written: &mut Vec<u8>) -> Option<crate::Result<()>> {
		while let Ok(next) =
			kio::clock::timeout(Duration::from_millis(10), kio::wait(|waiter| self.poll_next(waiter))).await
		{
			match next {
				Ok(Some(chunk)) => written.extend(chunk),
				Ok(None) => return Some(Ok(())),
				Err(err) => return Some(Err(err)),
			}
		}
		None
	}

	/// Read until the export ends or fails; a stall panics.
	async fn drain(&mut self, written: &mut Vec<u8>) -> crate::Result<()> {
		loop {
			let next = kio::clock::timeout(Duration::from_secs(60), kio::wait(|waiter| self.poll_next(waiter)))
				.await
				.expect("the export stalled instead of ending");
			match next? {
				Some(chunk) => written.extend(chunk),
				None => return Ok(()),
			}
		}
	}
}

/// Which broadcast serves the exported rendition's track.
#[derive(Clone, Copy, Debug)]
enum Rendition {
	/// The catalog's own broadcast, `live`.
	Own,
	/// A sibling broadcast the catalog references, `other`, published apart from the catalog.
	Sibling,
}

/// Publish [`FRAMES`] marked frames of one H.264 rendition, export them from `path`, and end the
/// publisher as `end`: the catalog ends and its broadcast goes offline halfway through the media,
/// which keeps flowing until its track ends too. Returns the export's result and the marks it
/// wrote.
async fn export(
	container: ContainerFormat,
	catalog: CatalogFormat,
	rendition: Rendition,
	path: Path,
	end: End,
) -> (crate::Result<()>, Vec<u8>) {
	let mut moving = Moving::new();
	if let Rendition::Sibling = rendition {
		moving.point("a", Some("./other"), SPS);
	}
	let Moving {
		catalog: mut publisher,
		a,
		b,
		other,
		origin,
		routes: [live, sibling],
	} = moving;
	let mut track = match rendition {
		Rendition::Own => {
			drop(other);
			a
		}
		Rendition::Sibling => {
			drop(a);
			other
		}
	};
	drop(b);
	// The export joins at the newest group: the rest arrives once it reads live.
	track.write(marked_frame(0, mark(0))).unwrap();

	let (source, link) = match path {
		Path::Local => (crate::source::resolved(&origin, "live").await, None),
		Path::Remote => {
			let relay = crate::container::test_util::origin();
			let link = Link::new(&origin, &relay).await;
			(crate::source::resolved(&relay, "live").await, Some(link))
		}
	};
	let mut export = Export::new(container, catalog, source).await;
	let mut written = Vec::new();
	assert!(export.settle(&mut written).await.is_none(), "the export ended early");
	let half = FRAMES / 2;
	for index in 1..half {
		track.write(marked_frame(index, mark(index))).unwrap();
	}

	// The catalog ends and its broadcast goes offline, which ends none of the media.
	match end {
		End::AbortCatalog => drop(publisher),
		End::Finish | End::AbortMedia => publisher.finish().unwrap(),
	}
	drop(live);
	// An aborted catalog may fail the export at once.
	let early = export.settle(&mut written).await;

	for index in half..FRAMES {
		track.write(marked_frame(index, mark(index))).unwrap();
	}
	match end {
		End::AbortMedia => drop(track),
		End::Finish | End::AbortCatalog => drop(track.finish().unwrap()),
	}
	drop(sibling);

	let result = match early {
		Some(result) => result,
		None => export.drain(&mut written).await,
	};
	drop(link);
	(result, marks(&written))
}

#[tokio::test(start_paused = true)]
async fn a_finished_broadcast_ends_every_export() {
	let all: Vec<u8> = (0..FRAMES).map(mark).collect();
	for rendition in [Rendition::Own, Rendition::Sibling] {
		for path in [Path::Local, Path::Remote] {
			for catalog in [CatalogFormat::Hang, CatalogFormat::Msf] {
				for container in CONTAINERS {
					let at = format!("{container:?} {catalog:?} {rendition:?} {path:?}");
					let (result, marks) = export(container, catalog, rendition, path, End::Finish).await;
					assert!(result.is_ok(), "{at}: {result:?}");
					assert_eq!(marks, all, "{at}: every frame, in order");
				}
			}
		}
	}
}

#[tokio::test(start_paused = true)]
async fn an_unfinished_track_fails_every_export() {
	for rendition in [Rendition::Own, Rendition::Sibling] {
		for path in [Path::Local, Path::Remote] {
			for catalog in [CatalogFormat::Hang, CatalogFormat::Msf] {
				for container in CONTAINERS {
					for end in [End::AbortMedia, End::AbortCatalog] {
						let (result, _) = export(container, catalog, rendition, path, end).await;
						assert!(
							result.is_err(),
							"{container:?} {catalog:?} {rendition:?} {path:?} {end:?}: an aborted track ended the export cleanly"
						);
					}
				}
			}
		}
	}
}
