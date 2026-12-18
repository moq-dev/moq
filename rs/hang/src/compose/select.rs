use super::{Layout, Size};

/// The index of the layout whose canvas aspect best fits `viewport`, or `None` without layouts.
///
/// Maximizes `min(a_L/a_V, a_V/a_L)` between canvas aspect `a_L = W/H` and viewport aspect
/// `a_V = w/h`, which is `min(W*h, w*H) / max(W*h, w*H)`. Candidates compare by exact integer
/// cross-multiplication, never floats, so every implementation picks the same layout. The first
/// layout wins ties, and is picked without a viewport. A viewer with a zero-size element passes no
/// viewport.
pub fn select_layout(layouts: &[Layout], viewport: Option<Size>) -> Option<usize> {
	let first = layouts.first()?;
	let Some(viewport) = viewport else {
		return Some(0);
	};

	// The fit's numerator and denominator, each a product of two `u32`s.
	let fit = |canvas: Size| {
		let canvas_h = u64::from(canvas.width.get()) * u64::from(viewport.height.get());
		let viewport_h = u64::from(viewport.width.get()) * u64::from(canvas.height.get());
		(
			u128::from(canvas_h.min(viewport_h)),
			u128::from(canvas_h.max(viewport_h)),
		)
	};

	let mut best = (0, fit(first.canvas));
	for (index, layout) in layouts.iter().enumerate().skip(1) {
		let (min, max) = fit(layout.canvas);
		let (best_min, best_max) = best.1;
		if min * best_max > best_min * max {
			best = (index, (min, max));
		}
	}
	Some(best.0)
}
