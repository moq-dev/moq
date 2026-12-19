//! Playback on the calling thread. A slow terminal coalesces wakeups while
//! the decoder and speaker keep running on the runtime's worker threads.

use std::io::{self, IsTerminal, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use kio::clock::{self, Instant};
use moq_mux::sync::Producer as Presentation;
use tokio::sync::{Notify, watch};

use super::args::{Args, Render};
use super::media::Media;
use super::output::{Event, Output, Pictures};

mod draw;
use draw::{Display, Pane};
#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

#[derive(Clone)]
struct Remote {
	events: watch::Sender<Event>,
	wake: Arc<Notify>,
}

impl Output for Remote {
	type Speaker = moq_audio::playback::Engine;

	async fn speaker(&self) -> anyhow::Result<Self::Speaker> {
		Ok(Self::Speaker::open(Default::default()).await?)
	}

	fn send(&self, event: Event) {
		match event {
			Event::Wake => self.wake.notify_one(),
			Event::Trimmed { .. } | Event::Utterance(_) => {}
			Event::VideoReport(_) | Event::Ended | Event::Finished | Event::Failed(_) => {
				// A cancelled video task can drop its report guard after Media
				// exits. Coalesce reports, but never overwrite the final verdict.
				self.events.send_if_modified(|current| {
					if matches!(current, Event::Ended | Event::Finished | Event::Failed(_)) {
						return false;
					}
					*current = event;
					true
				});
			}
		}
	}

	async fn render(&self) -> moq_video::Output {
		moq_video::Output::Cpu
	}
}

pub(super) async fn run(
	origin: moq_net::origin::Consumer,
	broadcast: String,
	args: Args,
	echo: Option<crate::report::EchoTarget>,
	mut network: tokio::task::JoinSet<anyhow::Result<()>>,
) -> anyhow::Result<()> {
	let mut signals = crate::Signals::new()?;
	#[cfg(unix)]
	let mut resize = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
	#[cfg(windows)]
	let mut resize = clock::interval(Duration::from_millis(100));
	let console = platform::Console::open()?;
	let mut pane = platform::size()?;
	let mut stdout = io::stdout().lock();
	let kitty = if probe(
		args.render,
		io::stdin().is_terminal(),
		std::env::var_os("TMUX").is_some(),
	) {
		stdout.write_all(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c")?;
		stdout.flush()?;
		match query(async |buf| Ok(console.read(buf).await?)).await? {
			Some(supported) => supported,
			None => return Ok(()),
		}
	} else {
		args.render == Render::Kitty
	};
	let display = Display::enter(stdout, pane, kitty)?;

	let presentation = Presentation::new(args.fixed_delay().unwrap_or_default());
	let video = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
	let drained = Arc::new(Notify::new());
	let pictures = Pictures::new(video.clone(), presentation.consume(), drained.clone());
	let (viewport, viewed) = watch::channel(pane.orientation());
	let (events, received) = watch::channel(Event::Wake);
	let wake = Arc::new(Notify::new());
	let stop = tokio_util::sync::CancellationToken::new();
	let mut media = tokio::task::JoinSet::new();
	media.spawn(
		Media {
			echo,
			origin,
			broadcast,
			args,
			video,
			presentation,
			playhead: Default::default(),
			drained,
			output: Remote {
				events,
				wake: wake.clone(),
			},
			viewport: viewed,
			stop: stop.clone(),
		}
		.run(),
	);

	let mut playback = Playback {
		pictures,
		display,
		received,
		wake,
	};
	let quit = keys(&console);
	tokio::pin!(quit);
	let result = loop {
		tokio::select! {
			() = signals.recv() => break Ok(()),
			result = &mut quit => break result,
			result = network.join_next(), if !network.is_empty() => {
				stop.cancel();
				break result.expect("nonempty").context("MoQ transport task failed")?.context("MoQ transport failed");
			}
			_ = async {
				#[cfg(unix)]
				resize.recv().await;
				#[cfg(windows)]
				resize.tick().await;
			} => {
				let new = platform::size()?;
				if new != pane {
					pane = new;
					let orientation = pane.orientation();
					viewport.send_if_modified(|held| std::mem::replace(held,orientation) != orientation);
					playback.display.resize(pane)?;
				}
			}
			result = playback.next() => if !result? {break Ok(());}
		}
	};
	drop(playback);
	media.shutdown().await;
	result
}

struct Playback<W: Write> {
	pictures: Pictures,
	display: Display<W>,
	received: watch::Receiver<Event>,
	wake: Arc<Notify>,
}

impl<W: Write> Playback<W> {
	/// One media event or clock deadline, including the final queued pictures.
	async fn next(&mut self) -> anyhow::Result<bool> {
		let deadline = self.pictures.deadline(Instant::now());
		tokio::select! {
			biased;
			event = self.received.changed(), if !self.pictures.ending => {
				event.context("video playback task closed without a final event")?;
				if !self.pictures.event(self.received.borrow_and_update().clone())? {return Ok(false);}
			}
			_ = self.wake.notified() => {}
			_ = async {clock::sleep_until(deadline.expect("guarded")).await}, if deadline.is_some() => {}
		}
		if let Some(frame) = self.pictures.select()
			&& !self.display.show(frame)?
		{
			self.pictures.discard();
		} else {
			// A poster reaches its scheduled turn without another draw.
			self.pictures.shown();
		}
		Ok(!self.pictures.ended(true))
	}
}

fn probe(render: Render, interactive: bool, tmux: bool) -> bool {
	render == Render::Terminal && interactive && !tmux
}

const KITTY_OK: &[u8] = b"\x1b_Gi=31;OK\x1b\\";

/// Wait through the DA1 reply even on success. Otherwise its leading escape
/// could be mistaken for a quit key by the playback loop.
async fn query(mut read: impl AsyncFnMut(&mut [u8]) -> anyhow::Result<usize>) -> anyhow::Result<Option<bool>> {
	let mut buf = [0; 512];
	let mut len = 0;
	// Leave room for a cross-region SSH round trip. Terminals answering
	// DA1 finish as soon as the reply arrives.
	let timeout = clock::sleep(Duration::from_secs(1));
	tokio::pin!(timeout);
	loop {
		let bytes = &buf[..len];
		let supported = bytes.windows(KITTY_OK.len()).any(|part| part == KITTY_OK);
		if let Some(start) = bytes.windows(3).position(|part| part == b"\x1b[?")
			&& let Some(end) = bytes[start..].iter().position(|&b| b == b'c')
		{
			return Ok((&bytes[start + end + 1..] != b"\x1b").then_some(supported));
		}
		let escape = bytes == b"\x1b";
		if len == buf.len() {
			return Ok(Some(false));
		}
		tokio::select! {
			_ = &mut timeout => return Ok((!escape).then_some(supported)),
			result = read(&mut buf[len..]) => {
				let n = result?;
				if n == 0 || buf[len..len+n].iter().any(|b| matches!(b,3 | b'q')) {return Ok(None);}
				len += n;
			}
		}
	}
}

async fn keys(console: &platform::Console) -> anyhow::Result<()> {
	let mut buf = [0; 64];
	loop {
		let n = console.read(&mut buf).await?;
		if n == 0 || buf[..n].iter().any(|b| matches!(b, 3 | b'q')) || &buf[..n] == b"\x1b" {
			return Ok(());
		}
	}
}

#[cfg(test)]
mod test;
