//! A WHEP router that serves one broadcast while its catalog references another.
#![cfg(feature = "server")]

use super::*;
use crate::server::whep;

/// The Opus broadcast `source`, and `live/low`, whose catalog lists its track in `../source`.
async fn publish(origin: &moq_net::origin::Producer) -> (Opus, moq_net::origin::Route, moq_mux::catalog::Producer) {
	let source = publish_opus(origin, moq_net::Identity::random());
	let mut catalogs =
		moq_mux::catalog::Consumer::<()>::new(&source.0.broadcast().consume(), moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
	let mut audio = catalogs.next().await.unwrap().unwrap().value.audio.renditions;
	for config in audio.values_mut() {
		config.broadcast = Some(moq_net::path::Relative::new("../source").unwrap());
	}
	let route = origin.route("live/low", Default::default()).unwrap();
	let mut catalog =
		moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), moq_mux::catalog::Config::default()).unwrap();
	catalog
		.mutate(|catalog| catalog.audio.renditions = audio, None)
		.unwrap();
	(source, route, catalog)
}

fn scoped(origin: &moq_net::origin::Producer, prefix: &str) -> moq_net::origin::Consumer {
	let scope = moq_net::Prefixes::from(prefix.parse::<moq_net::Prefix>().unwrap());
	origin.consume().scope("", &scope).unwrap()
}

/// A viewer's offer of one audio line.
fn offer() -> str0m::change::SdpOffer {
	use str0m::media::{Direction, MediaKind};

	let mut rtc = crate::session::rtc_config().build(kio::clock::now().into_std());
	let mut api = rtc.sdp_api();
	api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
	api.apply().unwrap().0
}

/// Serve `live/low` alone, resolving its references through `references`.
async fn serve_low(
	origin: &moq_net::origin::Producer,
	references: moq_net::origin::Consumer,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
	let server = Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap();
	let mut config = whep::Config::new(scoped(origin, "live/low"));
	config.references = Some(references);
	serve(server.whep_router(config)).await
}

#[tokio::test]
async fn a_reference_plays_from_a_broadcast_not_served() {
	kio::clock::host_time(); // real sockets
	let origin = moq_tokio::origin::spawn();
	let ((_route, mut opus, _catalog), _low, _low_catalog) = publish(&origin).await;
	let mut live = Live::new(&mut *opus);
	live.push(OPUS_PACKET);
	let (address, http) = serve_low(&origin, origin.consume()).await;

	let url = format!("http://{address}/live/low").parse().unwrap();
	let (viewer, mut played) = raw_view(url).await;
	assert_eq!(live.play(OPUS_PACKET, &mut played).await, OPUS_PACKET);

	// The referenced broadcast is not itself served.
	let url: url::Url = format!("http://{address}/source").parse().unwrap();
	let refused = Client::new().unwrap().exchange(&url, offer()).await;
	assert!(matches!(refused, Err(crate::Error::HttpStatus(404))), "{refused:?}");
	viewer.abort();
	http.abort();
}

#[tokio::test]
#[tracing_test::traced_test]
async fn a_reference_beyond_the_grant_logs_its_path() {
	kio::clock::host_time(); // real sockets
	let origin = moq_tokio::origin::spawn();
	let ((_route, mut opus, _catalog), _low, _low_catalog) = publish(&origin).await;
	push(&mut *opus, 20_000, OPUS_PACKET);
	let (address, http) = serve_low(&origin, scoped(&origin, "live")).await;

	let url = format!("http://{address}/live/low").parse().unwrap();
	let (viewer, _played) = raw_view(url).await;
	kio::clock::timeout(TIMEOUT, async {
		while !logs_contain("cannot follow rendition") {
			kio::clock::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the refusal was never logged");
	logs_assert(|lines| {
		let line = lines
			.iter()
			.find(|line| line.contains("cannot follow rendition"))
			.unwrap();
		match line.contains("WARN") && line.contains("path=source") {
			true => Ok(()),
			false => Err(line.to_string()),
		}
	});
	viewer.abort();
	http.abort();
}

/// A viewer plays the catalog's own rendition when the better one is beyond the grant, or is
/// referenced from a broadcast nothing announces.
#[tokio::test]
async fn an_unreachable_reference_falls_back() {
	kio::clock::host_time(); // real sockets
	for announced in [true, false] {
		let origin = moq_tokio::origin::spawn();
		let (source, low, mut catalog) = publish(&origin).await;
		let better = |catalog: &mut moq_mux::catalog::hang::Catalog| {
			let (track, mut config) = catalog.audio.renditions.pop_first().unwrap();
			config.track = Some(track);
			config.bitrate = Some(1_000_000);
			catalog.audio.renditions.insert("better".into(), config);
		};
		catalog.mutate(better, None).unwrap();
		let mut own = crate::codec::opus::Bridge::new(low.broadcast().clone(), catalog.clone(), 48_000, 2).unwrap();
		assert_eq!(catalog.snapshot().audio.renditions.len(), 2);
		let mut live = Live::new(&mut own);
		live.push(NEW_PACKET);
		let references = match announced {
			true => scoped(&origin, "live"),
			false => origin.consume(),
		};
		let _source = match announced {
			true => Some(source),
			false => {
				kill(source);
				None
			}
		};
		let (address, http) = serve_low(&origin, references).await;

		let url = format!("http://{address}/live/low").parse().unwrap();
		let (viewer, mut played) = raw_view(url).await;
		assert_eq!(live.play(NEW_PACKET, &mut played).await, NEW_PACKET);
		viewer.abort();
		http.abort();
	}
}

#[tokio::test]
async fn references_need_the_subscribers_root() {
	let origin = moq_tokio::origin::spawn();
	let server = Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap();
	let everything = moq_net::Prefixes::from("".parse::<moq_net::Prefix>().unwrap());
	let subscriber = origin.consume().scope("live", &everything).unwrap();
	let references = origin.consume();
	let offer = offer().to_sdp_string();
	let mut request = whep::Request::new(&subscriber, moq_net::Path::from_static("low"), &offer);
	request.references = Some(&references);
	assert!(matches!(
		whep::accept(&server, request).await,
		Err(crate::Error::ReferenceRoot)
	));
}
