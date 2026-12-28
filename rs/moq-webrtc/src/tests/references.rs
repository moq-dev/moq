//! A WHEP router that serves one broadcast while its catalog references another.
#![cfg(feature = "server")]

use super::*;
use crate::server::whep;
use str0m::media::Direction;

/// The broadcast `live/low`, whose catalog lists the track of a [`Source`] in `../source`.
fn publish_low(
	origin: &moq_net::origin::Producer,
	source: &Source,
) -> (moq_net::origin::Route, moq_mux::catalog::Producer) {
	let mut audio = source.catalog.snapshot().audio.renditions.clone();
	for config in audio.values_mut() {
		config.broadcast = Some(moq_net::path::Relative::new("../source").unwrap());
	}
	let route = origin.route("live/low", Default::default()).unwrap();
	let mut catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	catalog
		.mutate(|catalog| catalog.audio.renditions = audio, None)
		.unwrap();
	(route, catalog)
}

fn scoped(origin: &moq_net::origin::Producer, prefix: &str) -> moq_net::origin::Consumer {
	let scope = moq_net::Prefixes::from(prefix.parse::<moq_net::Prefix>().unwrap());
	origin.consume().scope("", &scope).unwrap()
}

/// Serve `live/low` alone, resolving its references through `references`.
async fn serve_low(origin: &moq_net::origin::Producer, references: moq_net::origin::Consumer) -> String {
	let mut config = whep::Config::new(scoped(origin, "live/low"));
	config.references = Some(references);
	format!("http://{}", serve(bind().await.whep_router(config)).await)
}

#[tokio::test]
async fn a_reference_plays_from_a_broadcast_not_served() {
	let (origin, mut source) = live();
	let _low = publish_low(&origin, &source);
	let served = serve_low(&origin, origin.consume()).await;
	let mut viewer = RawView::new(format!("{served}/live/low").parse().unwrap()).await;
	source.play(OPUS_PACKET, &mut viewer).await;

	// The referenced broadcast is not itself served.
	let url: url::Url = format!("{served}/source").parse().unwrap();
	let offer = crate::peer::absent(Direction::RecvOnly);
	let refused = Client::new(Default::default())
		.unwrap()
		.exchange(&url, offer, None)
		.await;
	assert!(matches!(refused, Err(crate::Error::HttpStatus(404))), "{refused:?}");
}

#[tokio::test]
#[tracing_test::traced_test]
async fn a_reference_beyond_the_grant_logs_its_path() {
	let (origin, source) = live();
	let _low = publish_low(&origin, &source);
	let served = serve_low(&origin, scoped(&origin, "live")).await;
	let _viewer = RawView::new(format!("{served}/live/low").parse().unwrap()).await;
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
}

/// A viewer plays the catalog's own rendition when the better one is beyond the grant, or is
/// referenced from a broadcast nothing announces.
#[tokio::test]
async fn an_unreachable_reference_falls_back() {
	for announced in [true, false] {
		let (origin, source) = live();
		let (route, mut catalog) = publish_low(&origin, &source);
		let better = |catalog: &mut moq_mux::catalog::hang::Catalog| {
			let (track, mut config) = catalog.audio.renditions.pop_first().unwrap();
			config.track = Some(track);
			config.bitrate = Some(1_000_000);
			catalog.audio.renditions.insert("better".into(), config);
		};
		catalog.mutate(better, None).unwrap();
		let mut own = Source::on(route, catalog);
		assert_eq!(own.catalog.snapshot().audio.renditions.len(), 2);
		own.push(NEW_PACKET);
		let references = match announced {
			true => scoped(&origin, "live"),
			false => origin.consume(),
		};
		let _source = announced.then_some(source);
		let served = serve_low(&origin, references).await;
		let mut viewer = RawView::new(format!("{served}/live/low").parse().unwrap()).await;
		own.play(NEW_PACKET, &mut viewer).await;
	}
}

#[tokio::test]
async fn references_need_the_subscribers_root() {
	let origin = moq_tokio::origin::spawn();
	let everything = moq_net::Prefixes::from("".parse::<moq_net::Prefix>().unwrap());
	let subscriber = origin.consume().scope("live", &everything).unwrap();
	let references = origin.consume();
	let offer = crate::peer::absent(Direction::RecvOnly).to_sdp_string();
	let mut request = whep::Request::new(&subscriber, moq_net::Path::from_static("low"), &offer);
	request.references = Some(&references);
	assert!(matches!(
		whep::accept(&bind().await, request).await,
		Err(crate::Error::ReferenceRoot)
	));
}
