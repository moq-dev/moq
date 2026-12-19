// Defined in one place so the relative ordering stays consistent.
/**
 * Delivery priority per track kind, in `-128..=127` with higher sent first. All sit above 0, the
 * unset default, so hang media outranks a track that never set a priority.
 */
export const PRIORITY = {
	/** The catalog, sent first so a viewer can start. */
	catalog: 100,
	/** Captions and other text tracks. */
	text: 90,
	/** Audio. */
	audio: 80,
	/** Video. */
	video: 60,
} as const;
