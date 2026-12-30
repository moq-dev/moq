import { expect, test } from "bun:test";
import * as Pattern from "./pattern";
import { qualityStepError } from "./quality";

// The fraction of a whole tone cycle's frames that agree within one step.
function agreement(audioOffsetMs: number, reportedSkewMs: number): number {
	const frames = (Pattern.STEPS * Pattern.STEP_MS * Pattern.FPS) / 1000;
	let agreed = 0;
	for (let frame = 0; frame < frames; frame++) {
		const heard = Math.floor(((frame * 1000) / Pattern.FPS + audioOffsetMs) / Pattern.STEP_MS);
		if (Math.abs(qualityStepError(frame, heard, reportedSkewMs)) <= 1) agreed++;
	}
	return agreed / frames;
}

test("a tone heard one step early at a boundary agrees with a small skew of either sign", () => {
	// Frame, tone step, and reported skew from the Firefox Nightly failure (#14947).
	for (const [frame, tone, skew] of [
		[455, 12, 8],
		[485, 1, 11],
		[557, 13, 10],
		[515, 6, -5],
	]) {
		expect(Pattern.stepSkew(tone, Pattern.expectedStep(frame))).toBe(1);
		expect(Math.abs(qualityStepError(frame, tone, skew))).toBeLessThanOrEqual(1);
	}
});

test("a correct report agrees at any real offset", () => {
	for (const offset of [-1000, -210, -40, 0, 40, 210, 1000]) expect(agreement(offset, -offset)).toBe(1);
});

test("a wrong report disagrees", () => {
	for (const error of [-3200, -400, -250, 250, 400, 3200]) expect(agreement(0, error)).toBeLessThan(0.9);
	// The right size with the wrong sign.
	for (const offset of [-400, 400]) expect(agreement(offset, offset)).toBe(0);
});
