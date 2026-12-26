import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import { base64ToBytes } from "./base64.ts";

type Config = Catalog.AudioConfig | Catalog.VideoConfig;
type Media = "audio" | "video";
type Description = { description: Uint8Array | undefined };

/** @internal Resolve the demuxer and its codec description together, before opening a decoder. */
export async function resolveContainer(
	config: Config,
	media: Media,
	abort?: AbortSignal,
): Promise<(Description & { format: Container.Format }) | undefined> {
	const { container } = config;
	if (!Catalog.containerSupported(container)) {
		const kind = container.kind === "unknown" ? container.raw.kind : container.kind;
		console.warn(`${media}: ignoring rendition with unknown container: ${kind}`);
		return undefined;
	}

	let format: Container.Format;
	let description: Uint8Array | undefined;
	switch (container.kind) {
		case "cmaf": {
			// Even with a catalog description the demuxer needs the init's timescale and sample defaults.
			const Cmaf = await import("@moq/hang/cmaf");
			if (abort?.aborted) return undefined;
			const init = Cmaf.decodeInitSegment(base64ToBytes(container.init));
			format = new Cmaf.Format(init);
			description = init.description;
			break;
		}
		case "loc":
			format = media === "video" ? new Container.Loc.Format("video") : new Container.Loc.Format(config);
			break;
		case "raw":
			format = new Container.Raw.Format(config);
			break;
		case "cts":
			format = new Container.Cts.Format(config);
			break;
		case "legacy":
			format = new Container.Legacy.Format(config);
			break;
		default:
			return undefined;
	}
	if (config.description) description = Catalog.Hex.toBytes(config.description);
	return { format, description };
}

/** @internal A probe skips a malformed rendition. A valid one may have no description. */
export async function resolveDescription(config: Config, media: Media): Promise<Description | undefined> {
	try {
		return await resolveContainer(config, media);
	} catch (err) {
		if (config.container.kind !== "cmaf") throw err;
		console.warn(`${media}: malformed CMAF init segment for codec ${config.codec}`, err);
		return undefined;
	}
}
