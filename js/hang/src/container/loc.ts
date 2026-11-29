import { Duration } from "@moq/clock";
import * as Loc from "@moq/loc";
import type { Format as ContainerFormat } from "./format.ts";
import type { Frame } from "./types.ts";

// LOC's catalog convention: a frame with no 0x08 timescale property is in microseconds.
const MICROS = 1_000_000;

/**
 * The LOC hang container: each MoQ frame is one {@link Loc.Frame}, timed by its own property
 * block rather than the transport timestamp. Frames without a timescale property are in
 * microseconds.
 */
export class Format implements ContainerFormat {
	/** The kind of content carried by the track. */
	readonly kind: "audio" | "video" | "data";

	/** Configure endpoint metadata for audio or video; opaque data is the default. */
	constructor(kind: "audio" | "video" | "data" = "data") {
		this.kind = kind;
	}

	/** Return the video-frame or audio-source endpoint for an empty codec payload. */
	end(frame: Frame): Duration | undefined {
		return this.kind !== "data" && frame.payload.byteLength === 0 ? frame.timestamp : undefined;
	}

	/** Decode one moq-net frame into its LOC frame. On a data track an object with no bytes is the discontinuity marker, so it decodes to no frame. Throws on malformed input. */
	decode(frame: Uint8Array): Frame[] {
		if (this.kind === "data" && frame.byteLength === 0) return [];
		const loc = Loc.decode(frame);
		return [{ payload: loc.payload, timestamp: micros(loc), keyframe: false }];
	}
}

// The frame's timestamp rounded to whole microseconds. Rescaled in BigInt, since the product passes
// 2^53 long before the timestamp does.
function micros(frame: Loc.Frame): Duration {
	const scale = frame.timescale ?? MICROS;
	if (scale === MICROS) return Duration.micros(frame.timestamp);
	const big = BigInt(scale);
	return Duration.micros(Number((BigInt(frame.timestamp) * BigInt(MICROS) + big / 2n) / big));
}
