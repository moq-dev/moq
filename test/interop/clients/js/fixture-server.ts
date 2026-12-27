import { createServer as createViteServer, type InlineConfig } from "vite";

// These browser fixtures consume ESM directly. Discovery can schedule a dependency log
// that outlives server.close() and fires in a later test.
export function createServer(config: InlineConfig) {
	return createViteServer({ ...config, optimizeDeps: { noDiscovery: true } });
}
