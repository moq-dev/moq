//! The Deepgram backend: Nova-3 multilingual over its streaming `/v1/listen` API.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest, http};

use crate::Error;
use crate::backend::{Command, Event, Format, Heard, Word};

/// Deepgram's streaming endpoint.
const URL: &str = "wss://api.deepgram.com/v1/listen";

/// How long a pause in speech ends an utterance. Deepgram's minimum.
const UTTERANCE_END: Duration = Duration::from_millis(1000);

/// The largest message accepted from Deepgram. A result carries a few seconds of words, far below
/// this; the cap bounds what a broken or hostile peer can make the session buffer.
const MAX_MESSAGE: usize = 1 << 20;

/// How to reach Deepgram.
///
/// `#[non_exhaustive]`: build with [`Config::new`] and set fields.
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
	/// The API key, sent as `Authorization: Token <key>`.
	pub key: String,

	/// The languages expected in the audio, as BCP-47 tags, sent as Deepgram's language hints.
	/// They bias detection without restricting it. Empty sends none.
	pub languages: Vec<String>,

	/// The streaming endpoint, which a test or proxy may replace.
	pub url: url::Url,
}

impl Config {
	/// Reach Deepgram's hosted endpoint with `key`.
	pub fn new(key: impl Into<String>) -> Self {
		Self {
			key: key.into(),
			languages: Vec::new(),
			url: url::Url::parse(URL).expect("a valid URL"),
		}
	}
}

impl std::fmt::Debug for Config {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// The key is a credential: never logged.
		f.debug_struct("Config")
			.field("key", &"<redacted>")
			.field("languages", &self.languages)
			.field("url", &self.url.as_str())
			.finish()
	}
}

type Stream = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Opens Deepgram sessions.
#[derive(Clone, Debug)]
pub(crate) struct Backend {
	config: Config,
}

impl Backend {
	/// A backend for `config`, refusing an empty key.
	pub fn new(config: Config) -> Result<Self, Error> {
		if config.key.is_empty() {
			return Err(Error::MissingKey);
		}
		Ok(Self { config })
	}

	/// The streaming URL for audio in `format`.
	fn url(&self, format: &Format) -> url::Url {
		let mut url = self.config.url.clone();
		{
			let mut query = url.query_pairs_mut();
			query
				.append_pair("model", "nova-3")
				.append_pair("language", "multi")
				.append_pair("encoding", "linear16")
				.append_pair("sample_rate", &format.rate.to_string())
				.append_pair("channels", "1")
				.append_pair("punctuate", "true")
				.append_pair("interim_results", "true")
				.append_pair("vad_events", "true")
				.append_pair("utterance_end_ms", &UTTERANCE_END.as_millis().to_string())
				// Deepgram retains no audio past the request.
				.append_pair("mip_opt_out", "true");
			for language in &self.config.languages {
				query.append_pair("language_hint", language);
			}
		}
		url
	}

	/// Open a session for audio in `format`.
	pub async fn open(&self, format: &Format) -> Result<(Sender, Receiver), Error> {
		let mut request = self
			.url(format)
			.as_str()
			.into_client_request()
			.map_err(|err| Error::Backend(err.to_string()))?;
		let auth = http::HeaderValue::from_str(&format!("Token {}", self.config.key)).map_err(|_| Error::MissingKey)?;
		request.headers_mut().insert(http::header::AUTHORIZATION, auth);

		let mut config = tungstenite::protocol::WebSocketConfig::default();
		config.max_message_size = Some(MAX_MESSAGE);
		config.max_frame_size = Some(MAX_MESSAGE);
		let connector = match self.config.url.scheme() {
			"wss" => Some(tokio_tungstenite::Connector::Rustls(tls()?)),
			_ => None,
		};
		let (stream, _) = tokio_tungstenite::connect_async_tls_with_config(request, Some(config), true, connector)
			.await
			.map_err(|err| Error::Backend(err.to_string()))?;
		let (sink, stream) = stream.split();
		Ok((Sender { sink }, Receiver { stream }))
	}
}

/// The client TLS config: the platform's trust store under the shared crypto provider.
fn tls() -> Result<std::sync::Arc<rustls::ClientConfig>, Error> {
	use rustls_platform_verifier::BuilderVerifierExt;
	static TLS: std::sync::OnceLock<std::sync::Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
	if let Some(tls) = TLS.get() {
		return Ok(tls.clone());
	}
	let config = rustls::ClientConfig::builder_with_provider(moq_crypto::provider::provider())
		.with_safe_default_protocol_versions()
		.map_err(|err| Error::Backend(err.to_string()))?
		.with_platform_verifier()
		.map_err(|err| Error::Backend(err.to_string()))?
		.with_no_client_auth();
	Ok(TLS.get_or_init(|| std::sync::Arc::new(config)).clone())
}

/// The sending half of a Deepgram session.
pub(crate) struct Sender {
	sink: futures::stream::SplitSink<Stream, Message>,
}

impl Sender {
	pub async fn send(&mut self, command: Command) -> Result<(), Error> {
		let message = match command {
			Command::Audio(audio) => Message::Binary(audio),
			Command::KeepAlive => Message::text(r#"{"type":"KeepAlive"}"#),
			Command::Finalize => Message::text(r#"{"type":"Finalize"}"#),
			Command::Close => Message::text(r#"{"type":"CloseStream"}"#),
		};
		self.sink
			.send(message)
			.await
			.map_err(|err| Error::Backend(err.to_string()))
	}
}

/// The receiving half of a Deepgram session.
pub(crate) struct Receiver {
	stream: futures::stream::SplitStream<Stream>,
}

impl Receiver {
	pub async fn recv(&mut self) -> Result<Option<Event>, Error> {
		loop {
			let message = match self.stream.next().await {
				None => return Ok(None),
				Some(Ok(message)) => message,
				Some(Err(err)) => return Err(Error::Backend(err.to_string())),
			};
			match message {
				Message::Text(text) => {
					if let Some(event) = parse(text.as_str())? {
						return Ok(Some(event));
					}
				}
				Message::Close(frame) => {
					return match frame {
						Some(frame) if frame.code != tungstenite::protocol::frame::coding::CloseCode::Normal => {
							Err(Error::Backend(format!("closed: {} {}", frame.code, frame.reason)))
						}
						_ => Ok(None),
					};
				}
				Message::Ping(_) | Message::Pong(_) => {}
				Message::Binary(_) | Message::Frame(_) => {
					return Err(Error::Protocol("unexpected binary message".into()));
				}
			}
		}
	}
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Incoming {
	Results(Results),
	SpeechStarted {
		timestamp: f64,
	},
	UtteranceEnd {
		last_word_end: f64,
	},
	#[serde(other)]
	Other,
}

#[derive(Deserialize)]
struct Results {
	start: f64,
	duration: f64,
	is_final: bool,
	#[serde(default)]
	from_finalize: bool,
	channel: Channel,
}

#[derive(Deserialize)]
struct Channel {
	alternatives: Vec<Alternative>,
}

#[derive(Deserialize)]
struct Alternative {
	transcript: String,
	#[serde(default)]
	words: Vec<IncomingWord>,
}

#[derive(Deserialize)]
struct IncomingWord {
	word: String,
	#[serde(default)]
	punctuated_word: Option<String>,
	start: f64,
	end: f64,
	#[serde(default)]
	confidence: Option<f32>,
	#[serde(default)]
	language: Option<String>,
}

/// Seconds from the peer as a time, refusing a negative or non-finite one.
fn time(seconds: f64) -> Result<Duration, Error> {
	Duration::try_from_secs_f64(seconds).map_err(|_| Error::Protocol(format!("invalid time: {seconds}")))
}

/// Parse one message, `None` for those carrying nothing a transcript uses (such as metadata).
fn parse(text: &str) -> Result<Option<Event>, Error> {
	let incoming: Incoming = serde_json::from_str(text).map_err(|err| Error::Protocol(err.to_string()))?;
	Ok(Some(match incoming {
		Incoming::SpeechStarted { timestamp } => Event::Onset(time(timestamp)?),
		Incoming::UtteranceEnd { last_word_end } => Event::End(time(last_word_end)?),
		Incoming::Results(results) => {
			let start = time(results.start)?;
			let end = start + time(results.duration)?;
			let Some(alternative) = results.channel.alternatives.into_iter().next() else {
				return Err(Error::Protocol("a result without alternatives".into()));
			};
			let words = alternative
				.words
				.into_iter()
				.map(|word| {
					Ok(Word {
						text: word.punctuated_word.unwrap_or(word.word),
						start: time(word.start)?,
						end: time(word.end)?,
						confidence: word.confidence,
						lang: word.language,
					})
				})
				.collect::<Result<Vec<_>, Error>>()?;
			Event::Heard(Heard {
				start,
				end,
				final_: results.is_final,
				finalized: results.from_finalize,
				text: alternative.transcript,
				words,
			})
		}
		Incoming::Other => return Ok(None),
	}))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_a_result() {
		let text = r#"{"type":"Results","channel_index":[0,1],"duration":1.5,"start":2.0,"is_final":true,
			"speech_final":true,"from_finalize":false,"channel":{"alternatives":[{"transcript":"Hola, friend.",
			"confidence":0.98,"languages":["es","en"],"words":[
			{"word":"hola","start":2.1,"end":2.4,"confidence":0.97,"punctuated_word":"Hola,","language":"es"},
			{"word":"friend","start":2.5,"end":2.9,"confidence":0.99,"punctuated_word":"friend.","language":"en"}]}]},
			"metadata":{"request_id":"x"}}"#;
		let Some(Event::Heard(heard)) = parse(text).unwrap() else {
			panic!("not a result")
		};
		assert!(heard.final_ && !heard.finalized);
		assert_eq!(heard.start, Duration::from_secs(2));
		assert_eq!(heard.end, Duration::from_millis(3500));
		assert_eq!(heard.text, "Hola, friend.");
		assert_eq!(heard.words[0].text, "Hola,");
		assert_eq!(heard.words[0].lang.as_deref(), Some("es"));
		assert_eq!(heard.words[1].start, Duration::from_millis(2500));
	}

	#[test]
	fn parses_vad_and_utterance_events() {
		assert_eq!(
			parse(r#"{"type":"SpeechStarted","channel":[0,1],"timestamp":9.54}"#).unwrap(),
			Some(Event::Onset(Duration::from_millis(9540)))
		);
		assert_eq!(
			parse(r#"{"type":"UtteranceEnd","channel":[0,1],"last_word_end":2.395}"#).unwrap(),
			Some(Event::End(Duration::from_millis(2395)))
		);
	}

	#[test]
	fn ignores_metadata() {
		let text = r#"{"type":"Metadata","transaction_key":"deprecated","request_id":"x","duration":3.2,"channels":1}"#;
		assert_eq!(parse(text).unwrap(), None);
	}

	#[test]
	fn refuses_a_negative_time() {
		assert!(matches!(
			parse(r#"{"type":"UtteranceEnd","last_word_end":-1.0}"#),
			Err(Error::Protocol(_))
		));
	}

	#[test]
	fn the_url_asks_for_nova_3_multilingual() {
		let mut config = Config::new("key");
		config.languages = vec!["en".into(), "es".into()];
		let url = Backend::new(config).unwrap().url(&Format { rate: 48_000 });
		let query: Vec<(String, String)> = url.query_pairs().into_owned().collect();
		for expected in [
			("model", "nova-3"),
			("language", "multi"),
			("sample_rate", "48000"),
			("interim_results", "true"),
			("vad_events", "true"),
			("utterance_end_ms", "1000"),
			("mip_opt_out", "true"),
			("language_hint", "en"),
			("language_hint", "es"),
		] {
			assert!(
				query.contains(&(expected.0.to_string(), expected.1.to_string())),
				"missing {expected:?} in {url}"
			);
		}
	}

	#[test]
	fn an_empty_key_is_refused() {
		assert!(matches!(Backend::new(Config::new("")), Err(Error::MissingKey)));
	}

	#[test]
	fn debug_never_prints_the_key() {
		let printed = format!("{:?}", Config::new("secret-value"));
		assert!(!printed.contains("secret-value"));
	}
}
