/**
 * The `<moq-publish-support>` custom element: renders the {@link isSupported} report.
 *
 * Side-effectful: importing this registers the element.
 *
 * @module
 */

import { type Report, Support } from "@moq/browser/ui";
import { isSupported } from "./index.ts";
import { summarize } from "./summarize.ts";

export { type Report, type Show, type Status, Support } from "@moq/browser/ui";

/** The `<moq-publish-support>` element: a banner reporting what this browser can publish. */
export default class MoqPublishSupport extends Support {
	/** Detect what this browser can publish. */
	protected async detect(): Promise<Report> {
		const support = await isSupported();
		return {
			summary: summarize(support),
			rows: [
				["WebTransport", "", support.webtransport],
				["Capture", "Audio", support.audio.capture],
				["", "Video", support.video.capture],
				["Encoding", "Opus", support.audio.encoding.opus],
				["", "AAC", support.audio.encoding.aac],
				["", "AV1", support.video.encoding?.av1],
				["", "H.265", support.video.encoding?.h265],
				["", "H.264", support.video.encoding?.h264],
				["", "VP9", support.video.encoding?.vp9],
				["", "VP8", support.video.encoding?.vp8],
			],
		};
	}
}

if (typeof customElements !== "undefined" && !customElements.get("moq-publish-support")) {
	customElements.define("moq-publish-support", MoqPublishSupport);
}

declare global {
	interface HTMLElementTagNameMap {
		"moq-publish-support": MoqPublishSupport;
	}
}
