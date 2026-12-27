/**
 * Browser-only helpers shared by `@moq/watch` and `@moq/publish`: self-hosted file directories,
 * the libav WebCodecs polyfill, unlocking Web Audio on a user gesture, engine detection, and the custom elements' connection gate.
 *
 * @module
 */

/** A package's directory of self-hosted files. */
export * as Assets from "./assets.ts";
export { remix } from "./channels.ts";
export { Enabled } from "./enabled.ts";
export { follow } from "./follow.ts";
/** Unlocking Web Audio on a user gesture. */
export * as Gesture from "./gesture.ts";
/** Browser detection for engine-specific workarounds. */
export * as Hacks from "./hacks.ts";
/** The libav WebCodecs polyfill. */
export * as Libav from "./libav.ts";
export { Resampler } from "./resampler.ts";
/** @internal */
export { HTMLElement, stylesheet } from "./style.ts";
