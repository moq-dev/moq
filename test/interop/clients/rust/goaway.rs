//! A real Rust server redirects one JS subscriber between two WebSocket endpoints.

#![expect(
	deprecated,
	reason = "interop covers groups that end without a declared end, as released peers send them"
)]

use moq_net::frame::Frame;
use std::process::Stdio;

use anyhow::{Context, ensure};
use tokio::io::AsyncBufReadExt;

async fn endpoint(
	origin: &moq_net::origin::Producer,
	version: moq_net::Version,
) -> anyhow::Result<(moq_tokio::server::Listener, String)> {
	let socket = moq_tokio::websocket::Listener::bind("127.0.0.1:0".parse()?).await?;
	let url = format!("http://{}/", socket.local_addr()?);
	let mut config = moq_tokio::server::Config::default();
	config.listen.version.push(version);
	config.websocket = Some(socket);
	config.publisher = Some(origin.consume());
	Ok((config.init_streams()?.listen().await?, url))
}

fn write(track: &mut moq_net::track::Producer, sequence: u64) -> anyhow::Result<()> {
	// The track carries no timescale, so its groups count up from 0.
	let start = moq_net::Timestamp::unscaled(sequence);
	let group = track.append_group(Frame::new(start, vec![sequence as u8; 32]))?;
	group.finish()?;
	Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	let args: Vec<_> = std::env::args().collect();
	ensure!(args.len() == 3, "usage: interop-goaway VERSION node|bun");
	let version: moq_net::Version = args[1].parse().map_err(anyhow::Error::msg)?;
	let origin = moq_tokio::origin::spawn();
	let route = origin.route("handover", moq_net::origin::RouteOptions::default())?;
	let mut track = route
		.broadcast()
		.create_track("video", moq_net::track::Info::default())
		.context("the track already exists")?;
	let (mut first, first_url) = endpoint(&origin, version).await?;
	let (mut second, second_url) = endpoint(&origin, version).await?;
	let script = concat!(
		env!("CARGO_MANIFEST_DIR"),
		"/../../test/interop/clients/js-native/goaway.ts"
	);
	let mut child = tokio::process::Command::new(&args[2])
		.args([script, &first_url, &second_url, &args[1]])
		.stdout(Stdio::piped())
		.kill_on_drop(true)
		.spawn()?;
	let mut output = tokio::io::BufReader::new(child.stdout.take().context("child stdout")?).lines();
	let request = first.accept().await.context("first accept")?;
	let expected = format!("qmux-02.{}", version.alpn());
	ensure!(
		request.link().alpn.as_deref() == Some(&expected),
		"expected {expected}, negotiated {:?}",
		request.link().alpn
	);
	let session = request.ok().await?;
	ensure!(session.version() == version, "wrong first negotiated version");
	let mut demand = track.demand();
	while !demand.wanted_changed().await? {}
	write(&mut track, 0)?;
	// A JS acknowledgement, not a timer, determines when the first group was read.
	ensure!(
		output.next_line().await?.as_deref() == Some("first group"),
		"JS did not read first group"
	);
	session.goaway(moq_net::goaway::Goaway::redirect(&second_url))?;
	let replacement = second.accept().await.context("replacement accept")?.ok().await?;
	ensure!(replacement.version() == version, "wrong replacement negotiated version");
	// First exercise the replacement while the drained route still serves. A JS
	// acknowledgement of its namespace proves more than the SETUP handshake.
	write(&mut track, 1)?;
	ensure!(
		output.next_line().await?.as_deref() == Some("replacement ready"),
		"replacement route did not arrive"
	);
	// Only the replacement can deliver the next group after this transport is cut.
	session.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	let _ = session.closed().await;
	write(&mut track, 2)?;
	ensure!(
		output.next_line().await?.as_deref() == Some("goaway restarted"),
		"JS subscription did not restart"
	);
	ensure!(child.wait().await?.success(), "JS client failed");
	replacement.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	let _ = replacement.closed().await;
	eprintln!("goaway redirect restarted {version}");
	Ok(())
}
