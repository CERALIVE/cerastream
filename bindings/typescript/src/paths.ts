import {
	CONTROL_SOCKET_NAME,
	DEFAULT_IPC_DIR,
	PREVIEW_SOCKET_NAME,
} from "./constants.js";
import { NotImplementedError } from "./errors.js";

// Socket-path + engine-exec helpers. These resolve the runtime IPC dir
// (CERASTREAM_IPC_DIR override, defaulting to /run/cerastream — ADR-0002 §3).
//
// Contract-stub (Task 17): the helpers throw NotImplementedError; the default
// path/name literals live as real constants in constants.ts. cerastream is a
// systemd-owned service (ADR-0005) — CeraUI connects to these sockets, it never
// spawns the engine, so `getCerastreamExec` exists only for parity/tooling.

/** Resolve the IPC runtime dir, honoring the {@link IPC_DIR_ENV} override. */
export function resolveIpcDir(_override?: string): string {
	throw new NotImplementedError("resolveIpcDir");
}

/** Resolve the control-plane socket path within the (possibly overridden) IPC dir. */
export function controlSocketPath(_dir?: string): string {
	throw new NotImplementedError("controlSocketPath");
}

/** Resolve the binary preview socket path within the (possibly overridden) IPC dir. */
export function previewSocketPath(_dir?: string): string {
	throw new NotImplementedError("previewSocketPath");
}

/** Resolve the cerastream engine executable path (optional dir override). */
export function getCerastreamExec(_dir?: string): string {
	throw new NotImplementedError("getCerastreamExec");
}

// Re-exported for callers that want the un-resolved defaults without the helpers.
export { DEFAULT_IPC_DIR, CONTROL_SOCKET_NAME, PREVIEW_SOCKET_NAME };
