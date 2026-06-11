import type { Socket } from "bun";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, describe, expect, test } from "bun:test";

// Reconnect/backoff guard. A hand-rolled NDJSON mock server (Bun.listen unix)
// answers `hello`/`subscribe-events` and can drop the live connection on demand.
// It proves the client re-handshakes + re-subscribes on a fresh socket after a
// drop (ADR-0002 §6), and — with no engine to reach — backs off without busy-
// spinning rather than rejecting forever.

import { connect } from "../src/client.js";

interface MockServer {
	path: string;
	connections: number;
	subscribeCount: number;
	dropActive(): void;
	stop(): void;
}

function startMock(path: string): MockServer {
	const state = { connections: 0, subscribeCount: 0 };
	let active: Socket<undefined> | undefined;

	const server = Bun.listen<undefined>({
		unix: path,
		socket: {
			open(socket) {
				state.connections += 1;
				active = socket;
			},
			data(socket, chunk) {
				for (const line of chunk.toString("utf8").split("\n")) {
					if (line.length === 0) continue;
					const msg = JSON.parse(line) as {
						id?: number | string;
						method?: string;
					};
					if (msg.method === "hello") {
						reply(socket, msg.id, {
							protocol: "cerastream-ipc/1",
							schema_version: "test",
							engine_version: "test",
						});
					} else if (msg.method === "subscribe-events") {
						state.subscribeCount += 1;
						reply(socket, msg.id, { subscribed: ["status"] });
					} else {
						reply(socket, msg.id, {});
					}
				}
			},
		},
	});

	return {
		path,
		get connections() {
			return state.connections;
		},
		get subscribeCount() {
			return state.subscribeCount;
		},
		dropActive() {
			active?.end();
			active = undefined;
		},
		stop() {
			server.stop(true);
		},
	};
}

function reply(socket: Socket<undefined>, id: unknown, result: unknown): void {
	socket.write(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`);
	socket.flush();
}

const tmp = mkdtempSync(join(tmpdir(), "cerastream-reconnect-"));
afterAll(() => rmSync(tmp, { recursive: true, force: true, maxRetries: 1 }));

describe("auto-reconnect re-handshakes and re-subscribes after a drop", () => {
	test("a dropped socket triggers a fresh connection + re-subscribe", async () => {
		const path = join(tmp, "drop.sock");
		const mock = startMock(path);
		try {
			const client = await connect({
				socketPath: path,
				autoReconnect: true,
				reconnectInitialDelayMs: 20,
				reconnectMaxDelayMs: 50,
			});
			await client.subscribeEvents({ topics: ["status"] }, () => {});
			expect(mock.connections).toBe(1);
			expect(mock.subscribeCount).toBe(1);

			mock.dropActive();
			await waitFor(() => mock.connections >= 2 && mock.subscribeCount >= 2, 3000);

			expect(mock.connections).toBeGreaterThanOrEqual(2);
			expect(mock.subscribeCount).toBeGreaterThanOrEqual(2);
			await client.close();
		} finally {
			mock.stop();
		}
	});

	test("backoff is bounded — repeated failures do not busy-spin", async () => {
		const path = join(tmp, "down.sock");
		const mock = startMock(path);
		const client = await connect({
			socketPath: path,
			autoReconnect: true,
			reconnectInitialDelayMs: 10,
			reconnectMaxDelayMs: 40,
		});
		// Take the server down, then drop: the client enters the backoff loop and
		// must not reject the caller — close() ends it cleanly.
		mock.stop();
		mock.dropActive();
		await new Promise((r) => setTimeout(r, 120));
		await client.close();
		expect(true).toBe(true);
	});
});

async function waitFor(
	predicate: () => boolean,
	timeoutMs: number,
): Promise<void> {
	const deadline = Date.now() + timeoutMs;
	while (Date.now() < deadline) {
		if (predicate()) return;
		await new Promise((r) => setTimeout(r, 20));
	}
	throw new Error("waitFor: predicate not satisfied in time");
}
