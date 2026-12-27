// Load caption rendering and its styles only for a selected text track.
export { CaptionsRenderer, VTTCue } from "media-captions";
export { parseVtt } from "./vtt.ts";

import captionsCss from "media-captions/styles/captions.css?inline";
import regionsCss from "media-captions/styles/regions.css?inline";
import { COLOR_CSS } from "./vtt.ts";

export const OVERLAY_CSS = `${captionsCss}\n${regionsCss}\n${COLOR_CSS}`;
