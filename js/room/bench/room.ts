import assert from "node:assert/strict";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { TRACK } from "@moq/hang/catalog";
import { Snapshot } from "@moq/json";
import { Origin, Path, Time } from "@moq/net";
import * as Chat from "../src/chat.ts";
import * as Metadata from "../src/metadata.ts";

// Bun has no Vite loader for the player's worklet. No audio is published here.
Bun.plugin({
	name: "headless",
	setup(build) {
		build.onLoad({ filter: /\?worklet$/ }, () => ({
			loader: "js",
			contents: 'export default () => { throw new Error("unexpected audio playback") }',
		}));
	},
});
const { Room } = await import("../src/room.ts");
// Watch logs every received catalog. Reserve stdout for CSV.
console.debug = () => {};

console.log("participants,events_per_second,presence_us_per_op,chat_us_per_op,churn_us_per_pair");
for (const participants of [4, 16, 64]) {
	for (const rate of [1, 4, 16]) {
		const clock = new Manual();
		const installed = clock.install();
		const origin = new Origin.Producer();
		const speaker = Path.from("speaker");
		const source = origin.route(Path.from("speaker/camera.hang")).broadcast;
		const catalogTrack = source.createTrack(TRACK);
		const previewTrack = source.createTrack(Metadata.TRACK.preview);
		assert(catalogTrack && previewTrack);
		const catalog = new Snapshot.Producer({ track: catalogTrack });
		const preview = new Snapshot.Producer({ track: previewTrack });
		catalog.update({ hang: { preview: { track: Metadata.TRACK.preview } } }, Time.Timestamp.unscaled(0n));
		const chat = Chat.Producer.create(source);
		const viewers = Array.from({ length: participants }, (_, i) => {
			const room = new Room({ origin: origin.consume(), identity: Path.from(`viewer-${i}`) });
			const broadcast = source.consume();
			return { room, broadcast, reader: Chat.Consumer.subscribe(broadcast) };
		});
		try {
			await clock.advance(Duration.millis(0));
			const remotes = viewers.map(({ room }) => {
				const remote = room.out.remotes.peek().get(speaker);
				assert(remote);
				return remote;
			});
			// Deliver the initial snapshot before measuring incremental presence updates.
			preview.update({ info: { name: "initial", typing: false } }, Time.Timestamp.unscaled(0n));
			for (const value of await Promise.all(remotes.map((remote) => remote.out.preview.changed()))) {
				assert.deepEqual(value, { name: "initial", typing: false });
			}
			let presence = 0;
			let messages = 0;
			let churn = 0;
			for (let i = 0; i < rate; i++) {
				await clock.advance(Duration.millis(1000 / rate));
				const info = { name: `speaker-${i}`, typing: i % 2 === 0 };
				const start = performance.now();
				preview.update({ info }, Time.Timestamp.unscaled(BigInt(i + 1)));
				const seen = await Promise.all(remotes.map((remote) => remote.out.preview.changed()));
				presence += performance.now() - start;
				for (const value of seen) assert.deepEqual(value, info);

				const text = `message-${i}`;
				const sent = performance.now();
				chat.send(text);
				const received = await Promise.all(viewers.map(({ reader }) => reader.next()));
				messages += performance.now() - sent;
				const expected =
					i === 0 ? { checkpoint: { index: i, records: [text] } } : { push: { index: i, value: text } };
				for (const event of received) assert.deepEqual(event?.value, expected);

				const guest = Path.from(`guest-${i}`);
				const join = performance.now();
				const route = origin.route(Path.from(`${guest}/camera.hang`));
				const joined = await Promise.all(viewers.map(({ room }) => room.out.remotes.changed()));
				churn += performance.now() - join;
				for (const roster of joined) assert.deepEqual([...roster.keys()], [speaker, guest]);
				const leave = performance.now();
				route.close();
				const left = await Promise.all(viewers.map(({ room }) => room.out.remotes.changed()));
				churn += performance.now() - leave;
				for (const roster of left) assert.deepEqual([...roster.keys()], [speaker]);
			}
			chat.close();
			for (const { reader } of viewers) assert.equal(await reader.next(), undefined);
			console.log(
				[participants, rate, (presence * 1000) / rate, (messages * 1000) / rate, (churn * 1000) / rate].join(
					",",
				),
			);
		} finally {
			for (const { room, broadcast, reader } of viewers) {
				reader.close();
				broadcast.close();
				room.close();
			}
			chat.close();
			preview.finish();
			catalog.finish();
			origin.close();
			installed.close();
		}
	}
}
