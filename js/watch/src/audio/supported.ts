import * as Browser from "@moq/browser";
import * as Catalog from "@moq/hang/catalog";
import { hosted } from "../assets.ts";
import { resolveDescription } from "../container.ts";
import { decoderDescription } from "./config.ts";

/** The codec accepted by the audio decoder, or undefined when unsupported. */
export async function accepted(config: Catalog.AudioConfig): Promise<string | undefined> {
	const resolved = await resolveDescription(config, "audio");
	if (!resolved) return undefined;

	// Opus only runs at its native rates, so a catalog advertising anything else is wrong and Safari
	// refuses to decode it. Warn rather than reject: Chrome and Firefox ignore the configured rate and
	// play these streams fine, so rejecting would silence them for a publisher they handle today.
	if (config.codec === "opus" && !Catalog.Opus.supportsRate(config.sampleRate)) {
		console.warn(`audio: opus advertised at ${config.sampleRate}Hz, which some browsers cannot decode`);
	}

	// Install the WebCodecs polyfill before probing, since playback would decode through it where
	// AudioDecoder is missing (Node, Bun, older browsers). Loads nothing where WebCodecs audio is native.
	await Browser.Libav.polyfill(hosted.url);
	const res = await AudioDecoder.isConfigSupported({
		...config,
		description: decoderDescription(config.codec, resolved.description),
	});
	return res.supported ? config.codec : undefined;
}
