---
title: Framework Integration
description: Use @moq/watch, @moq/publish, and @moq/signals cleanly in React, Next.js, Vue, Nuxt, Svelte, and SvelteKit
---

# Framework Integration

`<moq-watch>` and `<moq-publish>` are standard Web Components and every `@moq/*` package exposes reactive state via [`@moq/signals`](/lib/js/signals). You only need three rules in any SPA or SSR framework:

1. **Import elements on the client only** (`@moq/watch/element` and `@moq/publish/element` touch browser DOM APIs).
2. **Wait for registration** (`customElements.whenDefined`) before reading JS properties on a ref.
3. **Call `el.close()` on permanent unmount** (removing an element from the DOM pauses it so re-parenting works; `close()` releases cameras, decoders, and connections, and cannot be undone).

## Bundlers (Vite, Next.js, Bun)

Install the packages from npm with `npm install @moq/watch @moq/publish` or
`bun add @moq/watch @moq/publish`. No Nix setup is needed. Serve the app over
HTTPS or on localhost. Cameras, microphones, and WebTransport require a secure context.

In Vite, keep libav out of dependency pre-bundling so it can locate its worker and WebAssembly files during development:

```ts
// vite.config.ts
import { defineConfig } from "vite";

export default defineConfig({
	optimizeDeps: { exclude: ["@moq/libav"] },
});
```

Bundlers can separate libav from those files, breaking audio on browsers that need the codec fallback.
Copy each package's assets before building and again after upgrades. Vite and Next.js serve
`public/` at the site root. With `bun build --target browser`, serve these files alongside the
bundle at the same URLs.

```sh
mkdir -p public/moq/watch public/moq/publish
cp node_modules/@moq/watch/assets/* public/moq/watch/
cp node_modules/@moq/publish/assets/* public/moq/publish/
```

Point each package at its directory (including the trailing slash) before starting media.
In Next.js, run this inside an async function called by a client effect before importing the elements.
Skip the package you don't use.

```ts
const Watch = await import("@moq/watch");
const Publish = await import("@moq/publish");
Watch.assets("/moq/watch/");
Publish.assets("/moq/publish/");
```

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

Use React 19. For authenticated playback, create the [shared connection](#sharing-one-connection-across-components)
in a client parent and pass it down. Omit `url` from the element entirely. Otherwise it can start
its own unauthenticated connection before the effect runs.

```tsx
"use client";

import type { Net as Moq } from "@moq/watch";
import type MoqWatchElement from "@moq/watch/element";
import { useEffect, useRef } from "react";

type Props = { sharedConnection: Moq.Connection; name: string; muted?: boolean };

export function MoqPlayer({ sharedConnection, name, muted = false }: Props) {
	const ref = useRef<MoqWatchElement | null>(null);

	useEffect(() => {
		let cancelled = false;
		const el = ref.current;
		if (!el) return;

		void import("@moq/watch/element").then(async () => {
			await customElements.whenDefined("moq-watch");
			if (cancelled) return;
			el.connection = sharedConnection;
		});

		return () => {
			cancelled = true;
			// StrictMode replays effects on a mounted element, which close() would end for good.
			if (!el.isConnected) el.close?.();
		};
	}, [sharedConnection]);

	return (
		<moq-watch ref={ref} name={name} muted={muted}>
			<canvas style={{ width: "100%", display: "block" }} />
		</moq-watch>
	);
}
```

### TypeScript JSX declarations

Add this to `moq-elements.d.ts`. Type imports don't register elements. Import the matching
`/element`, `/ui`, or `/support/element` module on the client for each tag you render.

```tsx
import type Publish from "@moq/publish/element";
import type PublishSupport from "@moq/publish/support/element";
import type PublishUI from "@moq/publish/ui";
import type Watch from "@moq/watch/element";
import type { MoqSync } from "@moq/watch/element";
import type WatchSupport from "@moq/watch/support/element";
import type WatchUI from "@moq/watch/ui";
import type { DetailedHTMLProps, HTMLAttributes } from "react";

type ElementProps<T extends HTMLElement> = DetailedHTMLProps<HTMLAttributes<T>, T>;
type MediaProps<T extends Watch | Publish> = ElementProps<T> & {
	url?: string;
	name?: string;
	versions?: readonly [string, ...string[]];
	muted?: boolean;
	visible?: T["visible"];
	backend?: T["backend"];
};
type SupportProps<T extends WatchSupport | PublishSupport> = ElementProps<T> & {
	show?: T["show"];
	details?: boolean;
};

declare module "react" {
	namespace JSX {
		interface IntrinsicElements {
			"moq-sync": ElementProps<MoqSync> & { delay?: "auto" };
			"moq-watch": MediaProps<Watch> & {
				paused?: boolean;
				volume?: number;
				captions?: string;
				follow?: true;
				mode?: Watch["mode"];
				archive?: string;
				speed?: number;
				delay?: "auto" | "instant";
				"delay-min"?: string;
				"delay-max"?: string;
				"catalog-format"?: Watch["catalogFormat"];
				"video-priority"?: number;
				"audio-priority"?: number;
				echo?: string;
			};
			"moq-watch-ui": ElementProps<WatchUI>;
			"moq-watch-support": SupportProps<WatchSupport>;
			"moq-publish": MediaProps<Publish> & {
				source?: "camera" | "microphone" | "screen" | "file";
				idle?: Publish["idle"];
				preview?: Publish["preview"];
				announce?: Publish["announce"];
				stats?: boolean;
				"echo-path"?: string;
			};
			"moq-publish-ui": ElementProps<PublishUI>;
			"moq-publish-support": SupportProps<PublishSupport>;
		}
	}
}
```

React 19 sets attributes before registration and matching JS properties afterwards.
Keep hyphenated names as written. In client rendering, a nonempty `versions` array
becomes a comma-separated attribute or passes directly to the setter. React omits
arrays during SSR, so configure versions on the shared connection for server-rendered players.

After `await customElements.whenDefined("moq-watch")`, use the ref for these settings:

- Set `el.follow = false` to disable following. React omits false attributes before
  registration, and an absent `follow` defaults to true.
- Assign `Duration` values from `@moq/clock` for `lookahead`, `stretch`, or a fixed delay
  such as `el.delay = Duration.millis(300)` (or `{ min, max }` to bound `"auto"`). Only `"auto"` and `"instant"` work as JSX `delay` values.

For [synchronized players](/lib/js/watch#playing-in-step), wait for
`customElements.whenDefined("moq-sync")` and use the group's ref to set
`group.cap = Duration.secs(1)` or `group.delay = Duration.millis(200)`.
The group accepts only `"auto"` as a JSX delay. Its `cap` property requires a `Duration`.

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
