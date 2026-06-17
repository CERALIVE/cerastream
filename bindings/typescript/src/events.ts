import { z } from "zod";
import {
	processErrorCodeSchema,
	processErrorSourceSchema,
} from "./errors.js";
import {
	captureDeviceSchema,
	inputModeSchema,
	mediaClassSchema,
	streamStateSchema,
} from "./types.js";

// Server → client `event` notifications, delivered after `subscribe-events`
// (schema.md "Events"). Each event is the inner `params` of an rpcEventSchema:
// { type, seq, … }. `type` discriminates; `seq` is a per-type monotonic counter.

const seq = z.number().int().nonnegative();

// status — stream state change + heartbeat
export const statusEventSchema = z.object({
	type: z.literal("status"),
	seq,
	state: streamStateSchema,
	streaming: z.boolean(),
	active_input: z.string().optional(),
});
export type StatusEvent = z.infer<typeof statusEventSchema>;

// switch — active input changed (manual or failover). media_class is additive
// (absent on legacy video-only emitters); switch-audio sets it to "audio".
export const switchEventSchema = z.object({
	type: z.literal("switch"),
	seq,
	active_input: z.string(),
	mode: inputModeSchema,
	reason: z.string().optional(),
	media_class: mediaClassSchema.optional(),
});
export type SwitchEvent = z.infer<typeof switchEventSchema>;

// device — GstDeviceMonitor hotplug
export const deviceEventSchema = z.object({
	type: z.literal("device"),
	seq,
	change: z.enum(["added", "removed"]),
	device: captureDeviceSchema,
});
export type DeviceEvent = z.infer<typeof deviceEventSchema>;

// bitrate — adaptive controller adjusted encode bitrate
export const bitrateEventSchema = z.object({
	type: z.literal("bitrate"),
	seq,
	current_bitrate: z.number().int(),
	max_bitrate: z.number().int(),
});
export type BitrateEvent = z.infer<typeof bitrateEventSchema>;

// srt-stats — periodic transport stats
export const srtStatsEventSchema = z.object({
	type: z.literal("srt-stats"),
	seq,
	rtt_ms: z.number(),
	send_buffer: z.number().int(),
	pkt_loss: z.number(),
});
export type SrtStatsEvent = z.infer<typeof srtStatsEventSchema>;

// error — runtime error (replaces stderr scraping). Tier 2 code; engine reports
// facts, CeraUI decides what to show (suppressIfSrtlaNotified is a client policy).
export const runtimeErrorEventSchema = z.object({
	type: z.literal("error"),
	seq,
	code: processErrorCodeSchema, // Tier 2 (errors.ts)
	source: processErrorSourceSchema,
	reason: z.string().optional(), // structured replacement for the stderr <reason>
});
export type RuntimeErrorEvent = z.infer<typeof runtimeErrorEventSchema>;

// preview — preview session lifecycle
export const previewEventSchema = z.object({
	type: z.literal("preview"),
	seq,
	session_id: z.string(),
	phase: z.string(),
});
export type PreviewEvent = z.infer<typeof previewEventSchema>;

/** Discriminated union of every v1 event payload (the inner `params`). */
export const eventParamsSchema = z.discriminatedUnion("type", [
	statusEventSchema,
	switchEventSchema,
	deviceEventSchema,
	bitrateEventSchema,
	srtStatsEventSchema,
	runtimeErrorEventSchema,
	previewEventSchema,
]);
export type EventParams = z.infer<typeof eventParamsSchema>;

/** Full event envelope: { jsonrpc, method:"event", params } with typed params. */
export const cerastreamEventSchema = z.object({
	jsonrpc: z.literal("2.0"),
	method: z.literal("event"),
	params: eventParamsSchema,
});
export type CerastreamEvent = z.infer<typeof cerastreamEventSchema>;

/** The seven event topics (schema.md "Events" table) — count-assertion source. */
export const EVENT_TOPICS = [
	"status",
	"switch",
	"device",
	"bitrate",
	"srt-stats",
	"error",
	"preview",
] as const;
export type EventTopicName = (typeof EVENT_TOPICS)[number];

/** topic → payload Zod schema. Tests assert every topic is represented here. */
export const eventSchemas = {
	status: statusEventSchema,
	switch: switchEventSchema,
	device: deviceEventSchema,
	bitrate: bitrateEventSchema,
	"srt-stats": srtStatsEventSchema,
	error: runtimeErrorEventSchema,
	preview: previewEventSchema,
} as const;
