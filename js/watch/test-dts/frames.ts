import { type Fanout, latestFrame, type Signals, type Video } from "../dist/index.js";

declare const decoder: Video.Decoder;
declare const effect: Signals.Effect;
const frames: Fanout<VideoFrame> = decoder.frames;
const stream: ReadableStream<VideoFrame> = frames.subscribe(effect);
const latest: Signals.Getter<VideoFrame | undefined> = latestFrame(effect, frames);
void stream;
void latest;
// @ts-expect-error Only the built-in renderer can borrow the decoder's own frame.
decoder.out.frame;
// @ts-expect-error The decoder alone owns the fanout.
frames.close();
