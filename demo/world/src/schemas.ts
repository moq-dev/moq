import { z } from "zod/mini";

const FrameTimingSchema = z.object({
	/** The viewer whose input the frame applied, as its control broadcast is announced. */
	viewer: z.string(),
	/** That viewer's own input counter. */
	sequence: z.number(),
	/** The frame's presentation timestamp. */
	timestampUs: z.number(),
	waitMs: z.number(),
	sceneMs: z.number(),
	encodeMs: z.number(),
	producerRttMs: z.nullish(z.number()),
});

/** How long one viewer's input took to reach one frame. */
export type FrameTiming = z.infer<typeof FrameTimingSchema>;

/** The `frame-timing` track. */
export const TimingSchema = z.object({
	frames: z.array(FrameTimingSchema),
	video: z.object({
		width: z.number(),
		height: z.number(),
		targetFps: z.number(),
		generatedFps: z.nullish(z.number()),
	}),
});

/** One `frame-timing` snapshot. */
export type Timing = z.infer<typeof TimingSchema>;

/** One `control` snapshot. */
export interface Control {
	/** Counts this viewer's snapshots, in 32 bits. */
	sequence: number;
	/** The `KeyboardEvent.code` of each control held down. */
	keys: string[];
	/** Cumulative drag in pixels, so coalescing snapshots preserves the distance. */
	pointer: [number, number];
}
