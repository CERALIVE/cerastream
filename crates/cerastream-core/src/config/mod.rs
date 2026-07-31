//! Engine configuration: native TOML with transparent legacy-INI migration.
//!
//! The schema mirrors ceracoder's `config.c` (`[general] [srt] [adaptive] [aimd]`)
//! and extends it with cerastream-only sections (`[ipc] [preview] [switching]`).
//! Defaults match `config.c:config_init_defaults`; field names align with the
//! `@ceralive/cerastream` IPC contract (ADR-0002 / `docs/adr/schema.md`).
//!
//! Two formats are supported: **TOML** (native, read+write) and **INI** (legacy
//! ceracoder, read-only — migrated to TOML via [`migrate_file`]). There is no
//! YAML/JSON format. Missing keys fall back to defaults (ceracoder semantics); a
//! present-but-invalid value is a typed [`ConfigError`], never a silent default.

mod error;
mod ini;

pub use error::{ConfigError, ConfigFormat, FieldError, ValidationErrors};

use serde::{Deserialize, Serialize};
use std::path::Path;

// Defaults — ceracoder config.c:config_init_defaults (DEF_* macros).
const DEF_MIN_BITRATE: u32 = 300;
const DEF_MAX_BITRATE: u32 = 6000;
const DEF_SRT_LATENCY: u32 = 2000;
const DEF_ADAPTIVE_INCR_STEP: u32 = 30;
const DEF_ADAPTIVE_DECR_STEP: u32 = 100;
const DEF_ADAPTIVE_INCR_INT: u32 = 500;
const DEF_ADAPTIVE_DECR_INT: u32 = 200;
const DEF_ADAPTIVE_LOSS_TH: f64 = 0.5;
const DEF_AIMD_INCR_STEP: u32 = 50;
const DEF_AIMD_DECR_MULT: f64 = 0.75;
const DEF_AIMD_INCR_INT: u32 = 500;
const DEF_AIMD_DECR_INT: u32 = 200;
const DEF_IPC_SOCKET_DIR: &str = "/run/cerastream";

// Egress spool-ring defaults (Task 29). The spool is OFF by default: a fresh
// install ships zero impact on the live path. The 1 GiB ring + 512 MiB reserve
// pair provably cannot fill the `/data` partition (2048 MiB floor — see
// image-building-pipeline `docs/partition-contract.md`).
const DEF_SPOOL_ENABLED: bool = false;
const DEF_SPOOL_MAX_BYTES: u64 = 1_073_741_824; // 1 GiB
const DEF_SPOOL_DATA_RESERVE_BYTES: u64 = 536_870_912; // 512 MiB
/// Default spool root on the durable `/data` partition (survives A/B OTA).
pub const DEF_SPOOL_DIR: &str = "/data/ceralive/spool";

/// SRT latency floor/ceiling (ms) — ceracoder.conf.example "Range: 100-10000",
/// matching the IPC `latency_ms` bound in `docs/adr/schema.md`.
pub const SRT_LATENCY_MIN: u32 = 100;
pub const SRT_LATENCY_MAX: u32 = 10_000;

/// Bitrate-control algorithm. Re-used from ceracoder; mirrors the IPC
/// `balancerAlgorithmSchema` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Balancer {
    #[default]
    Adaptive,
    Fixed,
    Aimd,
}

/// Local-preview delivery tier (ADR-0002 §5): `webcodecs` for the device/LAN
/// binary bridge, `webrtc` for the remote attach-on-demand path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewTier {
    #[default]
    Webcodecs,
    Webrtc,
}

/// Input-switching mode: `manual` (explicit `switch-input`) or `auto`
/// (priority-based failover). Mirrors the IPC `inputModeSchema` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputMode {
    #[default]
    Manual,
    Auto,
}

/// Egress relay protocol — byte-for-byte CeraUI's `relay.schema.ts`
/// (`RELAY_PROTOCOLS = ['srtla', 'srt', 'rist']`). Selects which transport the
/// engine opens (`cerastream-transport::make_transport`). The engine's first-boot
/// default is `srt` (direct single-link), preserving the pre-routing behaviour; the
/// `rist` path is live only when the engine is built `--features rist`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RelayProtocol {
    Srtla,
    #[default]
    Srt,
    Rist,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub min_bitrate: u32,
    pub max_bitrate: u32,
    pub balancer: Balancer,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            min_bitrate: DEF_MIN_BITRATE,
            max_bitrate: DEF_MAX_BITRATE,
            balancer: Balancer::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SrtConfig {
    pub latency: u32,
    pub relay_protocol: RelayProtocol,
}

impl Default for SrtConfig {
    fn default() -> Self {
        Self {
            latency: DEF_SRT_LATENCY,
            relay_protocol: RelayProtocol::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdaptiveConfig {
    pub incr_step: u32,
    pub decr_step: u32,
    pub incr_interval: u32,
    pub decr_interval: u32,
    pub loss_threshold: f64,
}

impl Default for AdaptiveConfig {
    fn default() -> Self {
        Self {
            incr_step: DEF_ADAPTIVE_INCR_STEP,
            decr_step: DEF_ADAPTIVE_DECR_STEP,
            incr_interval: DEF_ADAPTIVE_INCR_INT,
            decr_interval: DEF_ADAPTIVE_DECR_INT,
            loss_threshold: DEF_ADAPTIVE_LOSS_TH,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AimdConfig {
    pub incr_step: u32,
    pub decr_mult: f64,
    pub incr_interval: u32,
    pub decr_interval: u32,
}

impl Default for AimdConfig {
    fn default() -> Self {
        Self {
            incr_step: DEF_AIMD_INCR_STEP,
            decr_mult: DEF_AIMD_DECR_MULT,
            incr_interval: DEF_AIMD_INCR_INT,
            decr_interval: DEF_AIMD_DECR_INT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IpcConfig {
    pub socket_dir: String,
}

impl Default for IpcConfig {
    fn default() -> Self {
        Self {
            socket_dir: DEF_IPC_SOCKET_DIR.to_string(),
        }
    }
}

/// Default cap on concurrent remote (webrtc) preview sessions.
pub const DEF_MAX_REMOTE_PREVIEWS: usize = 2;

/// Default TCP port the local WebCodecs/MSE preview WebSocket server binds
/// (`run.rs`, Todo 13). Mirrors CeraUI's `DEFAULT_PREVIEW_PORT` in
/// `apps/frontend/src/lib/env/index.ts` (the browser dials `ws://<host>:9997`).
/// `port = None` (or `0`) disables the bind entirely; `enabled = false` does too.
pub const DEF_PREVIEW_PORT: u16 = 9997;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PreviewConfig {
    pub enabled: bool,
    /// TCP port for the local preview WebSocket server. `None`/`0` skips the bind
    /// (as does `enabled = false`); defaults to [`DEF_PREVIEW_PORT`]. Additive
    /// (Todo 13) — an old config without the key keeps the default via serde.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub tier: PreviewTier,
    /// STUN URI for the remote (webrtc) tier. Defaults to `None` — host-ICE-only,
    /// no STUN (ADR-0006 §5, the LAN policy). An explicit URI is possible for a
    /// non-LAN experiment but is never a default and never shipped on.
    pub stun_server: Option<String>,
    /// Concurrent remote-preview cap; a request past it is a typed rejection.
    pub max_remote_sessions: usize,
}

impl Default for PreviewConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: Some(DEF_PREVIEW_PORT),
            tier: PreviewTier::default(),
            stun_server: None,
            max_remote_sessions: DEF_MAX_REMOTE_PREVIEWS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SwitchingConfig {
    pub mode: InputMode,
}

/// Disk-backed bounded egress spool ring (Task 29). App-side, NOT a GStreamer
/// buffer element: it sits beside the appsink→transport path and is engaged only
/// when every egress link is down (Task 31). `enabled = false` bypasses it
/// completely — the live path is byte-identical to a build without it.
///
/// The effective ring budget is `min(max_bytes, free(dir) − data_reserve_bytes)`,
/// so `data_reserve_bytes` is the hard `/data` floor the ring never crosses: once
/// free space drops below it the ring stops accepting writes and only drains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpoolConfig {
    pub enabled: bool,
    pub max_bytes: u64,
    pub data_reserve_bytes: u64,
    pub dir: String,
}

impl Default for SpoolConfig {
    fn default() -> Self {
        Self {
            enabled: DEF_SPOOL_ENABLED,
            max_bytes: DEF_SPOOL_MAX_BYTES,
            data_reserve_bytes: DEF_SPOOL_DATA_RESERVE_BYTES,
            dir: DEF_SPOOL_DIR.to_string(),
        }
    }
}

/// Accepted `[platform] hardware` tokens, in the CeraUI `setup.hw` vocabulary.
///
/// This list is the single source of truth for the config vocabulary and MUST
/// stay in lockstep with `cerastream_hal::HardwareKind::from_identity`.
/// `cerastream-core` cannot depend on `cerastream-hal` (the dependency points the
/// other way — hal → core), so the vocabulary is mirrored here as plain tokens and
/// the `cerastream` bin maps a validated token onto a `HardwareKind` via the hal
/// parser. A lockstep test in the bin asserts hal accepts every token below.
pub const PLATFORM_HARDWARE_TOKENS: &[&str] = &["rk3588", "jetson", "n100", "generic"];

/// Hardware-platform selector (ADR-0002 additive `[platform]` section, Todo 38).
///
/// `hardware = None` (the key/section absent) means "auto-detect at engine start"
/// — the `cerastream` bin probes `/proc/device-tree/model` + DMI and fails safe to
/// the `generic` (software) profile on an unknown/unreadable host. A present value
/// MUST be one of [`PLATFORM_HARDWARE_TOKENS`] (case-insensitive, whitespace
/// trimmed) or config load fails with a typed `platform.hardware` field error —
/// never a silent generic fallback.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PlatformConfig {
    /// Explicit hardware selector token, or `None` to auto-detect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware: Option<String>,
}

impl PlatformConfig {
    /// Whether the section carries no explicit selection (auto-detect mode). Used
    /// as the `skip_serializing_if` predicate on [`Config::platform`] so a default
    /// config omits the `[platform]` table entirely, keeping serialized output
    /// byte-stable with pre-Todo-38 configs.
    #[must_use]
    fn is_unset(&self) -> bool {
        self.hardware.is_none()
    }
}

/// Privileged device-recovery escalations (Task 41).
///
/// `usb_reprobe_enabled` gates the device-level `authorized` 0→1 toggle used to
/// recover a USB capture device that still has a driver bound but has lost its
/// `/dev/video*` node. It defaults to **off** and MUST stay off until the
/// recovery has been proven to work against the real state on real hardware:
/// the toggle is a logical disconnect, so enabling it on the strength of
/// fault-injection evidence alone would risk flapping a working bus to chase a
/// fault that has been observed exactly once and never reproduced.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RecoveryConfig {
    pub usb_reprobe_enabled: bool,
}

impl RecoveryConfig {
    /// `skip_serializing_if` predicate: a default (all-off) section emits no
    /// `[recovery]` table, keeping serialized output byte-stable with configs
    /// written before this section existed.
    #[must_use]
    fn is_default(&self) -> bool {
        !self.usb_reprobe_enabled
    }
}

/// Full engine configuration. Each field is a TOML table; missing tables/keys
/// resolve to their `Default` (ceracoder missing-key semantics).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub srt: SrtConfig,
    pub adaptive: AdaptiveConfig,
    pub aimd: AimdConfig,
    pub ipc: IpcConfig,
    pub preview: PreviewConfig,
    pub switching: SwitchingConfig,
    pub spool: SpoolConfig,
    /// Privileged recovery escalations (Task 41). Skipped when default so an
    /// untouched config emits no `[recovery]` table.
    #[serde(skip_serializing_if = "RecoveryConfig::is_default")]
    pub recovery: RecoveryConfig,
    /// Hardware-platform selector (Todo 38). Serialization is skipped when unset so
    /// a default/auto-detect config emits no `[platform]` table (byte-stable).
    #[serde(skip_serializing_if = "PlatformConfig::is_unset")]
    pub platform: PlatformConfig,
}

impl Config {
    /// Parse native TOML, then validate ranges.
    ///
    /// # Errors
    /// [`ConfigError::Parse`] on malformed TOML or an unknown enum value;
    /// [`ConfigError::Validation`] on out-of-range values.
    pub fn from_toml_str(s: &str) -> Result<Self, ConfigError> {
        let cfg: Config = toml::from_str(s).map_err(|e| ConfigError::Parse {
            format: ConfigFormat::Toml,
            message: e.to_string(),
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Parse legacy ceracoder INI, then validate ranges. Unknown keys/sections are
    /// ignored (ceracoder semantics); a non-numeric value for a numeric key is a
    /// typed error, never a silent zero.
    ///
    /// # Errors
    /// [`ConfigError::Validation`] aggregating bad-value and out-of-range errors.
    pub fn from_ini_str(s: &str) -> Result<Self, ConfigError> {
        ini::parse_ini(s)
    }

    /// Serialize to native TOML.
    ///
    /// # Errors
    /// [`ConfigError::Parse`] if serialization fails (should not happen for a
    /// valid struct).
    pub fn to_toml_string(&self) -> Result<String, ConfigError> {
        toml::to_string_pretty(self).map_err(|e| ConfigError::Parse {
            format: ConfigFormat::Toml,
            message: e.to_string(),
        })
    }

    /// Load from a file, dispatching on [`ConfigFormat::detect`].
    ///
    /// # Errors
    /// [`ConfigError::Io`] if the file cannot be read; parse/validation errors
    /// otherwise.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path).map_err(|e| ConfigError::Io {
            path: path.display().to_string(),
            source: e,
        })?;
        match ConfigFormat::detect(path) {
            ConfigFormat::Toml => Self::from_toml_str(&content),
            ConfigFormat::Ini => Self::from_ini_str(&content),
        }
    }

    /// Re-read config from disk (the `reload-config` / SIGHUP path, ADR-0002).
    /// Atomic: returns the new config on success or a typed error; the caller's
    /// current config is never partially mutated.
    ///
    /// # Errors
    /// Same as [`Config::load`].
    pub fn reload(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        Self::load(path)
    }

    /// Validate ranges and cross-field constraints, collecting every violation.
    ///
    /// # Errors
    /// [`ValidationErrors`] with one [`FieldError`] per violation.
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errs = ValidationErrors::new();
        self.collect_validation(&mut errs);
        errs.into_result()
    }

    pub(crate) fn collect_validation(&self, errs: &mut ValidationErrors) {
        if self.general.min_bitrate == 0 {
            errs.push("general.min_bitrate", "must be >= 1 Kbps");
        }
        if self.general.max_bitrate == 0 {
            errs.push("general.max_bitrate", "must be >= 1 Kbps");
        }
        if self.general.min_bitrate > self.general.max_bitrate {
            errs.push(
                "general.min_bitrate",
                format!(
                    "must be <= max_bitrate ({}), got {}",
                    self.general.max_bitrate, self.general.min_bitrate
                ),
            );
        }

        if self.srt.latency < SRT_LATENCY_MIN {
            errs.push(
                "srt.latency",
                format!(
                    "must be >= {SRT_LATENCY_MIN} ms (floor), got {}",
                    self.srt.latency
                ),
            );
        }
        if self.srt.latency > SRT_LATENCY_MAX {
            errs.push(
                "srt.latency",
                format!(
                    "must be <= {SRT_LATENCY_MAX} ms (ceiling), got {}",
                    self.srt.latency
                ),
            );
        }

        if self.adaptive.incr_step == 0 {
            errs.push("adaptive.incr_step", "must be >= 1 Kbps");
        }
        if self.adaptive.decr_step == 0 {
            errs.push("adaptive.decr_step", "must be >= 1 Kbps");
        }
        if self.adaptive.incr_interval == 0 {
            errs.push("adaptive.incr_interval", "must be >= 1 ms");
        }
        if self.adaptive.decr_interval == 0 {
            errs.push("adaptive.decr_interval", "must be >= 1 ms");
        }
        if !(0.0..=1.0).contains(&self.adaptive.loss_threshold) {
            errs.push(
                "adaptive.loss_threshold",
                format!(
                    "must be within 0.0..=1.0, got {}",
                    self.adaptive.loss_threshold
                ),
            );
        }

        if self.aimd.incr_step == 0 {
            errs.push("aimd.incr_step", "must be >= 1 Kbps");
        }
        if !(self.aimd.decr_mult > 0.0 && self.aimd.decr_mult <= 1.0) {
            errs.push(
                "aimd.decr_mult",
                format!("must be within (0.0, 1.0], got {}", self.aimd.decr_mult),
            );
        }
        if self.aimd.incr_interval == 0 {
            errs.push("aimd.incr_interval", "must be >= 1 ms");
        }
        if self.aimd.decr_interval == 0 {
            errs.push("aimd.decr_interval", "must be >= 1 ms");
        }

        if self.ipc.socket_dir.trim().is_empty() {
            errs.push("ipc.socket_dir", "must not be empty");
        }

        if self.spool.enabled {
            if self.spool.max_bytes == 0 {
                errs.push("spool.max_bytes", "must be >= 1 byte when spool is enabled");
            }
            if self.spool.dir.trim().is_empty() {
                errs.push("spool.dir", "must not be empty when spool is enabled");
            }
        }

        if let Some(hw) = &self.platform.hardware {
            let token = hw.trim().to_ascii_lowercase();
            if !PLATFORM_HARDWARE_TOKENS.contains(&token.as_str()) {
                errs.push(
                    "platform.hardware",
                    format!(
                        "must be one of {}, got {hw:?}",
                        PLATFORM_HARDWARE_TOKENS.join("|")
                    ),
                );
            }
        }
    }

    /// `min_bitrate` in bits/s (ceracoder stores Kbps; the encoder wants bps).
    #[must_use]
    pub fn min_bitrate_bps(&self) -> u64 {
        config_bitrate_bps(self.general.min_bitrate)
    }

    /// `max_bitrate` in bits/s.
    #[must_use]
    pub fn max_bitrate_bps(&self) -> u64 {
        config_bitrate_bps(self.general.max_bitrate)
    }
}

/// Kbps → bps (ceracoder `config_bitrate_bps`: ×1000, not ×1024).
#[must_use]
pub fn config_bitrate_bps(kbps: u32) -> u64 {
    u64::from(kbps) * 1000
}

/// Migrate a legacy INI (or any [`Config::load`]-able file) to native TOML.
///
/// Reads `input`, validates, and writes the canonical TOML serialization to
/// `output`. Returns the parsed config so the caller can report a summary. Used
/// by the `cerastream migrate-config` subcommand and the `.deb` postinst.
///
/// # Errors
/// Read/parse/validation errors from [`Config::load`], or [`ConfigError::Io`] if
/// `output` cannot be written.
pub fn migrate_file(input: &Path, output: &Path) -> Result<Config, ConfigError> {
    let cfg = Config::load(input)?;
    let toml = cfg.to_toml_string()?;
    std::fs::write(output, toml).map_err(|e| ConfigError::Io {
        path: output.display().to_string(),
        source: e,
    })?;
    Ok(cfg)
}
