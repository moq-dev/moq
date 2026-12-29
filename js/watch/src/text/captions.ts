// Load caption rendering and its styles only for a selected text track.
export { CaptionsRenderer, VTTCue } from "media-captions";
export { parseVtt } from "./vtt.ts";

import captionsCss from "media-captions/styles/captions.css?inline";
import regionsCss from "media-captions/styles/regions.css?inline";
import { COLOR_CSS } from "./vtt.ts";

// A TTML region has an authored position. media-captions recalculates its height as the
// active paragraphs change, but caches the top of the first box. Anchor the current height.
const TTML_CSS = `
.moq-ttml [part="region"] {
	top: calc(var(--region-viewport-anchor-y) * 1% - var(--region-height) * var(--region-anchor-y) / 100);
	left: calc(var(--region-viewport-anchor-x) * 1%);
	right: auto;
	bottom: auto;
}
`;

export const OVERLAY_CSS = `${captionsCss}\n${regionsCss}\n${COLOR_CSS}\n${TTML_CSS}`;
