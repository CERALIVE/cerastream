import { z } from "zod";

/**
 * Thrown by every contract-stub function body (Task 17). The schema in this
 * package is real and frozen; the IPC client/transport is implemented in Task 31.
 * Every stub throws this so callers fail loud and honest, never silently no-op.
 */
export class NotImplementedError extends Error {
	constructor(symbol: string) {
		super(`${symbol}: not yet implemented`);
		this.name = "NotImplementedError";
	}
}

// ---- Tier 1: synchronous RPC errors (error response) ----
// Stable string `error.data.code` namespaced cerastream.<domain>.<reason>.
export const rpcErrorCodeSchema = z.enum([
	"cerastream.protocol.unsupported_version",
	"cerastream.params.invalid",
	"cerastream.state.not_streaming",
	"cerastream.state.already_streaming",
	"cerastream.device.not_found",
	"cerastream.bitrate.out_of_range",
	"cerastream.preview.unsupported_tier",
	"cerastream.internal",
]);
export type RpcErrorCode = z.infer<typeof rpcErrorCodeSchema>;

/**
 * Numeric JSON-RPC `error.code` for each Tier 1 string code (schema.md Error
 * codes table). `-32000…-32099` is the JSON-RPC application range; `-32602` /
 * `-32603` are the reserved invalid-params / internal-error codes.
 */
export const RPC_ERROR_NUMERIC: Readonly<Record<RpcErrorCode, number>> = {
	"cerastream.protocol.unsupported_version": -32000,
	"cerastream.params.invalid": -32602,
	"cerastream.state.not_streaming": -32001,
	"cerastream.state.already_streaming": -32002,
	"cerastream.device.not_found": -32003,
	"cerastream.bitrate.out_of_range": -32004,
	"cerastream.preview.unsupported_tier": -32005,
	"cerastream.internal": -32603,
};

// ---- Tier 2: asynchronous runtime error-event codes ----
// Maps 1:1 onto CeraUI's PROCESS_ERROR_CODES (the TRANSITIONAL stderr table) so
// Task 32 is a table swap, not a rewrite (ADR-0002 Error-Code Namespace).
export const processErrorCodeSchema = z.enum([
	"srtla_initial_connect_failed",
	"srtla_no_connections",
	"capture_audio_error",
	"capture_video_error",
	"pipeline_stall",
	"srt_connect_failed",
	"srt_connection_lost",
]);
export type ProcessErrorCode = z.infer<typeof processErrorCodeSchema>;

/** Origin of a Tier 2 runtime error (the notification channel CeraUI routes on). */
export const processErrorSourceSchema = z.enum(["srtla", "engine"]);
export type ProcessErrorSource = z.infer<typeof processErrorSourceSchema>;
