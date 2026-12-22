//! Fit in physical pixels, then project onto the backend's display grid.

use std::io::{self, Write};

use base64::{Engine, engine::general_purpose::STANDARD};
use hang::catalog::Orientation;
use moq_video::{Frame, Size};

use super::super::layout::fit;

const DELETE: &[u8] = b"\x1b_Ga=d,d=i,i=1,q=2\x1b\\";
const CLEAR: &[u8] = b"\x1b[0m\x1b[2J\x1b[H";
const WAITING: &str = "Waiting for the broadcast. Press q to quit.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Pane {
	cols: u32,
	rows: u32,
	pixels: Size,
}

impl Pane {
	pub fn new(cols: u16, rows: u16, width: u16, height: u16) -> Self {
		let (cols, rows) = (u32::from(cols), u32::from(rows));
		let pixels = if width == 0 || height == 0 {
			Size::new(cols * 8, rows * 16)
		} else {
			Size::new(width.into(), height.into())
		};
		Self { cols, rows, pixels }
	}

	pub fn orientation(self) -> Option<Orientation> {
		Orientation::of(self.pixels.width, self.pixels.height)
	}

	fn picture(self, source: Size, kitty: bool) -> Option<Picture> {
		if self.cols == 0 || self.rows == 0 {
			return None;
		}
		let size = self.pixels;
		let (_, _, w, h) = fit((size.width, size.height), (source.width, source.height));
		let rows = if kitty { self.rows } else { self.rows * 2 };
		let cols_fit = w * self.cols as f32 / size.width as f32;
		let rows_fit = h * rows as f32 / size.height as f32;
		let width = cols_fit.round().clamp(1., self.cols as f32) as u32;
		let height = rows_fit.round().clamp(1., rows as f32) as u32;
		let pixels = if kitty {
			// Limit RGB24 traffic to 1600 KiB per frame after base64. The
			// placement still occupies the full fitted rectangle.
			let scale = (640. / w.max(h)).min(1.);
			if w * scale < 2. || h * scale < 2. {
				return None;
			}
			Size::new((w * scale).round() as u32, (h * scale).round() as u32)
		} else {
			if cols_fit < 2. || rows_fit < 2. {
				return None;
			}
			Size::new(width, height)
		};
		Some(Picture {
			left: (self.cols - width) / 2,
			top: (rows - height) / 2,
			width,
			height,
			pixels,
		})
	}
}

struct Picture {
	left: u32,
	top: u32,
	width: u32,
	height: u32,
	pixels: Size,
}

type Rgb = [u8; 3];
type Cell = [Rgb; 2];

enum Backend {
	Kitty(Option<Size>),
	Blocks(Vec<Cell>),
}

pub(super) struct Display<W: Write> {
	out: W,
	backend: Backend,
	pane: Pane,
	last: Option<Frame>,
	/// Whether the pane shows the waiting line, which the first picture clears.
	waiting: bool,
}

impl<W: Write> Display<W> {
	pub fn enter(out: W, pane: Pane, kitty: bool) -> io::Result<Self> {
		let mut this = Self {
			out,
			pane,
			backend: if kitty {
				Backend::Kitty(None)
			} else {
				Backend::Blocks(Vec::new())
			},
			last: None,
			waiting: false,
		};
		let mut bytes = b"\x1b[?1049h\x1b[?25l".to_vec();
		bytes.extend(CLEAR);
		this.waiting = waiting(&mut bytes, pane)?;
		this.write(&bytes)?;
		Ok(this)
	}

	fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
		self.out.write_all(bytes)?;
		self.out.flush()
	}

	pub fn show(&mut self, frame: Frame) -> anyhow::Result<bool> {
		self.last = Some(frame);
		self.draw(false)
	}

	pub fn resize(&mut self, pane: Pane) -> anyhow::Result<()> {
		if self.pane != pane {
			self.pane = pane;
			self.draw(true)?;
		}
		Ok(())
	}

	fn draw(&mut self, resized: bool) -> anyhow::Result<bool> {
		let mut bytes = Vec::new();
		let kitty = matches!(self.backend, Backend::Kitty(_));
		let picture = self
			.last
			.as_ref()
			.and_then(|frame| self.pane.picture(frame.size(), kitty));
		if resized || picture.is_none() || self.waiting {
			match &mut self.backend {
				Backend::Kitty(old) => {
					if old.take().is_some() {
						bytes.extend(DELETE);
					}
				}
				Backend::Blocks(cells) => cells.clear(),
			}
			bytes.extend(CLEAR);
			self.waiting = self.last.is_none() && waiting(&mut bytes, self.pane)?;
		}
		if let (Some(frame), Some(rect)) = (&self.last, &picture) {
			// I420 needs pairs in both axes. Keep the exact visible extent
			// when copying RGB rows, excluding the extra column and row.
			let Size { width, height } = rect.pixels;
			let mut config = moq_video::resize::Config::default();
			config.output = moq_video::Output::Cpu;
			let scaled = frame.resize(
				Size::new(width.next_multiple_of(2), height.next_multiple_of(2)),
				&config,
			)?;
			let rgba = scaled.surface.to_rgba(&Default::default())?;
			let rgb = |x: u32, y: u32| -> Rgb {
				let i = y as usize * rgba.stride() + x as usize * 4;
				let data = rgba.data();
				[data[i], data[i + 1], data[i + 2]]
			};
			match &mut self.backend {
				Backend::Kitty(old) => {
					let size = frame.size();
					if old.is_some_and(|prev| {
						u64::from(prev.width) * u64::from(size.height) != u64::from(prev.height) * u64::from(size.width)
					}) {
						bytes.extend(DELETE);
					}
					*old = Some(size);
					let pixels: Vec<Rgb> = (0..height).flat_map(|y| (0..width).map(move |x| rgb(x, y))).collect();
					transmit(&mut bytes, rect, pixels.as_flattened())?;
				}
				Backend::Blocks(cells) => {
					let pixel = |x: u32, y: u32| {
						if (rect.left..rect.left + width).contains(&x) && (rect.top..rect.top + height).contains(&y) {
							rgb(x - rect.left, y - rect.top)
						} else {
							[0; 3]
						}
					};
					blocks(&mut bytes, cells, self.pane, |x, y| {
						[pixel(x, y * 2), pixel(x, y * 2 + 1)]
					})?;
				}
			}
		}
		if !bytes.is_empty() {
			self.out.write_all(b"\x1b[?2026h")?;
			self.out.write_all(&bytes)?;
			self.write(b"\x1b[?2026l")?;
		}
		Ok(picture.is_some())
	}
}

impl<W: Write> Drop for Display<W> {
	fn drop(&mut self) {
		if matches!(self.backend, Backend::Kitty(_)) {
			let _ = self.out.write_all(DELETE);
		}
		let _ = self.write(b"\x1b[?2026l\x1b[0m\x1b[?25h\x1b[?1049l");
	}
}

/// Center the waiting line on a cleared `pane`, cut to its width. Returns whether it fit.
fn waiting(out: &mut Vec<u8>, pane: Pane) -> io::Result<bool> {
	if pane.cols == 0 || pane.rows == 0 {
		return Ok(false);
	}
	let width = WAITING.len().min(pane.cols as usize);
	let left = (pane.cols as usize - width) / 2;
	write!(out, "\x1b[{};{}H{}", pane.rows / 2 + 1, left + 1, &WAITING[..width])?;
	Ok(true)
}

fn blocks(out: &mut Vec<u8>, cells: &mut Vec<Cell>, pane: Pane, pixel: impl Fn(u32, u32) -> Cell) -> io::Result<()> {
	let mut colors = [None; 2];
	let mut i = 0;
	for y in 0..pane.rows {
		let mut run = false;
		for x in 0..pane.cols {
			let cell = pixel(x, y);
			let old = cells.get_mut(i);
			i += 1;
			if let Some(old) = old {
				if *old == cell {
					run = false;
					continue;
				}
				*old = cell;
			} else {
				cells.push(cell);
			}
			if !run {
				write!(out, "\x1b[{};{}H", y + 1, x + 1)?;
				run = true;
			}
			for ((previous, color), code) in colors.iter_mut().zip(cell).zip([38, 48]) {
				if *previous != Some(color) {
					let [r, g, b] = color;
					write!(out, "\x1b[{code};2;{r};{g};{b}m")?;
					*previous = Some(color);
				}
			}
			out.extend("▀".as_bytes());
		}
	}
	Ok(())
}

fn transmit(out: &mut Vec<u8>, rect: &Picture, rgb: &[u8]) -> io::Result<()> {
	write!(
		out,
		"\x1b[{};{}H\x1b_Ga=T,i=1,p=1,C=1,c={},r={},q=2,f=24,s={},v={},",
		rect.top + 1,
		rect.left + 1,
		rect.width,
		rect.height,
		rect.pixels.width,
		rect.pixels.height
	)?;
	// Three bytes per four base64 characters, so padding occurs only at the end.
	let mut chunks = rgb.chunks(3072).peekable();
	let mut encoded = [0; 4096];
	while let Some(chunk) = chunks.next() {
		let more = chunks.peek().is_some();
		write!(out, "m={};", u8::from(more))?;
		let n = STANDARD
			.encode_slice(chunk, &mut encoded)
			.expect("one graphics chunk fits");
		out.extend(&encoded[..n]);
		out.extend(b"\x1b\\");
		if more {
			out.extend(b"\x1b_G");
		}
	}
	Ok(())
}
