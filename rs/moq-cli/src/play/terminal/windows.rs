//! The console owns its input queue. Consume only available records so no
//! blocking read can outlive the alternate screen.

use std::io::{self, IsTerminal};
use std::time::Duration;

use anyhow::Context;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Console::*;

use super::Pane;

struct Mode {
	handle: HANDLE,
	original: CONSOLE_MODE,
}

impl Mode {
	fn set(which: STD_HANDLE, change: impl FnOnce(CONSOLE_MODE) -> CONSOLE_MODE) -> anyhow::Result<Self> {
		// SAFETY: the process owns both standard handles. GetConsoleMode writes
		// to a live value and checks that the handle is a console.
		unsafe {
			let handle = GetStdHandle(which)?;
			let mut original = CONSOLE_MODE::default();
			GetConsoleMode(handle, &mut original)
				.context("terminal playback needs a Windows console such as Windows Terminal")?;
			SetConsoleMode(handle, change(original))?;
			Ok(Self { handle, original })
		}
	}
}

impl Drop for Mode {
	fn drop(&mut self) {
		// SAFETY: restore the mode on the same process-owned handle.
		unsafe {
			let _ = SetConsoleMode(self.handle, self.original);
		}
	}
}

pub(super) struct Console {
	_output: Mode,
	input: Option<Mode>,
}

impl Console {
	pub fn open() -> anyhow::Result<Self> {
		let output = Mode::set(STD_OUTPUT_HANDLE, |mode| {
			mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING
		})?;
		let input = io::stdin()
			.is_terminal()
			.then(|| {
				Mode::set(STD_INPUT_HANDLE, |mode| {
					(mode | ENABLE_VIRTUAL_TERMINAL_INPUT)
						& !(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT)
				})
			})
			.transpose()?;
		Ok(Self { _output: output, input })
	}

	pub async fn read(&self, buf: &mut [u8]) -> anyhow::Result<usize> {
		let Some(input) = &self.input else {
			return std::future::pending().await;
		};
		loop {
			let mut records = [INPUT_RECORD::default(); 64];
			let mut n = 0;
			// SAFETY: we are the sole reader. The number requested fits the
			// record buffer, and only initialized key records are interpreted.
			unsafe {
				let mut count = 0;
				GetNumberOfConsoleInputEvents(input.handle, &mut count)?;
				if count > 0 {
					let len = (count as usize).min(records.len()).min(buf.len());
					ReadConsoleInputW(input.handle, &mut records[..len], &mut count)?;
					for record in &records[..count as usize] {
						if record.EventType as u32 == KEY_EVENT {
							let key = record.Event.KeyEvent;
							if key.bKeyDown.as_bool()
								&& let Ok(byte) = u8::try_from(key.uChar.UnicodeChar)
							{
								buf[n] = byte;
								n += 1;
							}
						}
					}
				}
			}
			if n > 0 {
				return Ok(n);
			}
			kio::clock::sleep(Duration::from_millis(16)).await;
		}
	}
}

pub(super) fn size() -> anyhow::Result<Pane> {
	let (cols, rows) =
		terminal_size::terminal_size_of(io::stdout()).ok_or_else(|| anyhow::anyhow!("cannot read console size"))?;
	Ok(Pane::new(cols.0, rows.0, 0, 0))
}
