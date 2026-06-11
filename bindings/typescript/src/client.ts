import { NotImplementedError } from "./errors.js";
import type { EventParams } from "./events.js";
import type { HelloResult } from "./envelope.js";
import type {
	ListDevicesParams,
	ListDevicesResult,
	PreviewSessionParams,
	PreviewSessionResult,
	ReloadConfigParams,
	ReloadConfigResult,
	SetBitrateParams,
	SetBitrateResult,
	StartParams,
	StartResult,
	StopParams,
	StopResult,
	SubscribeEventsParams,
	SubscribeEventsResult,
	SwitchInputParams,
	SwitchInputResult,
} from "./messages.js";

// The cerastream control-IPC client (ADR-0002). Contract-stub (Task 17): the
// CerastreamClient interface IS the public method surface; `connect` is the sole
// factory and throws NotImplementedError until the transport lands (Task 31).

/** Options for {@link connect}. All optional — `connect({})` is valid. */
export interface ConnectOptions {
	/** Control socket path override. Defaults to the resolved /run/cerastream/control.sock. */
	socketPath?: string;
	/** Client name/version reported in the mandatory `hello` handshake. */
	client?: string;
	/** Per-request timeout (ms). */
	requestTimeoutMs?: number;
	/** Auto-reconnect with capped backoff + re-subscribe on a dropped socket (ADR-0002 §6). */
	autoReconnect?: boolean;
}

/** Handler invoked for each server-pushed `event` after `subscribeEvents`. */
export type EventHandler = (event: EventParams) => void;

/** Subscription handle returned by {@link CerastreamClient.subscribeEvents}. */
export interface Subscription {
	/** The topics actually subscribed to. */
	readonly result: SubscribeEventsResult;
	/** Stop receiving events for this subscription. Idempotent. */
	close(): void;
}

/**
 * Bidirectional JSON-RPC 2.0 control client for cerastream. One method per v1
 * request plus the handshake. Server-push events arrive via `subscribeEvents`.
 */
export interface CerastreamClient {
	/** Negotiated handshake result (protocol + schema/engine versions). */
	readonly hello: HelloResult;

	/** Start the streaming pipeline (encode → bond → SRT). */
	start(params: StartParams): Promise<StartResult>;

	/** Stop the streaming pipeline. Idempotent. Stops the pipeline, NOT the OS process. */
	stop(params?: StopParams): Promise<StopResult>;

	/** Hot-reload engine config (replaces SIGHUP). Returns the applied config. */
	reloadConfig(params: ReloadConfigParams): Promise<ReloadConfigResult>;

	/** Hot-adjust max bitrate while streaming. Returns the post-clamp applied value. */
	setBitrate(params: SetBitrateParams): Promise<SetBitrateResult>;

	/** Switch the active capture source (manual) or hand selection to failover (auto). */
	switchInput(params: SwitchInputParams): Promise<SwitchInputResult>;

	/** Enumerate capture devices (GstDeviceMonitor, de-duped by device path). */
	listDevices(params?: ListDevicesParams): Promise<ListDevicesResult>;

	/** Subscribe to the live event stream; `handler` fires for each pushed event. */
	subscribeEvents(
		params: SubscribeEventsParams,
		handler: EventHandler,
	): Promise<Subscription>;

	/** Control a local preview session (WebCodecs binary tier / WebRTC signaling). */
	previewSession(params: PreviewSessionParams): Promise<PreviewSessionResult>;

	/** Close the control connection. Never respawns the engine (ADR-0005). */
	close(): Promise<void>;
}

/**
 * Connect to the cerastream control socket, run the mandatory `hello`
 * handshake, and return a {@link CerastreamClient}.
 *
 * Contract-stub: throws {@link NotImplementedError} until Task 31.
 */
export async function connect(
	_options?: ConnectOptions,
): Promise<CerastreamClient> {
	throw new NotImplementedError("connect");
}
