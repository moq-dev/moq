import type * as Audio from "../audio/index.ts";
import type * as Video from "../video/index.ts";

/** Audio and video captured by a publish source. */
export type Media = {
	video?: Video.Source;
	audio?: Audio.Source;
};
