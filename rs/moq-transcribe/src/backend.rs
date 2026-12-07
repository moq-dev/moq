//! The interface a transcription backend implements: mono 16-bit audio in, recognition events out.
//!
//! Private until a second backend needs it. A session is two halves, so audio keeps flowing while
//! events arrive: a [`Sender`] taking [`Command`]s and a [`Receiver`] yielding [`Event`]s, with
//! times counted from the start of the audio sent.

use std::time::Duration;

use bytes::Bytes;

use crate::Error;

/// What a session is sent.
#[derive(Clone, Debug)]
pub(crate) enum Command {
	/// Mono signed 16-bit little-endian samples at the session's rate.
	Audio(Bytes),
	/// No audio for a while: keep the session open.
	KeepAlive,
	/// Finalize whatever was heard so far, as at a pause in the source.
	Finalize,
	/// No more audio: finalize, deliver what is left, then end the events.
	Close,
}

/// One recognized word, timed from the start of the audio sent.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Word {
	pub text: String,
	pub start: Duration,
	pub end: Duration,
	pub confidence: Option<f32>,
	pub lang: Option<String>,
}

/// One recognition result, timed from the start of the audio sent.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Heard {
	pub start: Duration,
	pub end: Duration,
	pub final_: bool,
	pub finalized: bool,
	pub text: String,
	pub words: Vec<Word>,
}

/// What a session reports.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Event {
	/// Speech started here.
	Onset(Duration),
	/// A recognition result.
	Heard(Heard),
	/// The utterance ended, after its last word ending here.
	End(Duration),
}

/// How a session is opened.
#[derive(Clone, Debug)]
pub(crate) struct Format {
	/// Samples per second of the mono audio sent.
	pub rate: u32,
}

/// The backend sessions open on.
#[derive(Clone, Debug)]
pub(crate) enum Backend {
	Deepgram(crate::deepgram::Backend),
	#[cfg(test)]
	Fake(fake::Backend),
}

impl Backend {
	/// Open a session for audio in `format`.
	pub async fn open(&self, format: &Format) -> Result<(Sender, Receiver), Error> {
		match self {
			Self::Deepgram(backend) => {
				let (sender, receiver) = backend.open(format).await?;
				Ok((Sender::Deepgram(sender), Receiver::Deepgram(receiver)))
			}
			#[cfg(test)]
			Self::Fake(backend) => {
				let (sender, receiver) = backend.open(format);
				Ok((Sender::Fake(sender), Receiver::Fake(receiver)))
			}
		}
	}
}

/// The sending half of a session.
pub(crate) enum Sender {
	Deepgram(crate::deepgram::Sender),
	#[cfg(test)]
	Fake(fake::Sender),
}

impl Sender {
	/// Send one command.
	pub async fn send(&mut self, command: Command) -> Result<(), Error> {
		match self {
			Self::Deepgram(sender) => sender.send(command).await,
			#[cfg(test)]
			Self::Fake(sender) => sender.send(command),
		}
	}
}

/// The receiving half of a session.
pub(crate) enum Receiver {
	Deepgram(crate::deepgram::Receiver),
	#[cfg(test)]
	Fake(fake::Receiver),
}

impl Receiver {
	/// The next event, or `None` once the session ended cleanly.
	pub async fn recv(&mut self) -> Result<Option<Event>, Error> {
		match self {
			Self::Deepgram(receiver) => receiver.recv().await,
			#[cfg(test)]
			Self::Fake(receiver) => Ok(receiver.recv().await),
		}
	}
}

/// A deterministic stand-in for a hosted backend: loud audio is speech, each 100 ms of it a word.
#[cfg(test)]
pub(crate) mod fake {
	use std::sync::Arc;
	use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

	use super::*;

	/// Each block of this long is one word, or one block of silence.
	const BLOCK: Duration = Duration::from_millis(100);
	/// A segment is final after this many words.
	const SEGMENT: usize = 5;
	/// The utterance ends after this many silent blocks.
	const PAUSE: usize = 10;

	/// Opens fake sessions and counts them.
	#[derive(Clone, Debug, Default)]
	pub(crate) struct Backend {
		pub opened: Arc<AtomicUsize>,
		pub open: Arc<AtomicUsize>,
		pub keepalives: Arc<AtomicUsize>,
		/// Hold every answer while set, delivering them with the first command once cleared, or at
		/// Close: a hosted backend's round trip lets more audio go out before its answers come back.
		pub hold: Arc<AtomicBool>,
	}

	impl Backend {
		pub fn open(&self, format: &Format) -> (Sender, Receiver) {
			self.opened.fetch_add(1, Ordering::SeqCst);
			self.open.fetch_add(1, Ordering::SeqCst);
			let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
			let sender = Sender {
				events,
				rate: format.rate,
				samples: 0,
				block: Vec::new(),
				words: Vec::new(),
				silence: 0,
				speaking: false,
				last: Duration::ZERO,
				word: 0,
				backend: self.clone(),
				closed: false,
				held: Vec::new(),
			};
			(sender, Receiver { events: receiver })
		}
	}

	pub(crate) struct Sender {
		events: tokio::sync::mpsc::UnboundedSender<Event>,
		rate: u32,
		/// Samples heard so far.
		samples: u64,
		/// The block being filled.
		block: Vec<i16>,
		/// The open segment's words.
		words: Vec<Word>,
		silence: usize,
		speaking: bool,
		/// Where the latest word ended.
		last: Duration,
		word: u64,
		backend: Backend,
		closed: bool,
		/// Answers held back, oldest first.
		held: Vec<Event>,
	}

	impl Drop for Sender {
		fn drop(&mut self) {
			self.backend.open.fetch_sub(1, Ordering::SeqCst);
		}
	}

	impl Sender {
		fn time(&self, samples: u64) -> Duration {
			Duration::from_secs_f64(samples as f64 / f64::from(self.rate))
		}

		pub fn send(&mut self, command: Command) -> Result<(), Error> {
			if self.closed {
				return Err(Error::Backend("sent after close".into()));
			}
			// Answers owed go out ahead of anything this command produces.
			if !self.backend.hold.load(Ordering::SeqCst) || matches!(command, Command::Close) {
				for event in std::mem::take(&mut self.held) {
					let _ = self.events.send(event);
				}
			}
			match command {
				Command::Audio(bytes) => {
					let block = (self.rate as usize * BLOCK.as_millis() as usize) / 1000;
					for pair in bytes.as_chunks::<2>().0 {
						self.block.push(i16::from_le_bytes([pair[0], pair[1]]));
						if self.block.len() == block {
							self.heard_block();
							self.block.clear();
						}
					}
				}
				Command::KeepAlive => {
					self.backend.keepalives.fetch_add(1, Ordering::SeqCst);
				}
				Command::Finalize => self.finalize(),
				Command::Close => {
					// Closed, nothing more is held: the last answers go out.
					self.closed = true;
					self.finalize();
					// Ending the stream: the receiver sees `None` once it drains.
					let (dead, _) = tokio::sync::mpsc::unbounded_channel();
					self.events = dead;
				}
			}
			Ok(())
		}

		fn heard_block(&mut self) {
			let start = self.samples;
			self.samples += self.block.len() as u64;
			let loud =
				self.block
					.iter()
					.map(|sample| u64::from(sample.unsigned_abs()))
					.sum::<u64>() / self.block.len() as u64
					> 1000;
			if loud {
				if !self.speaking {
					self.speaking = true;
					self.emit(Event::Onset(self.time(start)));
				}
				self.silence = 0;
				self.words.push(Word {
					text: format!("w{}", self.word),
					start: self.time(start),
					end: self.time(self.samples),
					confidence: Some(0.9),
					lang: Some("en".to_string()),
				});
				self.word += 1;
				self.last = self.time(self.samples);
				let final_ = self.words.len() == SEGMENT;
				self.result(final_, false);
			} else if self.speaking {
				self.silence += 1;
				if self.silence == PAUSE {
					if !self.words.is_empty() {
						self.result(true, false);
					}
					self.emit(Event::End(self.last));
					self.speaking = false;
				}
			}
		}

		/// Finalize the open segment.
		fn finalize(&mut self) {
			if !self.words.is_empty() {
				self.result(true, true);
			}
			self.speaking = false;
		}

		fn result(&mut self, final_: bool, finalized: bool) {
			let event = self.event(final_, finalized);
			self.emit(event);
		}

		/// Deliver `event`, or hold it while answers are held.
		fn emit(&mut self, event: Event) {
			match self.backend.hold.load(Ordering::SeqCst) && !self.closed {
				true => self.held.push(event),
				false => {
					let _ = self.events.send(event);
				}
			}
		}

		fn event(&mut self, final_: bool, finalized: bool) -> Event {
			let words = match final_ {
				true => std::mem::take(&mut self.words),
				false => self.words.clone(),
			};
			let text = words
				.iter()
				.map(|word| word.text.as_str())
				.collect::<Vec<_>>()
				.join(" ");
			let heard = Heard {
				start: words.first().map_or(Duration::ZERO, |word| word.start),
				end: words.last().map_or(Duration::ZERO, |word| word.end),
				final_,
				finalized,
				text,
				words,
			};
			Event::Heard(heard)
		}
	}

	pub(crate) struct Receiver {
		events: tokio::sync::mpsc::UnboundedReceiver<Event>,
	}

	impl Receiver {
		pub async fn recv(&mut self) -> Option<Event> {
			self.events.recv().await
		}
	}
}
