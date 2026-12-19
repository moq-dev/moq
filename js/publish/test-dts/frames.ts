import { type Fanout, latestFrame, type Signals, type Video } from "../dist/index.js";

declare const capture: Video.Capture;
declare const effect: Signals.Effect;
const frames: Signals.Getter<Fanout<VideoFrame> | undefined> = capture.out.frames;
const latest: Signals.Getter<VideoFrame | undefined> = latestFrame(effect, frames);
void latest;
