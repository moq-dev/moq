//! Helpers shared by the `passthrough` tests here and the private ones in `src/container/ts/passthrough_test.rs`.

use bytes::Bytes;
use moq_mux::container::ts::passthrough::Passthrough;
use moq_mux::container::ts::{Ext, PassthroughTrack};
use std::time::Duration;

/// A delay budget no test timeline comes close to, so the reader sees every group.
pub(crate) const RECORDING_MAX_DELAY: Duration = Duration::from_secs(30);

/// One object as a subscriber reads it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Object {
	pub(crate) group: u64,
	pub(crate) micros: u64,
	pub(crate) payload: Bytes,
}

pub(crate) struct Imported {
	pub(crate) catalog: ::hang::catalog::Catalog<Ext>,
	pub(crate) objects: Vec<Object>,
	/// The runs between consecutive groups that the publisher did not declare skipped, where a
	/// reader can't tell that no group lies.
	pub(crate) holes: Vec<std::ops::Range<u64>>,
}

impl Imported {
	/// Every object's packets, concatenated in order.
	pub(crate) fn bytes(&self) -> Vec<u8> {
		let mut bytes = Vec::new();
		for object in &self.objects {
			bytes.extend_from_slice(&object.payload);
		}
		bytes
	}

	pub(crate) fn section(&self) -> &PassthroughTrack {
		self.catalog
			.ext
			.mpegts
			.passthrough
			.as_ref()
			.expect("a passthrough track")
	}

	/// Each group's objects.
	pub(crate) fn groups(&self) -> Vec<Vec<&Object>> {
		let mut groups: Vec<Vec<&Object>> = Vec::new();
		for object in &self.objects {
			match groups.last_mut() {
				Some(group) if group[0].group == object.group => group.push(object),
				_ => groups.push(vec![object]),
			}
		}
		groups
	}
}

/// A catalog carrying the `mpegts` section a passthrough lists its track in.
pub(crate) fn config() -> moq_mux::catalog::Config<Ext> {
	moq_mux::catalog::Config::default().with_catalog(::hang::catalog::Catalog::<Ext>::default())
}

/// Import `data` in chunks of `chunk` bytes and read back every object.
pub(crate) async fn import(data: &[u8], chunk: usize, pcr_pid: Option<u16>) -> moq_mux::Result<Imported> {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config())?;
	import_onto(broadcast, catalog, data, chunk, pcr_pid).await
}

/// [`import`] onto an existing `catalog` of `broadcast`.
pub(crate) async fn import_onto(
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer<Ext>,
	data: &[u8],
	chunk: usize,
	pcr_pid: Option<u16>,
) -> moq_mux::Result<Imported> {
	let consumer = broadcast.consume();
	let mut passthrough = Passthrough::new(broadcast.clone(), catalog.reserve())?;
	if let Some(pid) = pcr_pid {
		passthrough = passthrough.with_pcr_pid(pid);
	}
	let name = passthrough.track().to_string();
	for chunk in data.chunks(chunk) {
		passthrough.decode(chunk)?;
	}
	let _finished = passthrough.finish()?;

	let mut track = consumer
		.track(&name)?
		.subscribe(
			moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: None,
					max: Some(RECORDING_MAX_DELAY),
				},
			)]),
		)
		.await?
		.ordered();
	let mut objects = Vec::new();
	let mut starts = Vec::new();
	while let Some(mut group) = kio::clock::timeout(Duration::from_secs(1), track.next_group())
		.await
		.expect("the track stalled")?
	{
		starts.push(group.start);
		while let Some(frame) = group.read_frame().await? {
			assert!(!frame.payload.is_empty());
			assert_eq!(frame.payload.len() % 188, 0);
			objects.push(Object {
				group: group.start,
				micros: frame.timestamp.as_micros().unwrap() as u64,
				payload: frame.payload,
			});
		}
	}
	starts.sort_unstable();
	let holes = starts
		.windows(2)
		.map(|pair| pair[0] + 1..pair[1])
		.filter(|run| !track.is_skipped(run.clone()))
		.collect();
	Ok(Imported {
		catalog: catalog.snapshot(),
		objects,
		holes,
	})
}

/// What a packet's header and adaptation field say.
#[derive(Debug, Default)]
pub(crate) struct Header {
	pub(crate) pid: u16,
	pub(crate) pcr: Option<u64>,
	pub(crate) random_access: bool,
	pub(crate) discontinuity: bool,
}

pub(crate) fn header(pkt: &[u8]) -> Header {
	let pid = u16::from_be_bytes([pkt[1] & 0x1f, pkt[2]]);
	let mut header = Header {
		pid,
		..Default::default()
	};
	if pkt[3] & 0x20 != 0 && pkt[4] > 0 {
		let flags = pkt[5];
		header.discontinuity = flags & 0x80 != 0;
		header.random_access = flags & 0x40 != 0;
		if flags & 0x10 != 0 && pkt[4] >= 7 {
			let base = (u64::from(pkt[6]) << 25)
				| (u64::from(pkt[7]) << 17)
				| (u64::from(pkt[8]) << 9)
				| (u64::from(pkt[9]) << 1)
				| (u64::from(pkt[10]) >> 7);
			header.pcr = Some(base * 300 + ((u64::from(pkt[10] & 1) << 8) | u64::from(pkt[11])));
		}
	}
	header
}

/// Where in `data` the packet starting the first object sits, checking every packet from there on
/// arrived verbatim.
pub(crate) fn assert_suffix(data: &[u8], imported: &Imported) -> usize {
	let bytes = imported.bytes();
	assert!(!bytes.is_empty(), "nothing was published");
	assert_eq!(bytes.len() % 188, 0, "objects are whole packets");
	let start = data.len() - bytes.len();
	assert_eq!(start % 188, 0, "the first object starts on the packet grid");
	assert!(
		data[start..] == bytes[..],
		"the output is the input from the first group on"
	);
	start
}
