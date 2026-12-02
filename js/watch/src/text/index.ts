/**
 * Caption / subtitle playback: select a text rendition from the catalog and render its cues into an
 * overlay element, synced to the shared media clock.
 *
 * @module
 */
export { Renderer, type RendererInput, type RendererProps } from "./renderer.ts";
export { renderable, Source, type SourceInput, type SourceOutput, type SourceProps } from "./source.ts";
