import { describe, expect, test } from "bun:test";

// Stub-honesty guard (Task 17). This is a CONTRACT stub: the schema is real and
// frozen, but the client/transport is not implemented until Task 31. Every
// executable function MUST throw NotImplementedError — never silently no-op,
// never return a fake value. Wave-3 Rust tasks consume the schema, NOT behavior;
// this test proves no behavior leaked in.

import { connect } from "../src/client.js";
import { NotImplementedError } from "../src/errors.js";
import {
	controlSocketPath,
	getCerastreamExec,
	previewSocketPath,
	resolveIpcDir,
} from "../src/paths.js";

const log: string[] = [];

function expectThrowsNotImplemented(name: string, fn: () => unknown): void {
	let caught: unknown;
	try {
		fn();
	} catch (e) {
		caught = e;
	}
	expect(caught).toBeInstanceOf(NotImplementedError);
	expect((caught as Error).name).toBe("NotImplementedError");
	log.push(`throws  ${name}`);
}

describe("stub honesty — synchronous path/exec helpers", () => {
	test("resolveIpcDir throws NotImplementedError", () => {
		expectThrowsNotImplemented("resolveIpcDir", () => resolveIpcDir());
	});
	test("controlSocketPath throws NotImplementedError", () => {
		expectThrowsNotImplemented("controlSocketPath", () => controlSocketPath());
	});
	test("previewSocketPath throws NotImplementedError", () => {
		expectThrowsNotImplemented("previewSocketPath", () => previewSocketPath());
	});
	test("getCerastreamExec throws NotImplementedError", () => {
		expectThrowsNotImplemented("getCerastreamExec", () => getCerastreamExec());
	});
});

describe("stub honesty — async client factory", () => {
	test("connect({}) rejects with NotImplementedError", async () => {
		// Mirrors the task QA: connect({}).catch(e => e.name) === "NotImplementedError".
		let caught: unknown;
		try {
			await connect({});
		} catch (e) {
			caught = e;
		}
		expect(caught).toBeInstanceOf(NotImplementedError);
		expect((caught as Error).name).toBe("NotImplementedError");
		log.push("rejects  connect");
	});

	test("connect() with no args also rejects with NotImplementedError", async () => {
		await expect(connect()).rejects.toBeInstanceOf(NotImplementedError);
		log.push("rejects  connect(undefined)");
	});

	test("emit stub-honesty log for evidence capture", () => {
		// Surfaced in `bun test` output for evidence capture (task-17 stub-honest).
		console.log(`[stub-honest] ${log.length} stubs verified honest`);
		for (const line of log) console.log(`[stub-honest] ${line}`);
		expect(log.length).toBe(6);
	});
});
