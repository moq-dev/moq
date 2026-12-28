import { formatBitrate, formatFps, formatHz, formatMillis, graph, statCard, statLine } from "@moq/browser/ui";
import * as DOM from "@moq/browser/ui/dom";
import { Duration, Instant, now } from "@moq/clock";
import type { Effect, Getter } from "@moq/signals";
import type MoqWatch from "../element.ts";
import { audio as audioIcon, network as networkIcon, video as videoIcon } from "./icons.ts";

const POLL = Duration.millis(250);

/** Bitrate from a byte counter, sampled across an interval. */
function rate(prev: { bytes: number; when: number }, bytes: number, now: number): number | undefined {
	if (prev.bytes <= 0) return undefined;
	const elapsed = now - prev.when;
	const delta = bytes - prev.bytes;
	if (delta <= 0 || elapsed <= 0) return undefined;
	// bytes → bits (*8); elapsed is ms, so *1000/elapsed gives a per-second rate.
	return delta * 8 * (1000 / elapsed);
}

function hasRenditions(catalog: { renditions?: Record<string, unknown> } | undefined): boolean {
	return Object.keys(catalog?.renditions ?? {}).length > 0;
}

interface TrackOptions {
	// Hide the card entirely when this catalog has no renditions.
	catalog: Getter<{ renditions?: Record<string, unknown> } | undefined>;
	// Show the status pill when this is true (e.g. muted / paused).
	flag: Getter<boolean>;
	label: string;
}

/** Hide a card when its media isn't in the catalog; show a status pill otherwise. */
function track(parent: Effect, card: { el: HTMLElement; status: HTMLElement }, opts: TrackOptions) {
	card.status.textContent = opts.label;
	parent.run((effect) => {
		const present = hasRenditions(effect.get(opts.catalog));
		card.el.style.display = present ? "" : "none";
		card.status.style.display = present && effect.get(opts.flag) ? "" : "none";
	});
}

/** The Stats tab: live codec/network detail plus rolling graphs. */
export function statsTab(parent: Effect, watch: MoqWatch): HTMLElement {
	const container = DOM.create("div", { className: "tab-body stats" });
	parent.run((effect) => effect.cleanup(effect.get(watch.out.connection).probe.subscribe(() => {})));

	// Video card: static detail as rows, live bitrate/fps as graphs (no duplicate rows).
	const videoCard = statCard("video", "Video", videoIcon);
	const vRes = statLine(videoCard.grid, "Resolution");
	const vCodec = statLine(videoCard.grid, "Codec");
	// The same decoder counters the viewer's feedback reports.
	const vLate = statLine(videoCard.grid, "Late frames");
	const vStalls = statLine(videoCard.grid, "Stalls");
	const vBitrateGraph = graph(parent, "Bitrate", { color: "#a855f7", format: formatBitrate });
	const vFpsGraph = graph(parent, "Frame rate", { color: "#facc15", format: formatFps });
	videoCard.el.append(vBitrateGraph.el, vFpsGraph.el);
	track(parent, videoCard, {
		catalog: watch.video.source.out.catalog,
		flag: watch.controls.paused,
		label: "paused",
	});

	// Audio card.
	const audioCard = statCard("audio", "Audio", audioIcon);
	const aCodec = statLine(audioCard.grid, "Codec");
	const aRate2 = statLine(audioCard.grid, "Sample rate");
	const aChannels = statLine(audioCard.grid, "Channels");
	const aBitrate = statLine(audioCard.grid, "Bitrate");
	const aUnderruns = statLine(audioCard.grid, "Underruns");
	const aSkips = statLine(audioCard.grid, "Skips");
	const aLate = statLine(audioCard.grid, "Late frames");
	track(parent, audioCard, {
		catalog: watch.audio.source.out.catalog,
		flag: watch.controls.audio.muted,
		label: "muted",
	});

	// Network card: congestion-control estimate vs. the bitrate we actually pull.
	const netCard = statCard("network", "Network", networkIcon);
	const nMax = statLine(netCard.grid, "Estimated max");
	const nActual = statLine(netCard.grid, "Actual");
	const nRttGraph = graph(parent, "Round trip", { color: "#00dfff", format: (v) => formatMillis(v) });
	netCard.el.append(nRttGraph.el);

	container.append(videoCard.el, audioCard.el, netCard.el);

	// Monotonic milliseconds.
	const at = () => now().since(Instant.ZERO).asMillis();
	let vPrev = { frames: 0, bytes: 0, when: at() };
	let aPrev = { bytes: 0, when: at() };

	parent.interval(() => {
		const now = at();

		// Video. Resolution comes from the active rendition (catalog.display is optional).
		const vConf = watch.video.source.out.config.peek();
		const vCat = watch.video.source.out.catalog.peek();
		const vStats = watch.video.out.stats.peek();
		const w = vConf?.codedWidth ?? vCat?.display?.width;
		const h = vConf?.codedHeight ?? vCat?.display?.height;
		vRes.textContent = w && h ? `${w}×${h}` : "-";
		vCodec.textContent = vConf?.codec ?? "-";

		let fps: number | undefined;
		if (vStats && vPrev.frames > 0) {
			const elapsed = now - vPrev.when;
			const delta = vStats.frames - vPrev.frames;
			if (delta > 0 && elapsed > 0) fps = delta / (elapsed / 1000);
		}
		const vBitrate = vStats ? rate(vPrev, vStats.bytes, now) : undefined;
		vBitrateGraph.push(vBitrate);
		vFpsGraph.push(fps);
		if (vStats) vPrev = { frames: vStats.frames, bytes: vStats.bytes, when: now };
		vLate.textContent = vStats ? `${vStats.late}` : "-";
		vStalls.textContent = vStats ? `${vStats.stalls} (${formatMillis(vStats.stalled.asMillis())})` : "-";

		// Audio.
		const aConf = watch.audio.source.out.config.peek();
		const aStats = watch.audio.out.stats.peek();
		aCodec.textContent = aConf?.codec ?? "-";
		aRate2.textContent = aConf?.sampleRate ? formatHz(aConf.sampleRate) : "-";
		aChannels.textContent = aConf?.numberOfChannels ? `${aConf.numberOfChannels}` : "-";
		const aBitrate2 = aStats ? rate(aPrev, aStats.bytes, now) : undefined;
		aBitrate.textContent = aBitrate2 !== undefined ? formatBitrate(aBitrate2) : "-";
		if (aStats) aPrev = { bytes: aStats.bytes, when: now };

		// A non-zero count means the target is below what arrivals actually need.
		const aUnder = aStats?.underruns ?? 0;
		if (watch.audio.out.blocked.peek()) aUnderruns.textContent = `${aUnder} (blocked)`;
		else aUnderruns.textContent = watch.audio.out.stalled.peek() ? `${aUnder} (buffering)` : `${aUnder}`;
		// Each one dropped buffered audio, too far above the target to stretch back onto it.
		aSkips.textContent = aStats ? `${aStats.skips}` : "-";
		aLate.textContent = aStats ? `${aStats.late}` : "-";

		// Network. "Estimated max" is the congestion controller / PROBE estimate;
		// "Actual" is the goodput we measure from the video + audio byte counters.
		const probe = watch.connection.probe.peek();
		const estimate = probe?.estimatedRecvRate;
		nMax.textContent = estimate ? formatBitrate(estimate) : "-";
		const actual =
			vBitrate !== undefined || aBitrate2 !== undefined ? (vBitrate ?? 0) + (aBitrate2 ?? 0) : undefined;
		nActual.textContent = actual !== undefined ? formatBitrate(actual) : "-";
		const rtt = probe?.rtt;
		nRttGraph.push(rtt !== undefined && !rtt.isZero() ? rtt.asMillis() : undefined);
	}, POLL);

	return container;
}
