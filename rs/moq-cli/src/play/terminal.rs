//! Playback on the calling thread. A slow terminal coalesces wakeups while
//! the decoder and speaker keep running on the runtime's worker threads.
//!
//! Only a build with the `play` feature has the speaker; others play the pictures alone.

use std::io::{self, IsTerminal, Write};
use std::time::Duration;

use anyhow::Context;
use kio::clock;

use super::args::Render;
use super::{Feedback, Start, over};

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

pub(super) async fn run(
	start: Start,
	feedback: &mut Feedback,
	mut network: tokio::task::JoinSet<anyhow::Result<()>>,
) -> anyhow::Result<()> {
	let mut signals = crate::Signals::new()?;
	// Before the alternate screen, which hides it until playback ends. Logging may be off.
	#[cfg(not(feature = "play"))]
	if start.args.select.audio.is_none() {
		eprintln!("Playing without sound: this `moq` was built without the `play` feature.");
	}
	#[cfg(unix)]
	let mut resize = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
	#[cfg(windows)]
	let mut resize = clock::interval(Duration::from_millis(100));
	let console = platform::Console::open()?;
	let mut pane = platform::size()?;
	let mut stdout = io::stdout().lock();
	let render = start.args.render;
	let kitty = if probe(render, io::stdin().is_terminal(), std::env::var_os("TMUX").is_some()) {
		stdout.write_all(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c")?;
		stdout.flush()?;
		match query(async |buf| Ok(console.read(buf).await?)).await? {
			Some(supported) => supported,
			None => return Ok(()),
		}
	} else {
		render == Render::Kitty
	};
	let display = Display::enter(stdout, pane, kitty)?;

	// The terminal draws from system memory.
	#[cfg(feature = "play")]
	let (mut player, _speaker) = start.speaker(moq_video::Output::Cpu)?;
	#[cfg(not(feature = "play"))]
	let mut player = start.silent(moq_video::Output::Cpu)?;
	player.set_video_target(moq_watch::video::Target::new(pane.orientation()));
	let frames = player.frames();
	let mut playback = Playback {
		wake: frames.wake(),
		frames,
		display,
	};
	let quit = keys(&console);
	tokio::pin!(quit);
	let result = loop {
		tokio::select! {
			() = signals.recv() => break Ok(()),
			result = &mut quit => break result,
			result = network.join_next(), if !network.is_empty() => {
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
					player.set_video_target(moq_watch::video::Target::new(pane.orientation()));
					playback.display.resize(pane)?;
				}
			}
			() = player.changed() => {
				let status = player.status();
				feedback.follow(&status);
				if let Some(Err(err)) = over(&status) {
					break Err(err);
				}
			}
			result = playback.next() => if !result? {
				break over(&player.status()).unwrap_or(Ok(()));
			}
		}
	};
	drop(playback);
	drop(player);
	result
}

struct Playback<W: Write> {
	frames: moq_watch::video::Frames,
	display: Display<W>,
	wake: moq_watch::video::Wake,
}

impl<W: Write> Playback<W> {
	/// Wait for new media or the next deadline, then draw what is due. `false` once
	/// playback is over and every picture was handed out.
	async fn next(&mut self) -> anyhow::Result<bool> {
		let deadline = self.frames.deadline();
		tokio::select! {
			biased;
			_ = self.wake.changed() => {}
			_ = async { clock::sleep_until(deadline.expect("guarded")).await }, if deadline.is_some() => {}
		}
		if let Some(frame) = self.frames.select()
			&& !self.display.show(frame)?
		{
			self.frames.discard();
		} else {
			// A poster reaches its scheduled turn without another draw.
			self.frames.shown();
		}
		Ok(!self.frames.ended())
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
