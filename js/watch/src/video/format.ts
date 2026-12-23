import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import { base64ToBytes } from "../base64.ts";
import type { DecoderConfig } from "./config.ts";

/** How to read a rendition's frames, and the description its codec is configured with. */
export type Demuxer = { format: Container.Format; description?: Uint8Array };

/** The demuxer for a rendition in any container but CMAF, whose parser loads on demand. */
export function demuxer(config: DecoderConfig): Demuxer {
	const format =
		config.container.kind === "loc"
			? new Container.Loc.Format("video")
			: config.container.kind === "raw"
				? new Container.Raw.Format(config)
				: config.container.kind === "cts"
					? new Container.Cts.Format(config)
					: new Container.Legacy.Format(config);
	return { format, description: config.description ? Catalog.Hex.toBytes(config.description) : undefined };
}

/** The demuxer for a rendition in any container, loading the CMAF parser when it needs it. */
export async function loadDemuxer(config: DecoderConfig): Promise<Demuxer> {
	if (config.container.kind !== "cmaf") return demuxer(config);
	const Cmaf = await import("@moq/hang/cmaf");
	const init = Cmaf.decodeInitSegment(base64ToBytes(config.container.init));
	return {
		format: new Cmaf.Format(init),
		description: config.description ? Catalog.Hex.toBytes(config.description) : init.description,
	};
}
