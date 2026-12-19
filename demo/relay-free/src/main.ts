import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import * as Watch from "@moq/watch";

type Input = {
	sequence: number;
	keys: string[];
	pointer: [number, number];
};

type ProducerTiming = {
	sequence: number;
	timestampUs: number;
	waitMs: number;
	sceneMs: number;
	encodeMs: number;
	rttMs: number | null;
};

type TimingSnapshot = {
	frames: ProducerTiming[];
	video?: { width: number; height: number; targetFps: number; generatedFps: number | null };
};

function remember<T>(samples: Map<number, T>, key: number, value: T) {
	samples.set(key, value);
	if (samples.size <= 256) return;
	const oldest = samples.keys().next();
	if (!oldest.done) samples.delete(oldest.value);
}

function requiredElement<T extends HTMLElement>(id: string): T {
	const element = document.querySelector<T>(`#${id}`);
	if (!element) throw new Error(`Missing element #${id}`);
	return element;
}

function showTime(id: string, value?: number | null) {
	requiredElement(id).textContent = value == null ? "-" : `${value.toFixed(1)} ms`;
}

const canvas = requiredElement<HTMLCanvasElement>("view");
const status = requiredElement("status");
const videoInfo = requiredElement("video-info");
const latency = requiredElement<HTMLOutputElement>("latency");
const timingStatus = requiredElement("timing-status");
const keys = new Set<string>();
const controls = new Set(["KeyW", "KeyA", "KeyS", "KeyD", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"]);

async function main() {
	const context = canvas.getContext("2d", { alpha: false, willReadFrequently: true });
	if (!context) throw new Error("Canvas 2D is unavailable");
	const url = new URL(new URLSearchParams(location.search).get("producer") ?? "http://127.0.0.1:4444");
	// The smoke test varies the port. Keep controls on the Rust producer's loopback address.
	if (url.protocol !== "http:" || url.hostname !== "127.0.0.1" || url.href !== `${url.origin}/`) {
		throw new Error("The producer must use http://127.0.0.1 with an explicit port.");
	}
	// URL normalizes :80 away, so the HTTPS upgrade would silently switch to 443.
	if (!url.port) throw new Error("Producer port 80 is not supported.");
	const outgoing = new Moq.Origin.Producer();
	const incoming = new Moq.Origin.Producer();
	const route = outgoing.route(Moq.Path.from("viewer/relay-free"));
	const track = route.broadcast.createTrack("control", { timescale: Moq.Time.Timescale.MICRO });
	if (!track) throw new Error("Could not create the control track");
	const producer = new Json.Snapshot.Producer<Input>({ track, deltas: false });
	const connection = await Moq.Connection.connect({
		url,
		publish: outgoing.consume(),
		consume: incoming,
		websocket: { enabled: false },
	}).catch((cause: unknown) => {
		const detail = cause instanceof Error ? cause.message : String(cause);
		const hint =
			url.port === "4444"
				? "Check that the producer is running."
				: "Check the producer port. Browsers block some ports. Try the default port 4444 on both sides.";
		throw new Error(`Could not connect to ${url.origin}. ${hint} (${detail})`, { cause });
	});
	const decodeTiming = new Map<number, Watch.Video.FrameTiming>();
	const producerTiming = new Map<number, ProducerTiming>();
	const player = new Watch.Player({
		origin: incoming,
		name: Moq.Path.from("world.hang"),
		delay: "instant",
		video: { canvas, backend: "2d", visible: "always", measureTiming: true },
	});

	const stopDecodeTiming = player.video.out.frameTiming.subscribe((sample) => {
		if (sample) remember(decodeTiming, sample.timestamp.asMicros(), sample);
	});

	let ready = false;
	const playbackErrors = [player.video.source.out.error, player.video.out.error, player.renderer.out.error];
	const updateStatus = () => {
		const error = playbackErrors.map((signal) => signal.peek()).find((error) => error !== undefined);
		status.textContent = error ? error.message : ready ? "Connected" : "Connecting…";
	};
	const stopPlaybackErrors = playbackErrors.map((signal) => signal.watch(updateStatus));

	const events = new AbortController();
	const pending = new Map<number, number>();
	let sequence = 0;
	let pointerX = 0;
	let pointerY = 0;
	let lastSample = 0;
	let lastSentMicros = 0;
	let measured: { sequence: number; timestamp: number; totalMs: number; browserMs?: number } | undefined;
	let timingTrack: Json.Snapshot.Consumer<TimingSnapshot> | undefined;

	const showProducerTiming = () => {
		const sample = measured && producerTiming.get(measured.timestamp);
		const match = sample && sample.sequence === measured?.sequence ? sample : undefined;
		showTime("frame-wait", match?.waitMs);
		showTime("scene-time", match?.sceneMs);
		showTime("encode-time", match?.encodeMs);
		showTime("rtt", match?.rttMs);
		showTime(
			"residual",
			measured && measured.browserMs !== undefined && match?.rttMs != null
				? measured.totalMs - (match.waitMs + match.sceneMs + match.encodeMs + match.rttMs + measured.browserMs)
				: undefined,
		);
		const panel = requiredElement("timings");
		if (match) panel.dataset.sequence = String(match.sequence);
		else delete panel.dataset.sequence;
	};

	const stopTiming = player.broadcast.out.active.subscribe((broadcast) => {
		timingStatus.hidden = true;
		videoInfo.hidden = true;
		timingTrack?.close();
		timingTrack = undefined;
		if (!broadcast) return;
		const track = new Json.Snapshot.Consumer<TimingSnapshot>({ track: broadcast.track("frame-timing") });
		timingTrack = track;
		void (async () => {
			for (;;) {
				const sample = await track.next();
				if (timingTrack !== track) return;
				if (!sample) return;
				if (!Array.isArray(sample.value?.frames)) {
					timingStatus.hidden = false;
					return;
				}
				const video = sample.value.video;
				if (video) {
					const generated = video.generatedFps?.toFixed(1) ?? "-";
					videoInfo.textContent = `${video.width} × ${video.height} · ${video.targetFps} fps target · ${generated} fps generated`;
					videoInfo.hidden = false;
				}
				for (const frame of sample.value.frames) remember(producerTiming, frame.timestampUs, frame);
				if (measured && producerTiming.has(measured.timestamp)) showProducerTiming();
			}
		})()
			.catch((error) => {
				if (timingTrack !== track) return;
				timingStatus.hidden = false;
				console.debug("Frame timing unavailable", error);
			})
			.finally(() => track.close());
	});

	const send = (event?: Event) => {
		sequence += 1;
		if (event) remember(pending, sequence, event.timeStamp);
		lastSentMicros = Math.max(lastSentMicros + 1, Math.round(performance.now() * 1000));
		producer.update(
			{ sequence, keys: [...keys], pointer: [pointerX, pointerY] },
			Moq.Time.Timestamp.fromMicros(lastSentMicros),
		);
	};

	const stopWatching = player.renderer.out.timestamp.subscribe((timestamp) => {
		if (!timestamp) return;
		if (!ready) {
			ready = true;
			updateStatus();
		}
		const paintedAt = Watch.Clock.now();
		const applied = readMarker(context);
		if (applied === undefined || applied <= lastSample) return;
		lastSample = applied;
		const sentAt = pending.get(applied);
		if (sentAt !== undefined) {
			const totalMs = paintedAt.since(Watch.Clock.Instant.ZERO).asMillis() - sentAt;
			latency.value = `${totalMs.toFixed(1)} ms`;
			latency.dataset.sequence = String(applied);
			const timestampUs = timestamp.asMicros();
			const timing = decodeTiming.get(timestampUs);
			const bufferMs = timing?.submitted.since(timing.arrived).add(timing.ready.since(timing.decoded)).asMillis();
			const decodeMs = timing?.decoded.since(timing.submitted).asMillis();
			const renderMs = timing && paintedAt.since(timing.ready).asMillis();
			showTime("buffer-time", bufferMs);
			showTime("decode-time", decodeMs);
			showTime("render-time", renderMs);
			measured = {
				sequence: applied,
				timestamp: timestampUs,
				totalMs,
				browserMs:
					bufferMs !== undefined && decodeMs !== undefined && renderMs !== undefined
						? bufferMs + decodeMs + renderMs
						: undefined,
			};
			showProducerTiming();
		}
		for (const earlier of pending.keys()) {
			if (earlier > applied) break;
			pending.delete(earlier);
		}
	});

	const { signal } = events;
	canvas.addEventListener(
		"keydown",
		(event) => {
			if (!controls.has(event.code)) return;
			event.preventDefault();
			if (keys.has(event.code)) return;
			keys.add(event.code);
			send(event);
		},
		{ signal },
	);
	canvas.addEventListener(
		"keyup",
		(event) => {
			if (keys.delete(event.code)) send();
		},
		{ signal },
	);
	canvas.addEventListener(
		"pointerdown",
		(event) => {
			canvas.focus();
			canvas.setPointerCapture(event.pointerId);
		},
		{ signal },
	);
	canvas.addEventListener(
		"pointermove",
		(event) => {
			if (event.buttons !== 1 || !canvas.hasPointerCapture(event.pointerId)) return;
			if (!event.movementX && !event.movementY) return;
			pointerX += Math.round(event.movementX);
			pointerY += Math.round(event.movementY);
			send(event);
		},
		{ signal },
	);
	canvas.addEventListener(
		"blur",
		() => {
			if (!keys.size) return;
			keys.clear();
			send();
		},
		{ signal },
	);

	const cleanup = () => {
		events.abort();
		stopTiming();
		const track = timingTrack;
		timingTrack = undefined;
		track?.close();
		stopWatching();
		stopDecodeTiming();
		for (const stop of stopPlaybackErrors) stop();
		player.close();
		outgoing.close();
		incoming.close();
	};
	window.addEventListener("pagehide", () => void connection.close(), { signal });
	try {
		await connection.closed;
		status.textContent = "Disconnected";
	} finally {
		cleanup();
	}
}

function readMarker(context: CanvasRenderingContext2D): number | undefined {
	const cell = 6;
	const columns = 17;
	const width = cell * columns;
	const { data } = context.getImageData(0, 0, width, cell * 2);
	const intensity = (index: number) => {
		const x = (index % columns) * cell + 3;
		const y = Math.floor(index / columns) * cell + 3;
		return data[(y * width + x) * 4];
	};
	if (intensity(0) < 190 || intensity(1) > 65) return;
	let decoded = 0;
	for (let bit = 0; bit < 32; bit += 1) {
		if (intensity(bit + 2) > 128) decoded += 2 ** bit;
	}
	return decoded;
}

void main().catch((error: unknown) => {
	status.textContent = error instanceof Error ? error.message : String(error);
});
