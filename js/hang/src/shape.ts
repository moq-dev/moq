import type * as z from "zod/mini";

/**
 * A field schema for every named member of `T`. An object literal that `satisfies Shape<T>` declares
 * exactly the members its hand-written type does, so the two can't drift: an annotation alone would
 * accept an optional member the schema silently drops.
 */
export type Shape<T> = { [K in keyof T as string extends K ? never : K]-?: z.ZodMiniType<T[K]> };
