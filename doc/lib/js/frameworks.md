---
title: Framework Integration
description: Use @moq/watch, @moq/publish, and @moq/signals cleanly in React, Next.js, Vue, Nuxt, Svelte, and SvelteKit
---

# Framework Integration

`<moq-watch>` and `<moq-publish>` are standard Web Components and every `@moq/*` package exposes reactive state via [`@moq/signals`](/lib/js/signals). You only need three rules in any SPA or SSR framework:

1. **Import elements on the client only** (`@moq/watch/element` and `@moq/publish/element` touch browser DOM APIs).
2. **Wait for registration** (`customElements.whenDefined`) before reading JS properties on a ref.
3. **Call `el.close()` on permanent unmount** (removing an element from the DOM pauses it so re-parenting works; `close()` releases cameras, decoders, and connections, and cannot be undone).

## React & Next.js

### Reading `@moq/signals` in React

Wrap any `Getter<T>` (`Signal`, `Computed`, or `Derived`) in a hook that rerenders on each notification. `useSyncExternalStore` does not fit: it misses in-place `mutate()` changes and loops on a `Derived` that builds a new object per read.

```tsx
import type { Getter } from "@moq/signals";
import { useEffect, useReducer } from "react";

export function useSignal<T>(signal: Getter<T>): T {
	const [, rerender] = useReducer((count: number) => count + 1, 0);
	useEffect(() => signal.watch(() => rerender()), [signal]);
	return signal.peek();
}
```

With server rendering, create the signal in the client component, so the first client render shows the same initial value as the server's HTML.

### `<moq-watch>` component (SSR-safe)

These need React 19, which passes booleans to custom elements correctly:

```tsx
"use client";

import type MoqWatchElement from "@moq/watch/element";
import { useEffect, useRef } from "react";

type Props = { url: string; name: string; muted?: boolean };

export function MoqPlayer({ url, name, muted }: Props) {
	const ref = useRef<MoqWatchElement | null>(null);

	useEffect(() => {
		let cancelled = false;
		const el = ref.current;
		if (!el) return;

		void import("@moq/watch/element").then(async () => {
			await customElements.whenDefined("moq-watch");
			if (cancelled) return;
			// Optional: attach a shared Moq.Connection (e.g. for live token rotation)
			// el.connection = sharedConnection;
			// Optional: a fixed delay (Duration comes from @moq/clock)
			// el.delay = Duration.millis(300);
		});

		return () => {
			cancelled = true;
			// StrictMode replays effects on a mounted element, which close() would end for good.
			if (!el.isConnected) el.close?.();
		};
	}, []);

	return (
		<moq-watch ref={ref} url={url} name={name} muted={muted}>
			<canvas style={{ width: "100%", display: "block" }} />
		</moq-watch>
	);
}
```

Add intrinsic JSX types once in `moq-elements.d.ts` so TypeScript accepts `<moq-watch>` and `<moq-publish>`. Set durations on the ref after registration instead of in JSX:

```tsx
import type MoqPublishElement from "@moq/publish/element";
import type MoqWatchElement from "@moq/watch/element";
import type { DetailedHTMLProps, HTMLAttributes } from "react";

declare module "react" {
	namespace JSX {
		interface IntrinsicElements {
			"moq-watch": DetailedHTMLProps<HTMLAttributes<MoqWatchElement>, MoqWatchElement> & {
				url?: string;
				name?: string;
				muted?: boolean;
				paused?: boolean;
				delay?: "auto" | "instant";
			};
			"moq-publish": DetailedHTMLProps<HTMLAttributes<MoqPublishElement>, MoqPublishElement> & {
				url?: string;
				name?: string;
				source?: "camera" | "screen" | "file";
				muted?: boolean;
			};
		}
	}
}
```

## Vue & Nuxt

Tell Vite/Vue to treat `moq-*` tags as custom elements so the template compiler leaves them alone:

```js
// vite.config.ts (or nuxt.config.ts -> vue.compilerOptions)
vue({
	template: {
		compilerOptions: {
			isCustomElement: (tag) => tag.startsWith("moq-"),
		},
	},
});
```

Mount on the client (wrap in `<ClientOnly>` in Nuxt) and copy signals into refs once the element is registered:

```vue
<script setup lang="ts">
import type MoqWatchElement from "@moq/watch/element";
import { onBeforeUnmount, onMounted, ref, useTemplateRef } from "vue";

const props = defineProps<{ url: string; name: string }>();
const player = useTemplateRef<MoqWatchElement>("player");
const status = ref("connecting");
let stop: (() => void) | undefined;

onMounted(async () => {
	await import("@moq/watch/element");
	await customElements.whenDefined("moq-watch");
	const signal = player.value?.broadcast.out.status;
	if (!signal) return;
	status.value = signal.peek();
	stop = signal.subscribe((s) => {
		status.value = s;
	});
});

onBeforeUnmount(() => {
	stop?.();
	player.value?.close?.();
});
</script>

<template>
	<moq-watch ref="player" :url="props.url" :name="props.name">
		<canvas style="width: 100%; display: block" />
	</moq-watch>
</template>
```

## Svelte & SvelteKit

Svelte supports custom elements natively; guard the element import in `onMount`:

```svelte
<script lang="ts">
	import type MoqWatchElement from "@moq/watch/element";
	import { onDestroy, onMount } from "svelte";

	let { url, name }: { url: string; name: string } = $props();
	let el: MoqWatchElement | undefined;
	let status = $state("connecting");
	let unsub: (() => void) | undefined;

	onMount(async () => {
		await import("@moq/watch/element");
		await customElements.whenDefined("moq-watch");
		if (el) {
			status = el.broadcast.out.status.peek();
			unsub = el.broadcast.out.status.subscribe((s) => (status = s));
		}
	});

	onDestroy(() => {
		unsub?.();
		el?.close?.();
	});
</script>

<moq-watch bind:this={el} {url} {name}>
	<canvas style="width: 100%; display: block"></canvas>
</moq-watch>
```

## Sharing one connection across components

Multiple `<moq-watch>` elements pointed at the same `url` and `versions` share a connection automatically. A `Moq.Connection` given `tokens` is always its own. When using rotating tokens (see [Authentication Guide](/guide/auth#live-token-rotation-zero-disconnects)) or combining `<moq-publish>`, `<moq-watch>`, and `@moq/net` data tracks, create one `new Moq.Connection({ url, tokens })` in your app store/context and assign `el.connection = connection` on each element.
