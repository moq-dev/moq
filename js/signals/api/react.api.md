# `@moq/signals/react`

```ts
import { Getter } from "@moq/signals";
import { Setter } from "@moq/signals";

export function useSignal<T>(signal: Getter<T> & Setter<T>): [T, (value: T) => void];

export function useValue<T>(signal: Getter<T>): T;
```
