/** Play the pruned recording served by moq-archive's dvr_interop test. */
import { mock } from "bun:test";
import assert from "node:assert/strict";
import { Duration } from "../../js/clock/src/index.ts";
import * as Catalog from "../../js/hang/src/catalog/index.ts";
import { Connection, Origin, Path } from "../../js/net/src/index.ts";
import { ALPN_07 } from "../../js/net/src/lite/version.ts";
import { manual } from "../../js/net/src/mock.ts";
import { browser, DECODE, QUANTUM_MS, RATE } from "../../js/watch/src/playback.test-util.ts";
import { waitFor } from "../../js/watch/src/wait-for.test-util.ts";

// Reserve stdout for the signal that lets Rust append and seal the growing archive.
console.debug = console.error;
mock.module("../../js/watch/src/audio/render-worklet.ts?worklet", () => ({ default: async () => "blob:render" }));
const { Player } = await import("../../js/watch/src/player.ts");
const FRAME = 40;
const GOP = 1000;
const archive = process.argv[2];

using clock = manual();
clock.jump(Duration.secs(1));
using device = browser(undefined);
const origin = new Origin.Producer();
const session = await Connection.connect({ url: new URL(archive), versions: [ALPN_07], consume: origin });
const player = new Player({
	origin,
	name: Path.from("recording"),
	mode: "dvr",
	catalogFormat: "manual",
	catalog: {
		audio: {
			renditions: {
				audio: Catalog.AudioConfigSchema.parse({
					codec: "opus",
					sampleRate: RATE,
					numberOfChannels: 1,
					container: { kind: "raw" },
				}),
			},
		},
		video: {
			renditions: {
				video: Catalog.VideoConfigSchema.parse({
					codec: "avc1.640028",
					codedHeight: 1080,
					codedWidth: 1920,
					framerate: 1000 / FRAME,
					container: { kind: "raw" },
				}),
			},
		},
	},
	delay: Duration.millis(FRAME),
	lookahead: Duration.millis(460),
	video: { canvas: device.canvas, visible: "always", backend: "2d" },
});
try {
	const arrived = (start: number) =>
		Promise.all([
			waitFor(player.video.out.stats, (s) => (s?.arrival?.timestamp.asMillis() ?? 0) >= start),
			waitFor(player.audio.out.stats, (s) => (s?.arrival?.timestamp.asMillis() ?? 0) >= start),
		]);
	await arrived(3000);
	await clock.advance(Duration.millis(DECODE));
	assert.equal(device.refresh()?.timestamp, 3000 * 1000);
	assert((player.video.out.stats.peek()?.frames ?? Infinity) <= GOP / FRAME);
	process.stdout.write("playing\n");
	for (let start = 3000; start < 7000; start += GOP) {
		for (let i = 0; i * QUANTUM_MS < GOP; i++) {
			// The next group is requested half a window ahead. Wait while
			// there is still time on the manual clock to decode its keyframe.
			if (i * QUANTUM_MS === GOP - FRAME && start < 6000) await arrived(start + GOP);
			if (i % (FRAME / QUANTUM_MS) === 0) {
				assert.equal(device.refresh()?.timestamp, (start + i * QUANTUM_MS) * 1000);
			} else if (i % 3 === 0) {
				// Refresh every 8 ms, as a 120 Hz display would: the player measures the refresh interval and
				// draws 1.5 of them early, so refreshing once per picture would lead by more than a picture.
				device.refresh();
			}
			const audio = device.quantum();
			if (!i) assert(audio?.some((sample) => sample !== 0));
			await clock.advance(Duration.millis(QUANTUM_MS));
		}
		assert.equal(player.audio.out.timestamp.peek()?.asMillis(), start + GOP);
	}
	await clock.advance(Duration.millis(FRAME));
	assert(player.video.out.ended.peek());
	assert(player.audio.out.ended.peek());

	// Seek back into a group, then before the pruned opening, which plays from the oldest group.
	// Between two pictures, the one showing at the target comes first.
	for (const [target, first] of [
		[4500, 4480],
		[0, 3000],
	]) {
		const start = Math.max(target, 3000);
		player.seek(Duration.millis(target));
		// Each track probes its own way to the opening, so wait for both: the newest arrival may be one's.
		await waitFor(player.sync.out.timestamp, (at) => (at?.asMillis() ?? 0) >= first + GOP / 2);
		await waitFor(player.audio.out.buffered, (ranges) =>
			ranges.some(({ start, end }) => start.asMillis() <= first + GOP / 2 && end.asMillis() > first),
		);
		await clock.advance(Duration.millis(DECODE));
		assert.equal(player.sync.now()?.asMillis(), start);
		assert.equal(device.refresh()?.timestamp, first * 1000);
		// Real time from there on.
		await clock.advance(Duration.millis(GOP / 2));
		assert.equal(player.sync.now()?.asMillis(), start + GOP / 2);
		const shown = (device.refresh()?.timestamp ?? 0) / 1000;
		assert(shown > start + GOP / 2 - 2 * FRAME && shown <= start + GOP / 2, `showing ${shown}`);
	}
} finally {
	player.close();
	session.abort();
	origin.close();
}
