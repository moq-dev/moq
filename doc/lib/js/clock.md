---
title: "@moq/clock"
description: Typed durations, instants, wall time, and a manual clock for deterministic tests
---

# @moq/clock

[![npm](https://img.shields.io/npm/v/@moq/clock)](https://www.npmjs.com/package/@moq/clock)
[![API](https://img.shields.io/badge/API-reference-blue)](/lib/js/api/clock)

Typed time primitives (`Duration`, `Instant`, `Wall`) used across every `@moq/*` package, plus a `Manual` clock (`@moq/clock/test`) for deterministic tests without host timers.

```sh
bun add @moq/clock
```

```ts
import { Duration, now, sleep } from "@moq/clock";
import { Manual } from "@moq/clock/test";

const clock = new Manual();
const installed = clock.install();
try {
    const start = now();
    const pending = sleep(Duration.millis(10));
    await clock.advance(Duration.millis(10));
    await pending;
    console.log(now().since(start).asMillis()); // 10
} finally {
    installed.close();
}
```

- **Unit-safe**: build durations with explicit units (`Duration.millis(300)`, `Duration.secs(5)`) and read with `asMillis()`, `asSecs()`, etc. Implicit numeric coercion throws `TypeError` to prevent unit bugs.
- **Monotonic vs wall time**: `Instant` measures elapsed monotonic time; `Wall` represents UTC timestamps (`Wall.unixMillis(ms)` / `asUnixMillis()`).
- **Deterministic testing**: install `new Manual()` in a `try`/`finally` block and drive `@moq/*` timeouts and retries with `advance()`, `fire()`, or `drive()`.

See the [API reference](/lib/js/api/clock) for all helpers.
