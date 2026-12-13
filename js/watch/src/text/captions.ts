// Load caption layout and its styles only for a selected text track.
export { Overlay, toVTTCues } from "./layout.ts";
export * as Vtt from "./vtt.ts";

import captionsCss from "media-captions/styles/captions.css?inline";
import regionsCss from "media-captions/styles/regions.css?inline";
export const OVERLAY_CSS = `${captionsCss}\n${regionsCss}`;
