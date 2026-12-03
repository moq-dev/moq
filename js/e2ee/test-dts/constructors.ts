import { Consumer, Producer } from "../dist/generation-internal.js";
import { Credential, type Generation } from "../dist/index.js";

// @ts-expect-error A credential binds a consuming generation.
new Consumer();
// @ts-expect-error A credential makes a producing generation.
new Producer();
// @ts-expect-error The internal factory is not a package export, including type-only namespaces.
export type Factory = typeof Generation.makeProducer;

const key: Credential.Key = { kid: 1, secret: new Uint8Array(32) };
const config = { context: new Uint8Array(), key };
const credential = new Credential({ profile: "moq-e2ee-01", ...config });
const producer: Generation.Producer = credential.produce("meeting.hang");
const consumer: Generation.Consumer = credential.consume("meeting.hang", producer.instance);
void consumer.name("test");
// @ts-expect-error Construction stays private even with valid arguments.
new Consumer(credential, "meeting.hang", producer.instance);
// @ts-expect-error Construction stays private even with valid arguments.
new Producer(credential, "meeting.hang", producer.instance);
// @ts-expect-error A credential names a profile this package implements.
new Credential({ profile: "moq-e2ee-00", ...config });
