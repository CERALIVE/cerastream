import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, test } from "bun:test";
import { z } from "zod";

// 0.4.0 additive-contract guards. These prove the schema version moved in
// lockstep across both languages, that every 0.4.0 field survives a full Zod
// parse (Zod strips UNKNOWN keys — these known keys must be retained), that
// 0.3.0 ⇆ 0.4.0 payloads interoperate both directions, and that the TS Zod field
// set matches the Rust serde field set for every 0.4.0 addition (the drift guard
// the `transports` raw-read footgun exists for).

import { SCHEMA_VERSION } from "../src/constants.js";
import { activeEncodeSchema, statusEventSchema } from "../src/events.js";
import {
	getCapabilitiesResultSchema,
	previewAvailabilitySchema,
	reloadConfigParamsSchema,
} from "../src/messages.js";
import {
	audioConfigSchema,
	captureDeviceSchema,
	cerastreamConfigSchema,
} from "../src/types.js";

const FIXTURES_DIR = join(import.meta.dir, "..", "fixtures", "ipc");

describe("schema version is 0.4.0 in lockstep across languages", () => {
	test("the TS constant is 0.4.0", () => {
		expect(SCHEMA_VERSION).toBe("0.4.0");
	});

	test("the Rust-emitted conformance manifest agrees", () => {
		const manifest = JSON.parse(
			readFileSync(join(FIXTURES_DIR, "manifest.json"), "utf8"),
		) as { schema_version: string };
		expect(manifest.schema_version).toBe(SCHEMA_VERSION);
	});
});

// The 0.4.0 additions, per owning schema — this list IS the Rust serde field set
// (StartParams / CaptureDevice / AudioConfig / ReloadAudioConfig / ActiveEncode /
// PreviewAvailability). The parity test asserts the TS Zod shapes match it exactly.
const ADDED_0_4_0_FIELDS = {
	config: ["codec", "resolution", "framerate", "audio"],
	captureDevice: ["kind"],
	audio: ["device", "codec", "delay_ms"],
	reloadAudio: ["delay_ms_signed"],
	activeEncode: [
		"codec",
		"resolution",
		"framerate",
		"active_input",
		"decoder",
		"input_codec",
	],
	preview: ["enabled", "port", "bound"],
} as const;

function reloadAudioShapeKeys(): string[] {
	const audio = reloadConfigParamsSchema.shape.audio;
	const inner = (audio as z.ZodOptional<z.ZodObject<z.ZodRawShape>>).unwrap();
	return Object.keys(inner.shape);
}

describe("TS Zod field set matches the Rust serde field set (0.4.0 additions)", () => {
	test("StartParams / cerastreamConfig carries codec, resolution, framerate, audio", () => {
		for (const key of ADDED_0_4_0_FIELDS.config) {
			expect(Object.keys(cerastreamConfigSchema.shape)).toContain(key);
		}
	});

	test("CaptureDevice carries kind", () => {
		expect(Object.keys(captureDeviceSchema.shape)).toContain("kind");
	});

	test("AudioConfig carries device, codec, delay_ms", () => {
		expect(Object.keys(audioConfigSchema.shape).sort()).toEqual(
			[...ADDED_0_4_0_FIELDS.audio].sort(),
		);
	});

	test("ReloadAudioConfig carries the signed delay sibling (and keeps legacy)", () => {
		const keys = reloadAudioShapeKeys();
		expect(keys).toContain("delay_ms"); // legacy, NOT retyped
		expect(keys).toContain("delay_ms_signed"); // 0.4.0 additive sibling
	});

	test("ActiveEncode carries codec, resolution, framerate, active_input, decoder, input_codec", () => {
		expect(Object.keys(activeEncodeSchema.shape).sort()).toEqual(
			[...ADDED_0_4_0_FIELDS.activeEncode].sort(),
		);
		expect(Object.keys(statusEventSchema.shape)).toContain("active_encode");
	});

	test("PreviewAvailability carries enabled, port, bound", () => {
		expect(Object.keys(previewAvailabilitySchema.shape).sort()).toEqual(
			[...ADDED_0_4_0_FIELDS.preview].sort(),
		);
		expect(Object.keys(getCapabilitiesResultSchema.shape)).toContain("preview");
	});
});

// A fully-populated 0.4.0 config + status + capabilities payload.
const FULL_0_4_0_CONFIG = {
	pipeline: "hdmi",
	srt: { host: "relay.example.com", port: 8890, latency_ms: 2000 },
	bitrate: { min_bitrate: 500, max_bitrate: 6000 },
	input_id: "video0",
	codec: "h265",
	resolution: "1920x1080",
	framerate: 29.97,
	audio: { device: "hw:1,0", codec: "aac", delay_ms: -500 },
} as const;

const OLD_0_3_0_CONFIG = {
	pipeline: "hdmi",
	srt: { host: "relay.example.com", port: 8890, latency_ms: 2000 },
	bitrate: { min_bitrate: 500, max_bitrate: 6000 },
	input_id: "video0",
} as const;

describe("parse-preservation: every 0.4.0 field survives a full Zod parse", () => {
	test("config keeps codec, resolution, framerate, and the audio section", () => {
		const parsed = cerastreamConfigSchema.parse(FULL_0_4_0_CONFIG);
		expect(parsed.codec).toBe("h265");
		expect(parsed.resolution).toBe("1920x1080");
		expect(parsed.framerate).toBe(29.97);
		expect(parsed.audio).toEqual({
			device: "hw:1,0",
			codec: "aac",
			delay_ms: -500,
		});
	});

	test("status keeps active_encode; capabilities keeps preview", () => {
		const status = statusEventSchema.parse({
			type: "status",
			seq: 1,
			state: "streaming",
			streaming: true,
			active_encode: {
				codec: "h265",
				resolution: "1920x1080",
				framerate: 29.97,
				active_input: "video0",
				decoder: "mppvideodec",
			},
		});
		expect(status.active_encode?.decoder).toBe("mppvideodec");

		const caps = getCapabilitiesResultSchema.parse({
			platform: {
				supports_h265: true,
				hardware_accelerated: true,
				max_resolution: "1920x1080",
			},
			encoder: {
				codecs: ["h264", "h265"],
				bitrate_range: { min: 500, max: 6000, unit: "kbps" },
			},
			sources: [],
			preview: { enabled: true, port: 9997, bound: true },
		});
		expect(caps.preview).toEqual({ enabled: true, port: 9997, bound: true });
	});
});

describe("0.3.0 ⇆ 0.4.0 additive compatibility, both directions", () => {
	test("old-producer → new-consumer: a 0.3.0 config parses under the 0.4.0 schema", () => {
		const parsed = cerastreamConfigSchema.parse(OLD_0_3_0_CONFIG);
		expect(parsed.codec).toBeUndefined();
		expect(parsed.resolution).toBeUndefined();
		expect(parsed.framerate).toBeUndefined();
		expect(parsed.audio).toBeUndefined();
		// Lossless: re-parse is stable.
		expect(cerastreamConfigSchema.parse(parsed)).toEqual(parsed);
	});

	test("new-producer → old-consumer: a 0.3.0-only schema field-ignores the 0.4.0 keys", () => {
		// A consumer that only knows the 0.3.0 config shape. Zod strips unknown
		// keys, so the 0.4.0 additions are safely dropped, never a parse failure.
		const config_0_3_0 = z.object({
			pipeline: z.string(),
			srt: z.object({
				host: z.string(),
				port: z.number().int(),
				latency_ms: z.number().int(),
			}),
			bitrate: z.object({
				min_bitrate: z.number().int(),
				max_bitrate: z.number().int(),
			}),
			input_id: z.string().optional(),
		});
		const parsed = config_0_3_0.parse(FULL_0_4_0_CONFIG) as Record<
			string,
			unknown
		>;
		expect(parsed.pipeline).toBe("hdmi");
		expect(parsed.codec).toBeUndefined();
		expect(parsed.resolution).toBeUndefined();
		expect(parsed.framerate).toBeUndefined();
		expect(parsed.audio).toBeUndefined();
	});
});
