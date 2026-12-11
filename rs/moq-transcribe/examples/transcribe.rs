// Consume a hang broadcast from a relay and publish a just-in-time transcript next to it.
//
// Publish something with audio first (e.g. `moq import capture` from moq-cli), then:
//
//     DEEPGRAM_API_KEY=... cargo run -p moq-transcribe --example transcribe -- \
//         --url http://localhost:4443/anon --source my-broadcast
//
// The derivative appears at `<source>/transcribe.hang`: its catalog references the source
// renditions and adds the transcript, which is only transcribed while watched or fetched.

use anyhow::Context;

#[derive(usage_rs::Cli)]
#[usage(bin = "transcribe", unknown_flags = "error", args_override_self = false)]
struct Args {
	/// The relay URL, including any auth path prefix.
	#[usage(long, default = "http://localhost:4443/anon")]
	url: url::Url,

	/// The source broadcast path within the origin.
	#[usage(long)]
	source: String,

	/// The derivative broadcast path. Defaults to `<source>/transcribe.hang`.
	#[usage(long)]
	output: Option<String>,

	/// A language expected in the audio, as a BCP-47 tag; repeat for more.
	#[usage(long)]
	language: Vec<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	moq_tokio::Log::new(tracing::Level::INFO).init()?;
	let args = Args::parse();
	let key = std::env::var("DEEPGRAM_API_KEY").context("set DEEPGRAM_API_KEY")?;
	let source_path = moq_net::Path::try_from(args.source)?;
	let output_path = moq_net::Path::try_from(
		args.output
			.clone()
			.unwrap_or_else(|| format!("{source_path}/transcribe.hang")),
	)?;

	let publish = moq_tokio::origin::spawn();
	let remote = moq_tokio::origin::spawn();
	let client = moq_tokio::connect::Config::default().init(Default::default())?;
	let session = client
		.with_publisher(&publish)
		.with_subscriber(remote.clone())
		.connect(args.url.clone())
		.await
		.context("failed to connect")?;

	// Follow the source until it is announced, raced against the session ending.
	let mut following = remote.consume().follow(&source_path, None)?;
	let source = tokio::select! {
		resolved = following.available() => resolved.context("source broadcast unavailable")?.context("went offline before serving")?,
		closed = session.closed() => {
			closed.context("session failed before the source broadcast was announced")?;
			anyhow::bail!("session closed before the source broadcast was announced");
		}
	};

	let mut deepgram = moq_transcribe::deepgram::Config::new(key);
	deepgram.languages = args.language;
	let mut config = moq_transcribe::Config::new(deepgram);
	config.source = source_path.relative(&output_path).filter(|rel| !rel.is_empty());

	// Held until the transcriber ends: dropping the route withdraws the derivative.
	let output = publish
		.route(&output_path, moq_net::origin::RouteOptions::default())
		.context("failed to announce the derivative broadcast")?;
	tracing::info!(source = %source_path, output = %output_path, "transcribing");

	tokio::select! {
		res = moq_transcribe::run(source, output.broadcast().clone(), config) => Ok(res?),
		res = session.closed() => Ok(res?),
	}
}
