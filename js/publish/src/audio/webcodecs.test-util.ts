// Bun ships no WebCodecs, so audio tests feed the encoder these stand-ins. Each carries its first
// channel's samples in the clear, so a test can follow PCM through a fake codec.

/** An {@link AudioData} holding its first channel's samples, the only plane a fake codec reads. */
export class FakeAudioData implements AudioData {
	readonly format: AudioSampleFormat | null;
	readonly sampleRate: number;
	readonly numberOfChannels: number;
	readonly numberOfFrames: number;
	readonly timestamp: number;
	/** The first channel, zeros when the init carried no float samples. */
	readonly samples: Float32Array<ArrayBuffer>;

	constructor(init: AudioDataInit) {
		this.format = init.format;
		this.sampleRate = init.sampleRate;
		this.numberOfChannels = init.numberOfChannels;
		this.numberOfFrames = init.numberOfFrames;
		// WebIDL's `long long` conversion truncates a fractional timestamp.
		this.timestamp = Math.trunc(init.timestamp);
		this.samples =
			init.data instanceof Float32Array
				? init.data.slice(0, init.numberOfFrames)
				: new Float32Array(init.numberOfFrames);
	}

	get duration(): number {
		return (this.numberOfFrames / this.sampleRate) * 1_000_000;
	}

	allocationSize(): number {
		return this.samples.byteLength;
	}

	/** Copies the first channel, whatever plane is asked for. */
	copyTo(destination: AllowSharedBufferSource): void {
		if (!(destination instanceof Float32Array))
			throw new TypeError("FakeAudioData copies only into a Float32Array");
		destination.set(this.samples);
	}

	clone(): FakeAudioData {
		return new FakeAudioData({
			format: this.format ?? "f32-planar",
			sampleRate: this.sampleRate,
			numberOfChannels: this.numberOfChannels,
			numberOfFrames: this.numberOfFrames,
			timestamp: this.timestamp,
			data: this.samples,
		});
	}

	close(): void {}
}

/** An {@link EncodedAudioChunk} whose payload is the PCM a fake encoder passed through. */
export class FakeEncodedAudioChunk implements EncodedAudioChunk {
	readonly type: EncodedAudioChunkType = "key";
	readonly timestamp: number;
	readonly duration: number | null;
	readonly byteLength = 1;
	readonly samples: Float32Array;

	constructor(init: { timestamp: number; duration?: number; samples: Float32Array }) {
		this.timestamp = init.timestamp;
		this.duration = init.duration ?? null;
		this.samples = init.samples;
	}

	copyTo(destination: AllowSharedBufferSource): void {
		const bytes = ArrayBuffer.isView(destination)
			? new Uint8Array(destination.buffer, destination.byteOffset, destination.byteLength)
			: new Uint8Array(destination);
		bytes.set([1]);
	}
}

/** The samples `chunk` carries, failing the test when a real codec, not a fake one, produced it. */
export function samplesOf(chunk: unknown): Float32Array {
	if (chunk instanceof FakeEncodedAudioChunk) return chunk.samples;
	if (chunk instanceof FakeAudioData) return chunk.samples;
	throw new TypeError("expected a chunk from a fake codec");
}
