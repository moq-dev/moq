import type { Full, Level } from "./index.ts";

/** Reduce a report to one level, treating undetectable hardware acceleration as fine. */
export function summarize(support: Full): Level {
	if (support.webtransport === "none") return "none";

	if (!support.audio.encoding || !support.video.encoding) return "none";
	if (!support.audio.capture) return "none";

	if (!Object.values(support.audio.encoding).some((v) => v !== "none")) return "none";

	const usable = Object.values(support.video.encoding).filter((v) => v.software || v.hardware);
	if (usable.length === 0) return "none";

	if (support.video.capture === "partial") return "partial";

	// Undefined means the browser can't tell us, as on Safari, which is no reason to warn.
	if (usable.every((v) => v.hardware === false)) return "partial";

	return "full";
}
