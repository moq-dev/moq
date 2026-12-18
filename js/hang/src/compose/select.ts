import type { Layout, Size } from "./schema.ts";

const U32_MAX = 0xffff_ffff;

/**
 * The index of the layout whose canvas aspect best fits `viewport`, or `undefined` without layouts.
 *
 * Maximizes `min(a_L/a_V, a_V/a_L)` between canvas aspect `a_L = W/H` and viewport aspect
 * `a_V = w/h`, which is `min(W*h, w*H) / max(W*h, w*H)`. Candidates compare by exact `BigInt`
 * cross-multiplication, never floats, so this picks what the Rust `select_layout` picks. The first
 * layout wins ties, and is picked without a viewport. A viewer with a zero-size element passes no
 * viewport.
 *
 * Throws a `RangeError` unless the viewport's dimensions are positive 32-bit integers.
 */
export function selectLayout(layouts: readonly Layout[], viewport?: Size): number | undefined {
	for (const dimension of viewport ? [viewport.width, viewport.height] : []) {
		if (!Number.isInteger(dimension) || dimension <= 0 || dimension > U32_MAX) {
			throw new RangeError(`viewport dimensions must be positive 32-bit integers, not ${dimension}`);
		}
	}
	if (layouts.length === 0) return undefined;
	if (!viewport) return 0;
	const w = BigInt(viewport.width);
	const h = BigInt(viewport.height);

	// The fit's numerator and denominator.
	const fit = ({ width, height }: Size): [bigint, bigint] => {
		const canvas = BigInt(width) * h;
		const view = w * BigInt(height);
		return canvas < view ? [canvas, view] : [view, canvas];
	};

	let best = 0;
	let [bestMin, bestMax] = fit(layouts[0].canvas);
	for (let index = 1; index < layouts.length; index++) {
		const [min, max] = fit(layouts[index].canvas);
		if (min * bestMax > bestMin * max) {
			best = index;
			[bestMin, bestMax] = [min, max];
		}
	}
	return best;
}
