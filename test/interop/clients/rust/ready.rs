//! Wait for this publisher at the subscriber's relay, without requesting media.
use anyhow::{Context, ensure};
use moq_net::announce::Event;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
	let args: Vec<_> = std::env::args().collect();
	ensure!(args.len() == 4, "usage: interop-ready URL BROADCAST VERSION");
	let url: url::Url = args[1].parse()?;
	let path = moq_net::Prefix::try_from(args[2].as_str())?;
	let mut config = moq_tokio::connect::Config::default();
	config.version.push(args[3].parse().map_err(anyhow::Error::msg)?);
	config.websocket.enabled = Some(false);
	let client = config.init(Default::default())?.with_reconnect(false);
	let origin = moq_tokio::origin::spawn()
		.scope("", &moq_net::Prefixes::from(path))
		.context("invalid broadcast scope")?;
	let mut announced = origin.consume().announced();
	let session = client.clone().with_subscriber(origin).connect(url).await?;
	loop {
		tokio::select! {
			closed = session.closed() => anyhow::bail!("session closed before announcement: {closed:?}"),
			event = announced.next() => {
				if let Event::Present(route) = event.context("announcements ended")?
					&& route.prefix.as_str() == args[2]
				{
					break;
				}
			}
		}
	}
	session.close().await?;
	client.close().await;
	Ok(())
}
