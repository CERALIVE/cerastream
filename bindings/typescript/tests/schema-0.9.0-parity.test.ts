import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, test } from "bun:test";
import { z } from "zod";

// 0.4.0 + 0.5.0 additive-contract guards. These prove the schema version moved in
// lockstep across both languages, that every additive field survives a full Zod
// parse (Zod strips UNKNOWN keys — these known keys must be retained), that
// older ⇆ newer payloads interoperate both directions, and that the TS Zod field
// set matches the Rust serde field set for every addition (the drift guard the
// `transports` raw-read footgun exists for). 0.5.0 adds the same-codec passthrough
// contract (video_passthrough, features, active_encode.passthrough + GOP telemetry,
// and the non-applied set-bitrate/reload-config fields).

import { SCHEMA_VERSION } from "../src/constants.js";
import { CERASTREAM_CONNECT_ERROR_CODES } from "../src/errors.js";
import {
	activeEncodeSchema,
	audioLevelEventSchema,
	statusEventSchema,
} from "../src/events.js";
import {
	getCapabilitiesResultSchema,
	previewAvailabilitySchema,
	reloadConfigParamsSchema,
	reloadConfigResultSchema,
	setBitrateResultSchema,
} from "../src/messages.js";
import {
	audioConfigSchema,
	captureDeviceSchema,
	cerastreamConfigSchema,
	deviceTransportSchema,
} from "../src/types.js";

const FIXTURES_DIR = join(import.meta.dir, "..", "fixtures", "ipc");

describe("schema version is 0.9.0 in lockstep across languages", () => {
	test("the TS constant is 0.9.0", () => {
		expect(SCHEMA_VERSION).toBe("0.9.0");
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
		"passthrough",
		"gop_probe_outcome",
		"gop_probe_ms",
		"frames_emitted",
		"pipeline_playing",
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

	test("AudioConfig carries device, codec, delay_ms (plus the 0.6.0 mode)", () => {
		expect(Object.keys(audioConfigSchema.shape).sort()).toEqual(
			[...ADDED_0_4_0_FIELDS.audio, "mode"].sort(),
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

// The 0.5.0 additive passthrough contract, per owning schema — the field set the
// Rust serde types added for same-codec passthrough. These are additive-optional,
// so a 0.4.0 payload still parses (proven below).
describe("TS Zod field set matches the Rust serde field set (0.5.0 passthrough additions)", () => {
	test("StartParams / cerastreamConfig carries video_passthrough", () => {
		expect(Object.keys(cerastreamConfigSchema.shape)).toContain(
			"video_passthrough",
		);
	});

	test("get-capabilities carries the features negotiation array", () => {
		expect(Object.keys(getCapabilitiesResultSchema.shape)).toContain(
			"features",
		);
	});

	test("ActiveEncode carries passthrough + GOP-probe telemetry", () => {
		const keys = Object.keys(activeEncodeSchema.shape);
		expect(keys).toContain("passthrough");
		expect(keys).toContain("gop_probe_outcome");
		expect(keys).toContain("gop_probe_ms");
	});

	test("set-bitrate / reload-config results carry the non-applied fields", () => {
		expect(Object.keys(setBitrateResultSchema.shape)).toContain(
			"bitrate_control",
		);
		expect(Object.keys(setBitrateResultSchema.shape)).toContain("reason");
		expect(Object.keys(reloadConfigResultSchema.shape)).toContain(
			"bitrate_control",
		);
	});
});

describe("0.6.0 audio-mode additive contract", () => {
	test("AudioConfig carries the mode discriminator", () => {
		expect(Object.keys(audioConfigSchema.shape)).toContain("mode");
	});

	test("the three modes parse and round-trip", () => {
		for (const mode of ["none", "default", "device"] as const) {
			const parsed = audioConfigSchema.parse({ mode, device: "usbaudio" });
			expect(parsed.mode).toBe(mode);
		}
	});

	test("a pre-0.6.0 audio section (no mode) still parses", () => {
		const parsed = audioConfigSchema.parse({ device: "hw:1,0", codec: "aac" });
		expect(parsed.mode).toBeUndefined();
		expect(parsed.device).toBe("hw:1,0");
	});

	test("an invalid mode is rejected", () => {
		expect(() => audioConfigSchema.parse({ mode: "bogus" })).toThrow();
	});
});

describe("0.7.0 active_encode liveness additive contract", () => {
	test("ActiveEncode carries the frames_emitted + pipeline_playing liveness fields", () => {
		const keys = Object.keys(activeEncodeSchema.shape);
		expect(keys).toContain("frames_emitted");
		expect(keys).toContain("pipeline_playing");
	});

	test("a liveness heartbeat parses and preserves both fields", () => {
		const status = statusEventSchema.parse({
			type: "status",
			seq: 7,
			state: "streaming",
			streaming: true,
			active_encode: {
				codec: "h264",
				resolution: "1920x1080",
				framerate: 30,
				active_input: "video0",
				frames_emitted: 1234,
				pipeline_playing: true,
			},
		});
		expect(status.active_encode?.frames_emitted).toBe(1234);
		expect(status.active_encode?.pipeline_playing).toBe(true);
	});

	test("a pre-0.7.0 active_encode (no liveness fields) still parses", () => {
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
			},
		});
		expect(status.active_encode?.frames_emitted).toBeUndefined();
		expect(status.active_encode?.pipeline_playing).toBeUndefined();
	});
});

// The 0.8.0 additive batch — the single Todo-22 schema bump carrying three additive
// contracts landed unpublished across the effort: Todo 20 (device naming/identity),
// Todo 21 (the audio-level event topic, ADR-0007), Todo 30 (classified connect-error
// codes). All additive within protocol major `cerastream-ipc/1` — a prior consumer
// stays wire-compatible (every field optional; the topic is opt-in via subscribe).
describe("0.8.0 device-naming additive contract (Todo 20)", () => {
	test("CaptureDevice carries product_name, transport, stable_id", () => {
		for (const key of ["product_name", "transport", "stable_id"]) {
			expect(Object.keys(captureDeviceSchema.shape)).toContain(key);
		}
	});

	test("deviceTransportSchema parses every transport tag and rejects a bogus one", () => {
		for (const t of ["usb", "hdmi", "bluetooth", "onboard"]) {
			expect(deviceTransportSchema.parse(t)).toBe(t);
		}
		expect(() => deviceTransportSchema.parse("thunderbolt")).toThrow();
	});

	test("a device carrying the naming fields round-trips; a legacy one still parses", () => {
		const named = captureDeviceSchema.parse({
			input_id: "video1",
			device_path: "/dev/video1",
			display_name: "USB Audio",
			media_class: "audio",
			product_name: "RØDE NT-USB",
			transport: "usb",
			stable_id: "usb:19f7:0003:ABC123",
		});
		expect(named.product_name).toBe("RØDE NT-USB");
		expect(named.transport).toBe("usb");
		expect(named.stable_id).toBe("usb:19f7:0003:ABC123");

		const legacy = captureDeviceSchema.parse({
			input_id: "video0",
			device_path: "/dev/video0",
			display_name: "Camera",
			media_class: "video",
		});
		expect(legacy.product_name).toBeUndefined();
		expect(legacy.transport).toBeUndefined();
		expect(legacy.stable_id).toBeUndefined();
	});
});

describe("0.8.0 audio-level event topic additive contract (Todo 21, ADR-0007)", () => {
	test("a real per-channel level event parses and preserves its fields", () => {
		const ev = audioLevelEventSchema.parse({
			type: "audio-level",
			seq: 12,
			source: { identity: "card:usbaudio", owner: "sidecar" },
			channels: 2,
			rms_db: [-18.5, -19.1],
			peak_db: [-6.0, -6.2],
			floor_db: -1e6,
		});
		expect(ev.channels).toBe(2);
		expect(ev.source?.owner).toBe("sidecar");
		expect(ev.rms_db).toEqual([-18.5, -19.1]);
	});

	test("an `unavailable` marker parses (never a fabricated silence level)", () => {
		const ev = audioLevelEventSchema.parse({
			type: "audio-level",
			seq: 13,
			unavailable: true,
			reason: "mode_none",
		});
		expect(ev.unavailable).toBe(true);
		expect(ev.reason).toBe("mode_none");
		expect(ev.rms_db).toBeUndefined();
	});
});

describe("0.8.0 classified connect-error codes additive contract (Todo 30)", () => {
	test("every classified connect-error code is present", () => {
		for (const code of ["absent", "refused", "unreachable", "lost", "closed"]) {
			expect(CERASTREAM_CONNECT_ERROR_CODES).toContain(code);
		}
	});
});

describe("0.5.0 passthrough fields parse and round-trip", () => {
	test("a passthrough active_encode + non-applied set-bitrate parse", () => {
		const status = statusEventSchema.parse({
			type: "status",
			seq: 1,
			state: "streaming",
			streaming: true,
			active_encode: {
				codec: "h265",
				resolution: "1920x1080",
				framerate: 30,
				active_input: "video1",
				input_codec: "h265",
				passthrough: true,
				gop_probe_outcome: "eligible",
				gop_probe_ms: 1200,
			},
		});
		expect(status.active_encode?.passthrough).toBe(true);
		expect(status.active_encode?.gop_probe_outcome).toBe("eligible");

		const bitrate = setBitrateResultSchema.parse({
			applied: { max_bitrate: 6000 },
			bitrate_control: "source-fixed",
			reason: "passthrough",
		});
		expect(bitrate.bitrate_control).toBe("source-fixed");
		expect(bitrate.reason).toBe("passthrough");
	});

	test("a 0.4.0 active_encode (no passthrough fields) still parses", () => {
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
		expect(status.active_encode?.passthrough).toBeUndefined();
		expect(status.active_encode?.gop_probe_outcome).toBeUndefined();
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

// The 0.9.0 additive contract — one field, `reload-config` `audio.meter_device`,
// carrying the operator's audio-source selection down to the ALWAYS-IDLE level
// meter. Additive within `cerastream-ipc/1`: a prior consumer never sends it, and
// an engine that predates it ignores the key (its meter keeps auto-picking).
describe("0.9.0 idle-meter device preference (reload-config audio.meter_device)", () => {
	const audioShape = () =>
		Object.keys(reloadConfigParamsSchema.shape.audio.unwrap().shape);

	test("the field is on reload-config's audio section", () => {
		expect(audioShape()).toContain("meter_device");
	});

	test("absent, null and a named card are three distinguishable wire states", () => {
		const unchanged = reloadConfigParamsSchema.parse({
			audio: { delay_ms: 120 },
		});
		expect("meter_device" in (unchanged.audio ?? {})).toBe(false);

		const auto = reloadConfigParamsSchema.parse({
			audio: { meter_device: null },
		});
		expect(auto.audio?.meter_device).toBeNull();

		const picked = reloadConfigParamsSchema.parse({
			audio: { meter_device: "hw:CARD=usbaudio" },
		});
		expect(picked.audio?.meter_device).toBe("hw:CARD=usbaudio");
	});

	test("the result echoes the preference, and a legacy reload still parses", () => {
		const echoed = reloadConfigResultSchema.parse({
			applied: { audio: { meter_device: "hw:CARD=usbaudio" } },
		});
		expect(echoed.applied.audio?.meter_device).toBe("hw:CARD=usbaudio");

		const legacy = reloadConfigParamsSchema.parse({
			bitrate: { max_bitrate: 6000 },
			srt: { latency_ms: 2000 },
		});
		expect(legacy.audio).toBeUndefined();
	});

	test("a non-string, non-null preference is rejected", () => {
		expect(() =>
			reloadConfigParamsSchema.parse({ audio: { meter_device: 7 } }),
		).toThrow();
	});
});
