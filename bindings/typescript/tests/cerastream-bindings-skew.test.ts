import { describe, expect, test } from "bun:test";
import { z } from "zod";

// Version-skew guard TEMPLATE for the @ceralive/cerastream binding surface.
//
// UNLIKE @ceralive/srtla (a sibling `link:` dep), @ceralive/cerastream is a
// CI-published npm package (ADR-0002 Decision 13). It is still subject to skew:
// CeraUI's backend (Task 32) and the Rust IPC server (Task 22) both derive from
// THIS contract, and a rename/removal/signature change here breaks every
// consumer silently if nothing pins the surface.
//
// This file is the template Task 32 lifts into CeraUI's backend test suite
// (renaming the relative `../src/index.js` import to `@ceralive/cerastream`). It
// imports the EXACT surface consumers depend on and asserts identity + runtime
// contract, mirroring `CeraUI/.../srtla-bindings-skew.test.ts`.
//
// Guarded surface (must stay in lockstep with downstream imports):
//   - connect (client factory)            - CerastreamClient interface (type)
//   - requestSchemas / V1_METHODS          - the eight v1 methods
//   - eventParamsSchema / EVENT_TOPICS     - the seven event topics
//   - rpcErrorCodeSchema / processErrorCodeSchema - the two error tiers
//   - PROTOCOL_VERSION / CONTROL_SOCKET_PATH / PREVIEW_SOCKET_PATH - wire constants
//   - NotImplementedError                  - stub-honesty marker

import * as bindings from "../src/index.js";
import { connect } from "../src/index.js";
import {
	CONTROL_SOCKET_PATH,
	NotImplementedError,
	PREVIEW_SOCKET_PATH,
	PROTOCOL_VERSION,
	processErrorCodeSchema,
	rpcErrorCodeSchema,
} from "../src/index.js";
import {
	EVENT_TOPICS,
	eventParamsSchema,
	requestSchemas,
	startParamsSchema,
	V1_METHODS,
} from "../src/index.js";

describe("cerastream bindings version-skew guard", () => {
	test("required client surface exists with matching identity", () => {
		expect(typeof bindings.connect).toBe("function");
		expect(connect).toBe(bindings.connect);
		// connect() is implemented (Task 31); NotImplementedError stays exported as a
		// frozen-surface marker even though it now guards nothing.
		expect(typeof bindings.NotImplementedError).toBe("function");
		expect(NotImplementedError).toBe(bindings.NotImplementedError);
	});

	test("wire constants are frozen at their ADR-0002 values", () => {
		expect(PROTOCOL_VERSION).toBe("cerastream-ipc/1");
		expect(CONTROL_SOCKET_PATH).toBe("/run/cerastream/control.sock");
		expect(PREVIEW_SOCKET_PATH).toBe("/run/cerastream/preview.sock");
	});

	test("the eight v1 methods each expose params + result schemas", () => {
		expect([...V1_METHODS]).toEqual([
			"start",
			"stop",
			"reload-config",
			"set-bitrate",
			"switch-input",
			"list-devices",
			"subscribe-events",
			"preview-session",
		]);
		for (const method of V1_METHODS) {
			expect(requestSchemas[method]?.params).toBeInstanceOf(z.ZodType);
			expect(requestSchemas[method]?.result).toBeInstanceOf(z.ZodType);
		}
	});

	test("start params validate the unified-config shape consumers send", () => {
		// A reorder/removal of a start field must trip here, not on-device.
		const parsed = startParamsSchema.parse({
			pipeline: "h264_camlink_1080p",
			srt: { host: "relay.example.com", port: 8890, latency_ms: 2000 },
			bitrate: { min_bitrate: 500, max_bitrate: 6000 },
		});
		expect(parsed.srt.port).toBe(8890);
		expect(parsed.bitrate.balancer).toBe("adaptive"); // default applied
	});

	test("event topics + discriminated union stay in lockstep", () => {
		expect([...EVENT_TOPICS]).toEqual([
			"status",
			"switch",
			"device",
			"bitrate",
			"srt-stats",
			"error",
			"preview",
		]);
		expect(eventParamsSchema.options.length).toBe(EVENT_TOPICS.length);
	});

	test("error-code enums expose the two-tier contract", () => {
		expect(rpcErrorCodeSchema.options).toContain(
			"cerastream.bitrate.out_of_range",
		);
		// Tier 2 must map 1:1 onto CeraUI's PROCESS_ERROR_CODES (Task 32 table swap).
		expect(processErrorCodeSchema.options).toContain("srt_connection_lost");
		expect(processErrorCodeSchema.options.length).toBe(7);
	});
});
