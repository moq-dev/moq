//! When a playlist is loaded again.

use super::*;
use tokio::net::TcpStream;

/// How long a stuck wait on the real sockets may take, in host time.
const WATCHDOG: Duration = Duration::from_secs(10);

/// A live playlist with nothing new is loaded half a target duration after its last load
/// began, however long the origin took to answer (RFC 8216 6.3.4).
#[tokio::test]
async fn a_slow_origin_does_not_stretch_the_reload_interval() {
	const RELOADS: usize = 4;
	const TARGET: Duration = Duration::from_secs(2);
	const ANSWER: Duration = Duration::from_millis(900);
	// The least the clock moves to tell an early reload from one on time.
	const TICK: Duration = Duration::from_millis(1);

	// Real sockets, so only the test moves the clock: paused time would skip to the request
	// timeout whenever one was slow.
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let url = Url::parse(&format!("http://{address}/media.m3u8")).unwrap();

	let origin = async {
		// Gaps need no fetch of their own.
		let body = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-GAP\n#EXTINF:2.0,\n0.m4s\n";
		let response = http_response("200 OK", &[], body.as_bytes());
		let answer = async |delay: Duration| {
			let (mut stream, _) = listener.accept().await.unwrap();
			assert_ne!(stream.read(&mut [0; 4096]).await.unwrap(), 0, "no request");
			clock.advance(delay).unwrap();
			stream.write_all(&response).await.unwrap();
			// The client hangs up once it has the whole playlist.
			stream.read_to_end(&mut Vec::new()).await.unwrap();
		};

		// The first step reads the playlist twice, to tell a master from a media one, and takes
		// in the gap, so it waits a whole target duration.
		answer(Duration::ZERO).await;
		answer(Duration::ZERO).await;
		clock.advance(TARGET).unwrap();
		for _ in 0..RELOADS {
			answer(ANSWER).await;
			// Let the import take the playlist and arm its reload, then reach any early one.
			tokio::task::yield_now().await;
			clock.advance(TARGET / 2 - ANSWER - TICK).unwrap();
			tokio::task::yield_now().await;
			// Connections queue in order, so a reload already begun is accepted before this one.
			let probe = TcpStream::connect(address).await.unwrap();
			let (_, first) = listener.accept().await.unwrap();
			assert_eq!(first, probe.local_addr().unwrap(), "reloaded early");
			clock.advance(TICK).unwrap();
		}
		// The last reload is due.
		listener.accept().await.unwrap();
	};

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = CatalogProducer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut import = Import::new(broadcast, catalog, Config::new(url)).unwrap();
	#[expect(
		clippy::disallowed_methods,
		reason = "the watchdog runs on tokio's host timer, beside the installed manual clock"
	)]
	let watchdog = tokio::time::timeout(WATCHDOG, origin);
	tokio::select! {
		// The import first, so each yield above lets it run.
		biased;
		ended = import.run() => panic!("the import ended early: {ended:?}"),
		served = watchdog => served.expect("a due reload never came"),
	}
}
