//! Just-in-time live transcription for hang broadcasts.
//!
//! [`run`] consumes a source broadcast and fills a derivative broadcast: a catalog listing a
//! transcript text rendition (format `transcript`, role `caption`, labeled as generated) beside
//! references back to the source's renditions, and the transcript track itself. Nothing is
//! transcribed until someone asks:
//!
//! - Subscribing at the live edge streams the source audio to the backend and publishes each
//!   utterance as it is heard, until the last such subscriber leaves.
//! - Fetching a past span, or a time start into one, transcribes that span from a few seconds of
//!   preceding audio, publishing the utterances it holds, or reporting the silence it falls in.
//!
//! Known limitation: a time start on a transcript that has never held a group waits until a live
//! subscriber publishes the first utterance, because moq-net doesn't yet ask the fill handler
//! about a time no held group places (<https://github.com/moq-dev/moq/issues/10888>).
//!
//! The transcript is one group per utterance, keyed by where the speech starts, holding one frame
//! per recognition result: interim results revise a segment, and its final result ends it (see the
//! format's [transcript section](https://github.com/moq-dev/moq/blob/main/drafts/draft-lcurley-moq-hang.md#transcript)).
//! Times are on the source broadcast's clock, so a transcript lines up with what it transcribes.
//!
//! The backend is Deepgram's Nova-3 multilingual model, configured with the caller's API key
//! ([`deepgram::Config`]). Its per-word language detection sets each final segment's `lang`, and
//! the rendition's catalog language once the finals agree.

#![warn(missing_docs)]

pub mod deepgram;

mod audio;
mod backend;
mod catalog;
mod config;
mod error;
mod recognize;
mod serve;
mod store;
mod timeline;

use moq_mux::catalog::Stream as _;

pub use config::{Config, Sessions};
pub use error::Error;

/// Transcribe `source` into `output` until the source broadcast ends.
///
/// A shorthand for [`Transcriber::new`] followed by [`Transcriber::run`].
pub async fn run(
	source: moq_net::broadcast::Consumer,
	output: moq_net::broadcast::Producer,
	config: Config,
) -> Result<(), Error> {
	Transcriber::new(source, output, config)?.run().await
}

/// A transcriber, split from the future that drives it.
///
/// Reads the source catalog, publishes the derivative catalog, and serves the transcript track
/// just in time. Where `output` is announced, and how its path relates to the source, is the
/// caller's business.
///
/// Dropping this handle or its run future cancels its catalog but leaves `output` open: whoever
/// holds it decides when it ends. [`run`](Self::run) closes `output` itself once the source ends.
pub struct Transcriber {
	source: moq_net::broadcast::Consumer,
	output: moq_net::broadcast::Producer,
	derived: catalog::Derived,
	// Consumers asking for the transcript before (or after) it exists queue here.
	dynamic: moq_net::broadcast::Requests,
	ctx: serve::Context,
	sources: tokio::sync::watch::Sender<Option<audio::Source>>,
	lang: tokio::sync::watch::Receiver<Option<String>>,
}

impl Transcriber {
	/// Register the catalog track and the on-demand transcript handler on `output`.
	///
	/// Synchronous, and everything a consumer can race is in place by the time it returns, so
	/// announce `output` after this rather than before. Fails with [`Error::MissingKey`] without
	/// a Deepgram API key.
	pub fn new(
		source: moq_net::broadcast::Consumer,
		output: moq_net::broadcast::Producer,
		config: Config,
	) -> Result<Self, Error> {
		let backend = backend::Backend::Deepgram(deepgram::Backend::new(config.deepgram.clone())?);
		Self::with_backend(source, output, config, backend)
	}

	fn with_backend(
		source: moq_net::broadcast::Consumer,
		mut output: moq_net::broadcast::Producer,
		config: Config,
		backend: backend::Backend,
	) -> Result<Self, Error> {
		let derived = catalog::Derived::new(&mut output, config.source.clone())?;
		let dynamic = output.requests();
		let (sources, source_rx) = tokio::sync::watch::channel(None);
		let (lang_tx, lang) = tokio::sync::watch::channel(None);
		let ctx = serve::Context {
			source: source_rx,
			backend,
			sessions: config.sessions,
			lead_in: config.lead_in,
			// Twice the media max age hang publishers declare: kept at least as long as the source
			// holds the audio beneath a group, and as the track's cache holds the group.
			store: store::Store::new(hang::container::MAX_AGE * 2),
			lang: lang_tx,
			runs: Default::default(),
		};
		Ok(Self {
			source,
			output,
			derived,
			dynamic,
			ctx,
			sources,
			lang,
		})
	}

	/// Serve the transcript until the source broadcast ends.
	///
	/// Once the source ends, a live session drains what it heard and finishes the transcript
	/// track before the derivative closes.
	pub async fn run(self) -> Result<(), Error> {
		let Self {
			source,
			output,
			mut derived,
			mut dynamic,
			ctx,
			sources,
			mut lang,
		} = self;

		let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(source.track(hang::Catalog::DEFAULT_NAME)?);
		let mut snapshot: Option<moq_json::Timed<moq_mux::catalog::hang::Catalog>> = None;
		let mut transcript = catalog::Transcript::default();
		let mut tasks = tokio::task::JoinSet::new();
		// Whether the source ended, which the transcript waits out, rather than this side failing.
		let mut drain = true;

		loop {
			tokio::select! {
				request = dynamic.requested_track() => {
					// Err means the broadcast closed; nothing left to serve.
					let Ok(request) = request else {
						drain = false;
						break;
					};
					match request.name() == catalog::TRACK {
						true => { tasks.spawn(serve::serve(ctx.clone(), request)); }
						false => request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound)),
					}
				},
				update = catalogs.next() => match update {
					Ok(Some(next)) => {
						let chosen = tokio::select! {
							// A rendition its publisher won't serve leaves nothing to transcribe, until
							// the next catalog.
							chosen = choose(&source, &next.value) => chosen.unwrap_or_else(|err| {
								tracing::warn!(%err, "source audio unavailable");
								None
							}),
							() = source.closed() => break,
						};
						sources.send_if_modified(|current| {
							let changed = current.as_ref().map(|source| (&source.track, &source.config))
								!= chosen.as_ref().map(|source| (&source.track, &source.config));
							if changed {
								*current = chosen;
							}
							changed
						});
						transcript.audio = sources.borrow().is_some();
						derived.publish(&next.value, &transcript, next.at)?;
						snapshot = Some(next);
					}
					// The source is ending: so does the derivative.
					Ok(None) => break,
					// The catalog track died, which says nothing of the source media: wind down.
					Err(err) => {
						tracing::debug!(%err, "source catalog ended");
						drain = false;
						break;
					}
				},
				changed = lang.changed() => {
					if changed.is_err() {
						break;
					}
					transcript.lang = lang.borrow_and_update().clone();
					if let Some(snapshot) = &snapshot {
						derived.publish(&snapshot.value, &transcript, snapshot.at)?;
					}
				},
				// A closed source may keep its catalog track open, so the catalog alone may never end.
				() = source.closed() => break,
				Some(result) = tasks.join_next() => match result {
					Ok(Ok(())) => {}
					Ok(Err(err)) => tracing::warn!(%err, "transcript failed"),
					Err(err) => tracing::warn!(%err, "transcript panicked"),
				}
			}
		}

		// Dropping the sender tells each transcript the source ended: a live session reads the
		// source audio to its end and drains, then the track finishes.
		drop(sources);
		match drain {
			true => {
				while let Some(result) = tasks.join_next().await {
					match result {
						Ok(Ok(())) => {}
						Ok(Err(err)) => tracing::warn!(%err, "transcript failed"),
						Err(err) => tracing::warn!(%err, "transcript panicked"),
					}
				}
			}
			false => tasks.shutdown().await,
		}
		derived.finish()?;
		output.close();
		Ok(())
	}
}

/// The source rendition to transcribe in `catalog`, with its track's timescale, or `None` when
/// none decodes.
async fn choose(
	broadcast: &moq_net::broadcast::Consumer,
	catalog: &moq_mux::catalog::hang::Catalog,
) -> Result<Option<audio::Source>, Error> {
	let Some((track, config)) = audio::choose(&catalog.audio) else {
		return Ok(None);
	};
	let reference = hang::catalog::Reference::track(&config, &track).to_string();
	let info = broadcast.track(&reference)?.info().await?;
	Ok(Some(audio::Source {
		broadcast: broadcast.clone(),
		track: reference,
		config,
		scale: info.timescale.unwrap_or(hang::container::TIMESCALE),
	}))
}

#[cfg(test)]
mod tests;
