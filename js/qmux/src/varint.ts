import { TransportCode, TransportError } from "./error.ts";

export class VarInt {
	static readonly MAX = (1n << 62n) - 1n;
	readonly value: bigint;

	constructor(value: bigint) {
		if (value < 0n || value > VarInt.MAX) {
			throw new Error(`VarInt value out of range: ${value}`);
		}
		this.value = value;
	}

	static from(value: number | bigint): VarInt {
		return new VarInt(BigInt(value));
	}

	size(): number {
		const x = this.value;
		if (x < 64n) return 1;
		if (x < 16384n) return 2;
		if (x < 1073741824n) return 4;
		return 8;
	}

	/** Write to `dst` at `offset`, returning the offset past it. The caller sizes `dst` with {@link size}. */
	write(dst: Uint8Array, offset: number): number {
		const size = this.size();
		if (offset + size > dst.byteLength) throw new Error("destination buffer too small");
		if (size === 8) {
			writeUint32(dst, offset, Number(this.value >> 32n) | 0xc0000000);
			writeUint32(dst, offset + 4, Number(this.value & 0xffffffffn));
			return offset + 8;
		}
		const x = Number(this.value);
		if (size === 1) {
			dst[offset] = x;
		} else if (size === 2) {
			dst[offset] = 0x40 | (x >> 8);
			dst[offset + 1] = x;
		} else {
			writeUint32(dst, offset, x | 0x80000000);
		}
		return offset + size;
	}
}

function writeUint32(dst: Uint8Array, offset: number, x: number): void {
	dst[offset] = x >>> 24;
	dst[offset + 1] = x >>> 16;
	dst[offset + 2] = x >>> 8;
	dst[offset + 3] = x;
}

/** Reads wire values off the front of a buffer in place, so only a payload costs a view. */
export class Cursor {
	readonly #buffer: Uint8Array;
	#offset = 0;

	constructor(buffer: Uint8Array) {
		this.#buffer = buffer;
	}

	/** The bytes left to read. */
	get remaining(): number {
		return this.#buffer.byteLength - this.#offset;
	}

	/** Read a varint, rejecting truncated input. */
	varint(): bigint {
		const buffer = this.#buffer;
		const at = this.#offset;
		// Past the end reads as undefined, which the size check below rejects.
		const first = buffer[at] ?? 0;
		const size = 1 << (first >> 6);
		if (size > this.remaining) {
			throw new TransportError(TransportCode.FRAME_ENCODING_ERROR, "Unexpected end of buffer");
		}
		this.#offset = at + size;
		if (size === 1) return BigInt(first);
		if (size === 2) return BigInt(((first & 0x3f) << 8) | buffer[at + 1]);
		const high = readUint32(buffer, at) & 0x3fffffff;
		if (size === 4) return BigInt(high);
		return (BigInt(high) << 32n) | BigInt(readUint32(buffer, at + 4));
	}

	/** Read `len` bytes as a view of the buffer, rejecting truncated input, which
	 *  `subarray` alone would clamp to short data. A payload that outlives the
	 *  record must not pin it. */
	take(len: number): Uint8Array {
		if (this.remaining < len) {
			throw new TransportError(
				TransportCode.FRAME_ENCODING_ERROR,
				`frame truncated: need ${len} bytes, have ${this.remaining}`,
			);
		}
		const start = this.#offset;
		this.#offset += len;
		return this.#buffer.subarray(start, this.#offset);
	}
}

function readUint32(src: Uint8Array, offset: number): number {
	return ((src[offset] << 24) | (src[offset + 1] << 16) | (src[offset + 2] << 8) | src[offset + 3]) >>> 0;
}
