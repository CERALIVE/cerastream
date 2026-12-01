import { existsSync } from 'node:fs';
import {
	ATTEMPT_SCOPED_START_FEATURE,
	CONTROL_SOCKET_PATH,
	PROTOCOL_VERSION,
} from './constants.js';
import {
	type HelloResult,
	helloResultSchema,
	type RequestId,
	rpcErrorSchema,
	rpcResponseSchema,
} from './envelope.js';
import {
	type CerastreamConnectErrorCode,
	CerastreamConnectionError,
	CerastreamRpcError,
	CerastreamTimeoutError,
} from './errors.js';
import { type EventParams, eventParamsSchema } from './events.js';
import {
	type ChangeConfigParams,
	type ChangeConfigResult,
	changeConfigParamsSchema,
	changeConfigResultSchema,
	type EventTopic,
	type GetAudioMixResult,
	type GetCapabilitiesResult,
	getAudioMixResultSchema,
	getCapabilitiesResultSchema,
	type ListDevicesParams,
	type ListDevicesResult,
	type PreviewSessionParams,
	type PreviewSessionResult,
	type ReloadConfigParams,
	type ReloadConfigResult,
	type RequestKeyframeResult,
	requestKeyframeResultSchema,
	requestSchemas,
	type SetAudioMixParams,
	type SetAudioMixResult,
	type SetBitrateParams,
	type SetBitrateResult,
	type SetEdidProfileParams,
	type SetEdidProfileResult,
	type SetMeterTargetsParams,
	type SetMeterTargetsResult,
	type StartParams,
	type StartResult,
	type StopParams,
	type StopResult,
	type SubscribeEventsParams,
	type SubscribeEventsResult,
	type SwitchAudioParams,
	type SwitchAudioResult,
	type SwitchInputParams,
	type SwitchInputResult,
	setAudioMixResultSchema,
	setEdidProfileResultSchema,
	setMeterTargetsParamsSchema,
	setMeterTargetsResultSchema,
	startParamsSchema,
	startResultSchema,
	subscribeEventsParamsSchema,
	subscribeEventsResultSchema,
	switchAudioParamsSchema,
	switchAudioResultSchema,
} from './messages.js';
import {
	type CheckMicRoutesParams,
	type CheckMicRoutesResult,
	checkMicRoutesParamsSchema,
	checkMicRoutesResultSchema,
} from './mic-routes.js';
import { controlSocketPath } from './paths.js';
import { type ListSwitchTargetsResult, listSwitchTargetsResultSchema } from './session-switch.js';
import {
	type CancelStart,
	cancelStartSchema,
	type PrepareStartResult,
	prepareStartResultSchema,
} from './start-attempt.js';
import {
	type StopSettlementParams,
	type StopSettlementResult,
	stopSettlementParamsSchema,
	stopSettlementResultSchema,
} from './stop-settlement.js';
import { LineSocket } from './transport.js';

/** Options for {@link connect}. All optional — `connect({})` is valid. */
export interface ConnectOptions {
	/** Control socket path override. Defaults to the resolved /run/cerastream/control.sock. */
	socketPath?: string;
	/** Client name/version reported in the mandatory `hello` handshake. */
	client?: string;
	/** Per-request timeout (ms). Defaults to 10000. */
	requestTimeoutMs?: number;
	/** Auto-reconnect with capped backoff + re-subscribe on a dropped socket (ADR-0002 §6). */
	autoReconnect?: boolean;
	/** Initial reconnect backoff (ms). Defaults to 200. */
	reconnectInitialDelayMs?: number;
	/** Maximum reconnect backoff (ms). Defaults to 5000. */
	reconnectMaxDelayMs?: number;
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
 *
 * Every request method rejects with a {@link CerastreamRpcError} when the engine
 * returns a typed error, a {@link CerastreamTimeoutError} when no reply arrives
 * within the per-request timeout, or a {@link CerastreamConnectionError} when the
 * control socket is not open.
 */
export interface CerastreamClient {
	/** Negotiated handshake result (protocol + schema/engine versions). */
	readonly hello: HelloResult;

	/**
	 * Start the streaming pipeline (encode → bond → SRT).
	 * @param params Unified engine config (pipeline, SRT, bitrate, input).
	 * @returns The new session id and initial stream state.
	 * @throws {CerastreamRpcError} when params are invalid or already streaming.
	 */
	start(params: StartParams): Promise<StartResult>;

	/** Prepare one launch on the same socket that advertised attempt-scoped Start. */
	prepareStart(): Promise<PrepareStartResult>;

	/** Cancel only this attempt. Success does not imply that the device is Idle. */
	cancelStart(params: CancelStart): Promise<CancelStart>;
	/** Read the attempt and current Start fence. Gate on `STOP_SETTLEMENT_FEATURE`. */
	stopSettlement(params: StopSettlementParams): Promise<StopSettlementResult>;

	/**
	 * Stop the streaming pipeline. Idempotent. Stops the pipeline, NOT the OS process.
	 * @param params Optional stop reason recorded by the engine.
	 * @returns The stream state after the stop (`idle`).
	 */
	stop(params?: StopParams): Promise<StopResult>;

	/**
	 * Hot-reload engine config (replaces SIGHUP).
	 * @param params Partial bitrate/SRT/audio fields to update.
	 * @returns The post-clamp values actually applied.
	 * @throws {CerastreamRpcError} when a field is out of range (e.g. audio delay).
	 */
	reloadConfig(params: ReloadConfigParams): Promise<ReloadConfigResult>;

	/**
	 * Hot-adjust max bitrate while streaming.
	 * @param params The new bitrate ceiling, in kbps.
	 * @returns The post-clamp applied bitrate.
	 * @throws {CerastreamRpcError} when the value is out of the configured range.
	 */
	setBitrate(params: SetBitrateParams): Promise<SetBitrateResult>;
	requestKeyframe(): Promise<RequestKeyframeResult>;

	/** Apply partial per-input gain (dB), mute and delay (ms) updates. */
	setAudioMix(params: SetAudioMixParams): Promise<SetAudioMixResult>;

	/**
	 * Read the running mix session. Gate on `audio-mix-source-follow` in the running
	 * engine's features (and the `hello` schema version), not on the error code: an
	 * engine older than schema 0.27.0 has no such method and answers
	 * `cerastream.protocol.method_not_found`; one at schema 0.27.0 or later without the
	 * token answers `cerastream.internal` (not supported), never `audio-mix-inactive`;
	 * one that advertises it answers `audio-mix-inactive` (`cerastream.params.invalid`)
	 * when no mix runs.
	 */
	getAudioMix(): Promise<GetAudioMixResult>;
	/** Read-only observation. Require the running engine's `mic-route-check` token. */
	checkMicRoutes?(params: CheckMicRoutesParams): Promise<CheckMicRoutesResult>;

	/**
	 * Replace the idle per-input meter targets. Gate on `audio-idle-input-meters` in the
	 * running engine's features (and the `hello` schema version), not on the error code:
	 * an engine older than schema 0.27.0 has no such method and answers
	 * `cerastream.protocol.method_not_found`; one at schema 0.27.0 or later without the
	 * token answers `cerastream.internal` (not supported).
	 *
	 * On this connection a level received before the reply was published before the
	 * change, and when the list changed none published before it follows the reply. The
	 * order is of publication, not of sampling: a capture that stays open may publish a
	 * slightly older sample after the change, under an id that names its device. On
	 * another connection a level or hydration snapshot already picked for delivery when
	 * the change applied may still arrive.
	 */
	setMeterTargets(params: SetMeterTargetsParams): Promise<SetMeterTargetsResult>;

	/**
	 * Switch the live audio source, or with `input_id` re-bind that running mix leg
	 * to `audio_input_id` (`silence` included); require `audio-mix-source-follow` for `input_id`.
	 * @throws {CerastreamRpcError} `cerastream.audio.device_not_found` for an unknown device.
	 */
	switchAudio(params: SwitchAudioParams): Promise<SwitchAudioResult>;

	/**
	 * Switch the HDMI-RX EDID profile transactionally: write, byte-verify,
	 * persist, then re-read the device projection once the link has settled.
	 * @param params The profile to advertise.
	 * @returns The committed profile, the one it replaced, and the post-settle devices.
	 * @throws {CerastreamRpcError} `cerastream.params.invalid` prefixed
	 * `capture-active` while any capture leg is live — including when the driver
	 * itself refuses the write — and `hdmirx-unavailable` on a board with no receiver.
	 */
	setEdidProfile(params: SetEdidProfileParams): Promise<SetEdidProfileResult>;

	/**
	 * Switch the active capture source (manual) or hand selection to failover (auto).
	 * @param params The target input id and switch mode.
	 * @returns The input now active and the mode in effect.
	 * @throws {CerastreamRpcError} when the input id is unknown.
	 */
	switchInput(params: SwitchInputParams): Promise<SwitchInputResult>;
	listSwitchTargets(): Promise<ListSwitchTargetsResult>;

	/**
	 * Enumerate capture devices (GstDeviceMonitor, de-duped by device path).
	 * @param params Optional media-class filter.
	 * @returns The discovered capture devices.
	 */
	listDevices(params?: ListDevicesParams): Promise<ListDevicesResult>;

	/**
	 * Read the engine's additive capability contract, including local preview
	 * availability. This request intentionally sits outside the frozen v1 map.
	 */
	getCapabilities(): Promise<GetCapabilitiesResult>;

	/**
	 * Reconfigure the LIVE session as one transaction (resolution, framerate,
	 * codec, pipeline, source). Also sits outside the frozen v1 map.
	 *
	 * Resolves for every phase the transaction reached — including
	 * `rollback_failed`, an honest terminal outcome. Callers must branch on
	 * `result.phase`, not on whether the promise settled. The engine's declared
	 * worst-case transaction bound is 65 000 ms, so size any caller-side deadline
	 * from that, not from the default per-request timeout.
	 * @param params A delta of the live config; absent field ⇒ keep live value.
	 * @throws {CerastreamRpcError} ONLY when the transaction never started (not
	 * streaming, a concurrent change, or an empty/invalid delta).
	 */
	changeConfig(params: ChangeConfigParams): Promise<ChangeConfigResult>;

	/**
	 * Subscribe to the live event stream; `handler` fires for each pushed event.
	 * @param params The topics to subscribe to (absent ⇒ all topics).
	 * @param handler Invoked for every matching server-pushed event.
	 * @returns A {@link Subscription} whose `close()` stops delivery.
	 */
	subscribeEvents(params: SubscribeEventsParams, handler: EventHandler): Promise<Subscription>;

	/**
	 * Control a local preview session (WebCodecs binary tier / WebRTC signaling).
	 * @param params The session action (start/stop/signal) and its fields.
	 * @returns The session id, tier, and how to reach the preview media.
	 * @throws {CerastreamRpcError} when the requested tier is unavailable.
	 */
	previewSession(params: PreviewSessionParams): Promise<PreviewSessionResult>;

	/**
	 * Close the control connection. Never respawns the engine (ADR-0005).
	 * @returns A promise that resolves once the socket is closed.
	 */
	close(): Promise<void>;
}

interface Pending {
	method: string;
	proof?: { socket: LineSocket; deadline: number };
	resolve(value: unknown): void;
	reject(err: Error): void;
	timer: ReturnType<typeof setTimeout>;
}

interface ActiveSubscription extends Subscription {
	readonly handler: EventHandler;
	readonly topics: EventTopic[];
	readonly snapshot: boolean;
}

const DEFAULTS = {
	requestTimeoutMs: 10_000,
	reconnectInitialDelayMs: 200,
	reconnectMaxDelayMs: 5_000,
} as const;

const proofSuccessEnvelopeSchema = rpcResponseSchema.strict();
const proofErrorEnvelopeSchema = rpcErrorSchema.strict();
const verifiedStartResultSchema = startResultSchema.required({ attempt_id: true }).strict();

class ClientImpl implements CerastreamClient {
	hello!: HelloResult;

	private socket: LineSocket | undefined;
	private scopedSocket: LineSocket | undefined;
	private readonly prepared = new Map<string, number>();
	private nextId = 1;
	private readonly pending = new Map<RequestId, Pending>();
	private readonly subscriptions = new Set<ActiveSubscription>();
	private intentionalClose = false;
	private reconnecting = false;

	private readonly socketPath: string;
	private readonly clientName: string;
	private readonly requestTimeoutMs: number;
	private readonly autoReconnect: boolean;
	private readonly reconnectInitialDelayMs: number;
	private readonly reconnectMaxDelayMs: number;

	constructor(options: ConnectOptions) {
		this.socketPath = options.socketPath ?? safeControlSocketPath();
		this.clientName = options.client ?? '@ceralive/cerastream';
		this.requestTimeoutMs = options.requestTimeoutMs ?? DEFAULTS.requestTimeoutMs;
		this.autoReconnect = options.autoReconnect ?? false;
		this.reconnectInitialDelayMs =
			options.reconnectInitialDelayMs ?? DEFAULTS.reconnectInitialDelayMs;
		this.reconnectMaxDelayMs = options.reconnectMaxDelayMs ?? DEFAULTS.reconnectMaxDelayMs;
	}

	async init(): Promise<void> {
		await this.openSocket();
		try {
			this.hello = await this.handshake();
		} catch (error) {
			await this.close();
			throw error;
		}
	}

	private async openSocket(): Promise<void> {
		const socket = new LineSocket(this.socketPath);
		try {
			await socket.open({
				onLine: (line) => this.onLine(socket, line),
				onClose: (err) => this.onClose(err),
			});
		} catch (err) {
			throw new CerastreamConnectionError(
				`failed to connect to cerastream control socket at ${this.socketPath}`,
				err,
				classifyConnectError(err, this.socketPath),
			);
		}
		this.socket = socket;
	}

	private async handshake(): Promise<HelloResult> {
		const raw = await this.rawRequest('hello', {
			protocol: PROTOCOL_VERSION,
			client: this.clientName,
		});
		return helloResultSchema.parse(raw);
	}

	async start(params: StartParams): Promise<StartResult> {
		const parsed = startParamsSchema.parse(params);
		if (parsed.attempt_id === undefined) {
			if (parsed.mic_route_proofs !== undefined) {
				throw new CerastreamConnectionError(
					'Verified Start requires a prepared attempt',
					undefined,
					'lost',
				);
			}
			return startResultSchema.parse(await this.rawRequest('start', parsed));
		}
		const socket = this.socket;
		if (!socket || socket !== this.scopedSocket || !this.prepared.has(parsed.attempt_id)) {
			throw new CerastreamConnectionError(
				'Start attempt was not prepared on this socket',
				undefined,
				'lost',
			);
		}
		const method = parsed.mic_route_proofs === undefined ? 'start' : 'start-verified';
		const raw = await this.rawRequest(method, parsed);
		const result =
			method === 'start-verified'
				? verifiedStartResultSchema.parse(raw)
				: startResultSchema.parse(raw);
		if (result.attempt_id !== parsed.attempt_id) {
			throw new CerastreamConnectionError(
				'Start reply did not echo the attempt ID',
				undefined,
				'lost',
			);
		}
		return result;
	}
	async prepareStart(): Promise<PrepareStartResult> {
		const socket = this.socket;
		if (!socket || socket !== this.scopedSocket) {
			throw new CerastreamConnectionError(
				'attempt-scoped Start was not negotiated on this socket',
				undefined,
				'lost',
			);
		}
		const prepared = prepareStartResultSchema.parse(
			await this.rawRequest('prepare-start', undefined),
		);
		if (socket !== this.socket) {
			throw new CerastreamConnectionError(
				'Start preparation socket was replaced',
				undefined,
				'lost',
			);
		}
		const now = performance.now();
		for (const [id, expires] of this.prepared) {
			if (expires <= now) this.prepared.delete(id);
		}
		this.prepared.set(prepared.attempt_id, now + prepared.expires_in_ms);
		return prepared;
	}
	async cancelStart(params: CancelStart): Promise<CancelStart> {
		const parsed = cancelStartSchema.parse(params);
		const result = cancelStartSchema.parse(await this.rawRequest('cancel-start', parsed));
		if (result.attempt_id !== parsed.attempt_id) {
			throw new CerastreamConnectionError(
				'Cancel reply did not echo the attempt ID',
				undefined,
				'lost',
			);
		}
		return result;
	}
	async stopSettlement(params: StopSettlementParams): Promise<StopSettlementResult> {
		const parsed = stopSettlementParamsSchema.parse(params);
		const result = stopSettlementResultSchema.parse(
			await this.rawRequest('stop-settlement', parsed),
		);
		if (result.attempt_id !== parsed.attempt_id) {
			throw new CerastreamConnectionError(
				'Stop settlement reply did not echo the attempt ID',
				undefined,
				'lost',
			);
		}
		return result;
	}
	stop(params?: StopParams): Promise<StopResult> {
		return this.call('stop', params);
	}
	reloadConfig(params: ReloadConfigParams): Promise<ReloadConfigResult> {
		return this.call('reload-config', params);
	}
	setBitrate(params: SetBitrateParams): Promise<SetBitrateResult> {
		return this.call('set-bitrate', params);
	}
	async requestKeyframe(): Promise<RequestKeyframeResult> {
		return requestKeyframeResultSchema.parse(await this.rawRequest('request-keyframe', {}));
	}
	async setAudioMix(params: SetAudioMixParams): Promise<SetAudioMixResult> {
		return setAudioMixResultSchema.parse(await this.rawRequest('set-audio-mix', params));
	}
	async getAudioMix(): Promise<GetAudioMixResult> {
		return getAudioMixResultSchema.parse(await this.rawRequest('get-audio-mix', {}));
	}
	async checkMicRoutes(params: CheckMicRoutesParams): Promise<CheckMicRoutesResult> {
		const request = checkMicRoutesParamsSchema.parse(params);
		const operation = request.operation;
		return checkMicRoutesResultSchema
			.refine(
				(reply) =>
					operation.kind !== 'verify' ||
					reply.status !== 'checked' ||
					(reply.proofs.length === operation.expected.length &&
						reply.proofs.every((proof, index) => proof === operation.expected[index])),
				'microphone verification reply did not match the requested proof batch',
			)
			.parse(await this.rawRequest('check-mic-routes', request));
	}
	async setMeterTargets(params: SetMeterTargetsParams): Promise<SetMeterTargetsResult> {
		return setMeterTargetsResultSchema.parse(
			await this.rawRequest('set-meter-targets', setMeterTargetsParamsSchema.parse(params)),
		);
	}
	async switchAudio(params: SwitchAudioParams): Promise<SwitchAudioResult> {
		return switchAudioResultSchema.parse(
			await this.rawRequest('switch-audio', switchAudioParamsSchema.parse(params)),
		);
	}
	async setEdidProfile(params: SetEdidProfileParams): Promise<SetEdidProfileResult> {
		return setEdidProfileResultSchema.parse(await this.rawRequest('hdmirx.setEdidProfile', params));
	}
	switchInput(params: SwitchInputParams): Promise<SwitchInputResult> {
		return this.call('switch-input', params);
	}
	listDevices(params?: ListDevicesParams): Promise<ListDevicesResult> {
		return this.call('list-devices', params);
	}
	async listSwitchTargets(): Promise<ListSwitchTargetsResult> {
		return listSwitchTargetsResultSchema.parse(await this.rawRequest('list-switch-targets', {}));
	}
	async getCapabilities(): Promise<GetCapabilitiesResult> {
		const socket = this.socket;
		const caps = getCapabilitiesResultSchema.parse(
			await this.rawRequest('get-capabilities', undefined),
		);
		if (socket === this.socket) {
			this.scopedSocket = caps.features?.includes(ATTEMPT_SCOPED_START_FEATURE)
				? socket
				: undefined;
		}
		return caps;
	}
	async changeConfig(params: ChangeConfigParams): Promise<ChangeConfigResult> {
		return changeConfigResultSchema.parse(
			await this.rawRequest('change-config', changeConfigParamsSchema.parse(params)),
		);
	}
	previewSession(params: PreviewSessionParams): Promise<PreviewSessionResult> {
		return this.call('preview-session', params);
	}

	async subscribeEvents(
		params: SubscribeEventsParams,
		handler: EventHandler,
	): Promise<Subscription> {
		const parsed = subscribeEventsParamsSchema.parse(params);
		return this.request('subscribe-events', parsed, (value) => {
			// The next NDJSON line may already be in this same socket read.
			const result = subscribeEventsResultSchema.parse(value);
			const sub: ActiveSubscription = {
				result,
				handler,
				topics: result.subscribed,
				snapshot: parsed.snapshot === true && result.subscribed.includes('status'),
				close: () => {
					this.subscriptions.delete(sub);
				},
			};
			this.subscriptions.add(sub);
			return sub;
		});
	}

	async close(): Promise<void> {
		this.intentionalClose = true;
		this.scopedSocket = undefined;
		this.prepared.clear();
		for (const sub of this.subscriptions) sub.close();
		const conn = new CerastreamConnectionError('client closed', undefined, 'closed');
		this.rejectAllPending(conn);
		this.socket?.close();
		this.socket = undefined;
	}

	// Typed request: validate params, send, validate the result against the
	// frozen Zod contract (TS → engine and engine → TS over the same schema).
	private async call<M extends keyof typeof requestSchemas>(
		method: M,
		params: unknown,
	): Promise<ReturnType<(typeof requestSchemas)[M]['result']['parse']>> {
		const pair = requestSchemas[method];
		const parsedParams = pair.params.parse(params);
		const raw = await this.rawRequest(method, parsedParams as Record<string, unknown> | undefined);
		return pair.result.parse(raw) as ReturnType<(typeof requestSchemas)[M]['result']['parse']>;
	}

	private rawRequest(method: string, params: unknown): Promise<unknown> {
		return this.request(method, params, (value) => value);
	}

	private request<T>(method: string, params: unknown, decode: (value: unknown) => T): Promise<T> {
		const socket = this.socket;
		if (!socket) {
			return Promise.reject(
				new CerastreamConnectionError('control connection is not open', undefined, 'closed'),
			);
		}
		const id = this.nextId++;
		const envelope: Record<string, unknown> = {
			jsonrpc: '2.0',
			id,
			method,
		};
		if (params !== undefined) envelope.params = params;

		return new Promise<T>((resolve, reject) => {
			const timer = setTimeout(() => {
				this.pending.delete(id);
				reject(new CerastreamTimeoutError(method, this.requestTimeoutMs));
			}, this.requestTimeoutMs);
			this.pending.set(id, {
				method,
				...(method === 'check-mic-routes' || method === 'start-verified'
					? { proof: { socket, deadline: performance.now() + this.requestTimeoutMs } }
					: {}),
				resolve(value) {
					try {
						resolve(decode(value));
					} catch (error) {
						reject(
							error instanceof Error ? error : new CerastreamConnectionError('invalid response'),
						);
					}
				},
				reject,
				timer,
			});
			try {
				socket.send(JSON.stringify(envelope));
			} catch (err) {
				clearTimeout(timer);
				this.pending.delete(id);
				reject(new CerastreamConnectionError('failed to write request', err, 'lost'));
			}
		});
	}

	private onLine(socket: LineSocket, line: string): void {
		let msg: unknown;
		try {
			msg = JSON.parse(line);
		} catch {
			return; // a non-JSON line is not addressable to any request; drop it.
		}
		if (!isObject(msg)) return;

		const id = msg.id;
		const pending =
			typeof id === 'number' || typeof id === 'string' ? this.pending.get(id) : undefined;
		if (pending?.proof && (typeof id === 'number' || typeof id === 'string')) {
			if (pending.proof.socket !== socket || this.socket !== socket) return;
			this.pending.delete(id);
			clearTimeout(pending.timer);
			if (performance.now() >= pending.proof.deadline) {
				pending.reject(new CerastreamTimeoutError(pending.method, this.requestTimeoutMs));
				return;
			}
			const success = proofSuccessEnvelopeSchema.safeParse(msg);
			if (success.success && 'result' in msg) {
				pending.resolve(success.data.result);
				return;
			}
			const failure = proofErrorEnvelopeSchema.safeParse(msg);
			if (failure.success) {
				const { error } = failure.data;
				pending.reject(
					new CerastreamRpcError(error.code, error.message, error.data?.code, id, error.data),
				);
				return;
			}
			pending.reject(new CerastreamConnectionError('invalid microphone proof response envelope'));
			return;
		}

		if (msg.method === 'event') {
			this.dispatchEvent(msg.params);
			return;
		}

		if (!('id' in msg)) return;
		const legacyId = msg.id as RequestId | null;

		if ('error' in msg) {
			this.settleError(msg);
			return;
		}
		if ('result' in msg && legacyId != null) {
			const pending = this.pending.get(legacyId);
			if (!pending) return;
			this.pending.delete(legacyId);
			clearTimeout(pending.timer);
			const parsed = rpcResponseSchema.safeParse(msg);
			if (parsed.success) pending.resolve(parsed.data.result);
			else pending.resolve((msg as { result: unknown }).result);
		}
	}

	private settleError(msg: object): void {
		const parsed = rpcErrorSchema.safeParse(msg);
		if (!parsed.success) return;
		const { id, error } = parsed.data;
		const rpcErr = new CerastreamRpcError(
			error.code,
			error.message,
			error.data?.code,
			id,
			error.data,
		);
		if (id == null) return; // parse error with null id — no request to settle.
		const pending = this.pending.get(id);
		if (!pending) return;
		this.pending.delete(id);
		clearTimeout(pending.timer);
		pending.reject(rpcErr);
	}

	private dispatchEvent(params: unknown): void {
		const parsed = eventParamsSchema.safeParse(params);
		if (!parsed.success) return;
		const event = parsed.data;
		const snapshot = event.type === 'status' && event.snapshot === true;
		for (const sub of this.subscriptions) {
			if (sub.topics.includes(event.type) && (!snapshot || sub.snapshot)) sub.handler(event);
		}
	}

	private onClose(err?: Error): void {
		this.socket = undefined;
		this.scopedSocket = undefined;
		this.prepared.clear();
		if (this.intentionalClose) return;
		const conn = new CerastreamConnectionError('control connection lost', err, 'lost');
		this.rejectAllPending(conn);
		if (this.autoReconnect) void this.reconnectLoop();
	}

	private rejectAllPending(err: Error): void {
		for (const [, pending] of this.pending) {
			clearTimeout(pending.timer);
			pending.reject(err);
		}
		this.pending.clear();
	}

	private async reconnectLoop(): Promise<void> {
		if (this.reconnecting) return;
		this.reconnecting = true;
		let delay = this.reconnectInitialDelayMs;
		while (!this.intentionalClose) {
			await sleep(delay);
			if (this.intentionalClose) break;
			try {
				await this.openSocket();
				this.hello = await this.handshake();
				await this.resubscribe();
				this.reconnecting = false;
				return;
			} catch {
				this.socket?.close();
				this.socket = undefined;
				delay = Math.min(delay * 2, this.reconnectMaxDelayMs);
			}
		}
		this.reconnecting = false;
	}

	private async resubscribe(): Promise<void> {
		const topics = new Set<EventTopic>();
		let snapshot = false;
		for (const sub of this.subscriptions) {
			for (const topic of sub.topics) topics.add(topic);
			snapshot ||= sub.snapshot;
		}
		if (topics.size === 0) return;
		await this.rawRequest('subscribe-events', {
			topics: [...topics],
			...(snapshot ? { snapshot } : {}),
		});
	}
}

function safeControlSocketPath(): string {
	try {
		return controlSocketPath();
	} catch {
		return CONTROL_SOCKET_PATH;
	}
}

function isObject(value: unknown): value is Record<string, unknown> {
	return typeof value === 'object' && value !== null;
}

// Classify a connect-time transport failure into a stable machine code. Bun's
// `connect` collapses several distinct errors onto ENOENT and does not reliably
// surface ECONNREFUSED for a stale AF_UNIX socket, so an explicit errno is
// honored when present, then the socket file's presence disambiguates: a path
// that is gone is `absent` (engine not up yet), a path that still exists but
// won't accept is `refused` (a crashed/stale listener).
function classifyConnectError(err: unknown, socketPath: string): CerastreamConnectErrorCode {
	const raw = isObject(err) ? err.code : undefined;
	if (raw === 'ECONNREFUSED') return 'refused';
	if (raw === 'EACCES' || raw === 'EPERM') return 'unreachable';
	return existsSync(socketPath) ? 'refused' : 'absent';
}

function sleep(ms: number): Promise<void> {
	return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * Connect to the cerastream control socket, run the mandatory `hello`
 * handshake, and return a {@link CerastreamClient}.
 * @param options Optional socket path, client name, timeout, and reconnect knobs.
 * @returns A connected, handshaked {@link CerastreamClient}.
 * @throws {CerastreamConnectionError} when the control socket cannot be reached.
 */
export async function connect(options?: ConnectOptions): Promise<CerastreamClient> {
	const client = new ClientImpl(options ?? {});
	await client.init();
	return client;
}
