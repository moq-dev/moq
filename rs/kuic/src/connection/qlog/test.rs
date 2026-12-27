use std::io;

use super::*;

/// Accept the trace header, then fail every event.
#[derive(Default)]
struct FullDisk {
	header_written: bool,
}

impl io::Write for FullDisk {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		if self.header_written {
			return Err(io::ErrorKind::StorageFull.into());
		}
		self.header_written = buf.ends_with(b"\n");
		Ok(buf.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

#[test]
#[tracing_test::traced_test]
fn throttles_qlog_failures_across_stream_clones() {
	let config = crate::transport::qlog::Config {
		writer: Some(Box::<FullDisk>::default()),
		..Default::default()
	};
	let now = config.start_time;
	let sink = QlogSink::from(Some(config.into_stream().expect("trace header fits")));
	let other = sink.clone();
	for pn in 0..500 {
		sink.emit_packet_sent(pn, 1200, SpaceId::Data, now, ConnectionId::new(&[1]));
		other.emit_packet_received(pn, SpaceId::Data, now, ConnectionId::new(&[2]));
	}
	let minute = Duration::from_secs(60);
	let next = now.saturating_add(minute);
	let cid = ConnectionId::new(&[2]);
	other.emit_packet_received(500, SpaceId::Data, next.saturating_sub(Duration::from_nanos(1)), cid);
	sink.emit_packet_sent(501, 1200, SpaceId::Data, next, cid);
	other.emit_packet_received(502, SpaceId::Data, next.saturating_add(minute), cid);
	logs_assert(|lines| {
		let warnings: Vec<_> = lines
			.iter()
			.filter(|line| line.contains("could not emit qlog event"))
			.collect();
		assert_eq!(warnings.len(), 3);
		assert!(warnings[0].contains(&format!("errors=1 suppressed=0 cid={}", ConnectionId::new(&[1]))));
		assert!(warnings[1].contains(&format!("errors=1002 suppressed=1000 cid={cid}")));
		assert!(warnings[2].contains("errors=1003 suppressed=0"));
		Ok(())
	});
}
