import { formatBitrate, formatFps, formatHz, formatMillis, graph, statCard, statLine } from "@moq/browser/ui";
import * as DOM from "@moq/browser/ui/dom";
import type { Effect, Getter } from "@moq/signals";
import type MoqWatch from "../element.ts";
import type { PlayerQuality, PlayerQualityEvidence } from "../quality.ts";
import { audio as audioIcon, network as networkIcon, video as videoIcon } from "./icons.ts";

function hasRenditions(catalog: { renditions?: Record<string, unknown> } | undefined): boolean {
	return Object.keys(catalog?.renditions ?? {}).length > 0;
}

interface TrackOptions {
	catalog: Getter<{ renditions?: Record<string, unknown>; display?: { width: number; height: number } } | undefined>;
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

/** The Stats tab, driven entirely by the player's canonical quality snapshot. */
export function statsTab(parent: Effect, watch: MoqWatch): HTMLElement {
	const container = DOM.create("div", { className: "tab-body stats" });

	const videoCard = statCard("video", "Video", videoIcon);
	const vRes = statLine(videoCard.grid, "Resolution");
	const vCodec = statLine(videoCard.grid, "Codec");
	const vLate = statLine(videoCard.grid, "Late frames");
	const vStalls = statLine(videoCard.grid, "Stalls");
	const vHealth = statLine(videoCard.grid, "Rendition health");
	const vEvidence = statLine(videoCard.grid, "Rendition evidence");
	const vBitrateGraph = graph(parent, "Bitrate", { color: "#a855f7", format: formatBitrate });
	const vFpsGraph = graph(parent, "Frame rate", { color: "#facc15", format: formatFps });
	videoCard.el.append(vBitrateGraph.el, vFpsGraph.el);
	track(parent, videoCard, { catalog: watch.video.source.out.catalog, flag: watch.controls.paused, label: "paused" });

	const audioCard = statCard("audio", "Audio", audioIcon);
	const aCodec = statLine(audioCard.grid, "Codec");
	const aRate = statLine(audioCard.grid, "Sample rate");
	const aChannels = statLine(audioCard.grid, "Channels");
	const aBitrate = statLine(audioCard.grid, "Bitrate");
	const aUnderruns = statLine(audioCard.grid, "Underruns");
	const aSkips = statLine(audioCard.grid, "Skips");
	const aLate = statLine(audioCard.grid, "Late frames");
	const aHealth = statLine(audioCard.grid, "Rendition health");
	const aEvidence = statLine(audioCard.grid, "Rendition evidence");
	track(parent, audioCard, {
		catalog: watch.audio.source.out.catalog,
		flag: watch.controls.audio.muted,
		label: "muted",
	});

	const netCard = statCard("network", "Network", networkIcon);
	const nMax = statLine(netCard.grid, "Estimated max");
	const nActual = statLine(netCard.grid, "Actual");
	const nRtt = statLine(netCard.grid, "Round trip");
	const nHealth = statLine(netCard.grid, "Viewer health");
	const nEvidence = statLine(netCard.grid, "Transport evidence");
	const nRttGraph = graph(parent, "Round trip", { color: "#00dfff", format: (v) => formatMillis(v) });
	netCard.el.append(nRttGraph.el);
	for (const evidence of [vEvidence, aEvidence, nEvidence]) {
		evidence.style.whiteSpace = "normal";
		evidence.style.overflow = "visible";
		evidence.style.textOverflow = "clip";
		evidence.style.textAlign = "left";
	}

	container.append(videoCard.el, audioCard.el, netCard.el);

	parent.run((effect) => {
		const quality = effect.get(watch.out.quality);
		const video = quality.video;
		const audio = quality.audio;
		const transport = quality.transport;
		const videoCatalog = effect.get(watch.video.source.out.catalog);
		const audioBlocked = effect.get(watch.audio.out.blocked);
		const audioStalled = effect.get(watch.audio.out.stalled);

		const width = video?.width ?? videoCatalog?.display?.width;
		const height = video?.height ?? videoCatalog?.display?.height;
		vRes.textContent = width && height ? `${width}×${height}` : "-";
		vCodec.textContent = video?.codec ?? "-";
		vLate.textContent = video ? `${video.late}` : "-";
		vStalls.textContent = video ? `${video.stalls} (${formatMillis(video.stalledMs)})` : "-";
		vHealth.textContent = video ? renditionVerdict(quality, video.rendition) : "-";
		vEvidence.textContent = video ? formatRenditionEvidence(quality.evidence.renditions, video.rendition) : "-";

		aCodec.textContent = audio?.codec ?? "-";
		aRate.textContent = audio?.sampleRate ? formatHz(audio.sampleRate) : "-";
		aChannels.textContent = audio?.channels ? `${audio.channels}` : "-";
		aBitrate.textContent = audio?.bitrateBps === undefined ? "-" : formatBitrate(audio.bitrateBps);
		aUnderruns.textContent = audio
			? `${audio.underruns}${audioBlocked ? " (blocked)" : audioStalled ? " (buffering)" : ""}`
			: "-";
		aSkips.textContent = audio ? `${audio.skips}` : "-";
		aLate.textContent = audio ? `${audio.late}` : "-";
		aHealth.textContent = audio ? renditionVerdict(quality, audio.rendition) : "-";
		aEvidence.textContent = audio ? formatRenditionEvidence(quality.evidence.renditions, audio.rendition) : "-";

		nMax.textContent = transport?.estimatedRecvBps === undefined ? "-" : formatBitrate(transport.estimatedRecvBps);
		const actual = (video?.bitrateBps ?? 0) + (audio?.bitrateBps ?? 0);
		nActual.textContent =
			video?.bitrateBps !== undefined || audio?.bitrateBps !== undefined ? formatBitrate(actual) : "-";
		nRtt.textContent = transport?.rttMs === undefined ? "-" : formatMillis(transport.rttMs);
		nHealth.textContent = quality.verdict;
		nEvidence.textContent = formatEvidence(quality.evidence.transport, "transport");

		// Quality reports arrive once per second even when all values are unchanged. Use
		// that existing cadence for graph history so a stall still scrolls as zero without
		// introducing another timer loop in the Stats tab.
		vBitrateGraph.push(video?.bitrateBps);
		vFpsGraph.push(video?.fps);
		nRttGraph.push(transport?.rttMs);
	});

	return container;
}

function formatEvidence(evidence: PlayerQualityEvidence["transport"], label: string): string {
	const items = evidence.map((item) => `${label} ${item.input}=${formatEvidenceValue(item.value)} ${item.verdict}`);
	return items.length === 0 ? "-" : items.join(", ");
}

// A catalog may name a rendition after an Object.prototype member, such as `toString`.
function evidenceOf(
	renditions: PlayerQualityEvidence["renditions"],
	id: string | undefined,
): PlayerQualityEvidence["transport"] {
	return id !== undefined && Object.hasOwn(renditions, id) ? renditions[id] : [];
}

function renditionVerdict(quality: PlayerQuality, rendition: string | undefined): PlayerQuality["verdict"] {
	if (rendition === undefined) return "unknown";
	return worstVerdict(evidenceOf(quality.evidence.renditions, rendition));
}

function formatRenditionEvidence(
	renditions: PlayerQualityEvidence["renditions"],
	selected: string | undefined,
): string {
	const items = evidenceOf(renditions, selected).map(
		(item) => `${selected} ${item.input}=${formatEvidenceValue(item.value)} ${item.verdict}`,
	);
	for (const [rendition, evidence] of Object.entries(renditions)) {
		if (rendition === selected) continue;
		for (const item of evidence) {
			if (item.verdict === "healthy") continue;
			items.push(`affected ${rendition} ${item.input}=${formatEvidenceValue(item.value)} ${item.verdict}`);
		}
	}
	return items.length === 0 ? "-" : items.join(", ");
}

function worstVerdict(evidence: PlayerQualityEvidence["transport"]): PlayerQuality["verdict"] {
	const severity: Record<PlayerQuality["verdict"], number> = { unknown: 0, healthy: 1, degraded: 2, unhealthy: 3 };
	return evidence.reduce<PlayerQuality["verdict"]>(
		(worst, item) => (severity[item.verdict] > severity[worst] ? item.verdict : worst),
		"unknown",
	);
}

function formatEvidenceValue(value: number | undefined): string {
	return value === undefined ? "-" : Number.isInteger(value) ? `${value}` : value.toFixed(3);
}
