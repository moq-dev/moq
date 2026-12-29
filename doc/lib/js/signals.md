---
title: "@moq/signals"
description: Reactive signals with explicit tracking and automatic cleanup
---

# @moq/signals

[![npm](https://img.shields.io/npm/v/@moq/signals)](https://www.npmjs.com/package/@moq/signals)
[![API](https://img.shields.io/badge/API-reference-blue)](/lib/js/api/signals)

Reactive state primitives used across every `@moq/*` package.

| Class | Role |
| --- | --- |
| `Signal<T>` | Mutable observable (`peek()`, `set()`, `update()`, `mutate()`, `subscribe()`, `watch()`). |
| `Computed<T>` | Read-only derived signal. |
| `Effect` | Reactive scope that reruns on tracked changes and cleans up resources automatically. |
| `Once<T>` | Single-settlement terminal signal (used for `closed`). |
| `Derived` | Lightweight mapped view with no lifecycle. |

```ts
import { Duration } from "@moq/clock";
import { Effect, Signal } from "@moq/signals";

const volume = new Signal(1);

const effect = new Effect((effect) => {
    const v = effect.get(volume);            // read AND subscribe; peek() reads without subscribing
    effect.interval(() => console.log(v), Duration.secs(1));  // cancelled on rerun or close
    effect.cleanup(() => console.log("bye"));
});

volume.set(0.5);   // reruns
effect.close();    // permanent
```

Key rules:

- **Explicit tracking**: `effect.get(sig)` subscribes; `sig.peek()` does not.
- **Scoped cleanup**: use `effect.timer`, `interval`, `event`, `spawn`, and `effect.race` instead of raw `setTimeout`/`addEventListener`/`Promise.race` so resources tear down cleanly on rerun or `close()`.
- **Framework integration**: subscribe with `signal.subscribe(...)` + `signal.peek()` and dispose on unmount; see [Framework Integration](/lib/js/frameworks).
