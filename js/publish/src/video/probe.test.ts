import { expect, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { FakeVideoFrame, stubGlobals } from "@moq/common/media.test";
import { Effect, Signal } from "@moq/signals";
import { H264, probeEncoder } from "./probe.ts";
import { probeScale } from "./quantizer.ts";

for (const stage of ["support", "flush"] as const) {
	test(`teardown as quantizer ${stage} resolves stops the probe before it uses a closed encoder`, async () => {
		onTestFinished(new Manual().install().close);
		const enabled = new Signal(true);
		const support = Promise.withResolvers<{ supported: boolean }>();
		const flush = Promise.withResolvers<void>();
		const started = Promise.withResolvers<void>();
		let encoders = 0;
		class Encoder {
			state: CodecState = "unconfigured";
			constructor() {
				encoders++;
			}
			static isConfigSupported() {
				started.resolve();
				return support.promise;
			}
			configure() {
				if (this.state === "closed") throw new DOMException("configure after close", "InvalidStateError");
				this.state = "configured";
			}
			encode() {
				if (this.state === "closed") throw new DOMException("encode after close", "InvalidStateError");
			}
			flush() {
				started.resolve();
				return flush.promise;
			}
			close() {
				this.state = "closed";
			}
		}
		using _globals = stubGlobals({ VideoEncoder: Encoder, VideoFrame: FakeVideoFrame });
		const config = { codec: H264[0], width: 320, height: 240, framerate: 30, bitrate: 1_000_000 };
		const result = Promise.withResolvers<unknown>();
		const effect = new Effect((run) => {
			if (!run.get(enabled)) return;
			run.spawn(async () => {
				const probe = stage === "support" ? probeEncoder(config, run) : probeScale(config, "avc", run);
				await probe.then(result.resolve, result.reject);
			});
		});
		try {
			await started.promise;
			if (stage === "support") support.resolve({ supported: true });
			else flush.resolve();
			enabled.set(false);

			expect(await result.promise).toBeUndefined();
			expect(encoders).toBe(stage === "support" ? 0 : 1);
		} finally {
			effect.close();
		}
	});
}
