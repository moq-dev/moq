import type * as Catalog from "@moq/hang/catalog";
import { resolveDescription } from "../container.ts";
import { displayAspect, hardwareAcceleration } from "./config.ts";

/**
 * The codec string WebCodecs accepts for this config, or undefined when none fits. It never rewrites
 * the config, so the catalog keeps the publisher's string while the decoder configures with this one.
 */
export async function accepted(config: Catalog.VideoConfig): Promise<string | undefined> {
	const resolved = await resolveDescription(config, "video");
	if (!resolved) return undefined;

	// Safari rejects `avc3.*` codec strings even though its H.264 decoder handles inline SPS/PPS,
	// so retry those as `avc1.*`.
	const codecs = [config.codec];
	if (config.codec.startsWith("avc3.")) codecs.push(`avc1.${config.codec.slice("avc3.".length)}`);

	for (const codec of codecs) {
		const { supported } = await VideoDecoder.isConfigSupported({
			codec,
			description: resolved.description,
			...displayAspect(config),
			optimizeForLatency: config.optimizeForLatency ?? true,
			hardwareAcceleration: hardwareAcceleration(config),
		});
		if (supported) return codec;
	}
	return undefined;
}
