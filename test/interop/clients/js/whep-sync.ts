/** Play a WHEP URL's flashing, beeping clip in Chromium and grade what comes out: `bun whep-sync.ts ORIGIN WHEP SIZE FPS`. */
import { strict as assert } from "node:assert";
import { launch } from "./harness";

const SECONDS = 20;
// ITU-R BT.1359-1: viewers notice sound more than 45 ms early or 125 ms late.
const [EARLY, LATE] = [-45, 125];
// Chromium shows the picture at once and buffers the sound, about 140 ms late. Once sender reports
// have synced the two, it holds the picture back to match about 16 ms at a time, so a start delayed
// by a busy host takes over ten seconds to settle.
const SETTLED = 14;
// Until then, sound may be 90 ms early, as BT.1359-1 accepts, or as late as the worst once seen
// (181 ms) plus a quarter and 20 ms, as test/audio-quality budgets a lag.
const [EARLIEST, LATEST] = [-90, 246];

const [origin, whep, size, fps] = process.argv.slice(2);
assert(origin && whep && size && fps);
// Play into Chromium's own null output, since a real device adds its latency (139 ms on one desktop
// against 42 ms) to the sound alone, which no gateway can change.
const browser = await launch(["--autoplay-policy=no-user-gesture-required", "--disable-audio-output"]);
try {
	const page = await browser.newPage();
	// Navigate to a real loopback origin for local network access.
	await page.goto(`${origin}/certificate.sha256`);
	const result = await page.evaluate(
		async ({ whep, seconds }) => {
			const pc = new RTCPeerConnection();
			const receivers = ["video", "audio"].map(
				(kind) => pc.addTransceiver(kind, { direction: "recvonly" }).receiver,
			);
			await pc.setLocalDescription(await pc.createOffer());
			while (pc.iceGatheringState !== "complete")
				await new Promise((resolve) => pc.addEventListener("icegatheringstatechange", resolve, { once: true }));
			const response = await fetch(whep, {
				method: "POST",
				headers: { "Content-Type": "application/sdp" },
				body: pc.localDescription?.sdp,
			});
			const sdp = await response.text();
			if (response.status !== 201) throw new Error(`${whep}: ${response.status} ${sdp}`);
			await pc.setRemoteDescription({ type: "answer", sdp });

			// One stream, so the element keeps its picture in time with its sound.
			const stream = new MediaStream(receivers.map((receiver) => receiver.track));
			const video = document.createElement("video");
			// Heard by nobody: the browser has no audio output.
			video.muted = false;
			video.srcObject = stream;
			await video.play();

			const [flashes, beeps]: [number[], number[]] = [[], []];
			const rising = (into: number[]) => {
				let above = true; // A mark already under way has no known start.
				return (at: number, marked: boolean) => {
					if (marked && !above) into.push(at);
					above = marked;
				};
			};

			const flash = rising(flashes);
			const canvas = new OffscreenCanvas(1, 1).getContext("2d", { willReadFrequently: true });
			if (!canvas) throw new Error("no 2D canvas");
			const onFrame: VideoFrameRequestCallback = (_, { expectedDisplayTime }) => {
				// The corner is a dark part of the test card except during a flash.
				canvas.drawImage(video, 0, 0, 1, 1);
				const [r = 0, g = 0, b = 0] = canvas.getImageData(0, 0, 1, 1).data;
				flash(expectedDisplayTime, Math.min(r, g, b) > 200);
				video.requestVideoFrameCallback(onFrame);
			};
			video.requestVideoFrameCallback(onFrame);

			const beep = rising(beeps);
			const context = new AudioContext();
			const analyser = new AnalyserNode(context, { fftSize: 256 });
			context.createMediaStreamSource(stream).connect(analyser);
			const samples = new Float32Array(analyser.fftSize);
			const timer = setInterval(() => {
				analyser.getFloatTimeDomainData(samples);
				const latency = (context.baseLatency + context.outputLatency) * 1000;
				beep(
					performance.now() + latency,
					samples.some((sample) => Math.abs(sample) > 0.1),
				);
			}, 4);

			await new Promise((resolve) => setTimeout(resolve, seconds * 1000));
			clearInterval(timer);
			const end = performance.now();
			const stats = [...(await pc.getStats()).values()];
			const inbound = (kind: string) => {
				const rtp = stats.find((s) => s.type === "inbound-rtp" && s.kind === kind);
				return { ...rtp, codec: stats.find((s) => s.id === rtp?.codecId)?.mimeType };
			};
			pc.close();
			// The last flash's beep may still be on its way.
			return {
				video: inbound("video"),
				audio: inbound("audio"),
				flashes: flashes.filter((at) => at < end - 500),
				beeps,
			};
		},
		{ whep, seconds: SECONDS },
	);
	const { video, audio, flashes, beeps } = result;
	const offsets = flashes
		.map((flash) =>
			beeps.map((beep) => beep - flash).reduce((a, b) => (Math.abs(a) < Math.abs(b) ? a : b), Infinity),
		)
		.map(Math.round);
	console.log(
		`${video.codec} ${video.frameWidth}x${video.frameHeight}, ${video.framesDecoded} frames in ${SECONDS} s`,
	);
	console.log(`${audio.codec}, ${audio.concealedSamples} of ${audio.totalSamplesReceived} samples concealed`);
	console.log(`audio against video: ${offsets.join(" ")} ms`);
	assert.equal(video.codec, "video/H264");
	assert.equal(audio.codec, "audio/opus");
	assert.equal(`${video.frameWidth}x${video.frameHeight}`, size);
	assert.ok(video.framesDecoded >= (SECONDS - 1) * Number(fps), "video ran at its frame rate");
	assert.ok(offsets.length >= SECONDS - 3, `only ${offsets.length} flashes`);
	const within = (from: number, to: number | undefined, early: number, late: number) =>
		offsets.slice(from, to).every((offset) => offset >= early && offset <= late);
	assert.ok(within(3, SETTLED, EARLIEST, LATEST), "audio stays near the picture while they sync");
	assert.ok(within(SETTLED, undefined, EARLY, LATE), "audio stays in time with the picture");
} finally {
	await browser.close();
}
