/** Compare the player's reported A/V skew with the tone step heard against the frame shown. */
import * as Pattern from "./pattern";

/**
 * How many tone steps the heard audio is from where the reported skew puts it, for one sample.
 *
 * `avSkewMs` is video minus audio in exact milliseconds, but the heard tone only names a 200ms step.
 * Adding the two would fail a tone one step early at a boundary whenever the reported skew was a hair
 * positive, so floor the reported audio position to a step as well and compare steps. The reported
 * offset is not wrapped, so a skew of a whole tone cycle still disagrees.
 */
export function qualityStepError(frameId: number, toneStep: number, avSkewMs: number): number {
	const video = (frameId * 1000) / Pattern.FPS;
	const reported = Math.floor((video - avSkewMs) / Pattern.STEP_MS) - Math.floor(video / Pattern.STEP_MS);
	return Pattern.stepSkew(toneStep, Pattern.expectedStep(frameId)) - reported;
}
