use std::fmt;
use std::path::Path;

/// A single validation failure, addressed by its dotted config path
/// (e.g. `srt.latency`) so callers can map it back to a UI field or wire it
/// into the IPC `cerastream.params.invalid` error (ADR-0002).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    pub field: String,
    pub message: String,
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

/// All field-level violations found in one parse/validate pass. Collected rather
/// than fail-fast so a single run reports every bad value.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ValidationErrors {
    errors: Vec<FieldError>,
}

impl ValidationErrors {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, field: impl Into<String>, message: impl Into<String>) {
        self.errors.push(FieldError {
            field: field.into(),
            message: message.into(),
        });
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.errors.is_empty()
    }

    #[must_use]
    pub fn fields(&self) -> &[FieldError] {
        &self.errors
    }

    /// First error recorded against `field`, if any. Used by tests and callers
    /// that key off a specific path (e.g. `srt.latency`).
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&FieldError> {
        self.errors.iter().find(|e| e.field == name)
    }

    /// # Errors
    /// Returns `Err(self)` when any field error was recorded.
    pub fn into_result(self) -> Result<(), Self> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(self)
        }
    }
}

impl fmt::Display for ValidationErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{} field error(s):", self.errors.len())?;
        for e in &self.errors {
            writeln!(f, "  - {e}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ValidationErrors {}

/// Config source format. Native is TOML; INI is the legacy ceracoder format read
/// only for migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFormat {
    Toml,
    Ini,
}

impl ConfigFormat {
    /// Native `.toml` files parse as TOML; everything else is treated as legacy
    /// ceracoder INI (the native format owns the only reserved extension).
    #[must_use]
    pub fn detect(path: &Path) -> Self {
        let has_toml_extension = |candidate: &Path| {
            candidate
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
        };

        if has_toml_extension(path)
            || path
                .file_stem()
                .map(Path::new)
                .is_some_and(has_toml_extension)
        {
            ConfigFormat::Toml
        } else {
            ConfigFormat::Ini
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigFormat, Path};

    #[test]
    fn detects_toml_and_toml_suffixes_without_changing_legacy_defaults() {
        // Given representative config filenames,
        // When their format is detected,
        // Then TOML names use the native parser and all other names remain INI.
        assert_eq!(
            ConfigFormat::detect(Path::new("foo.toml")),
            ConfigFormat::Toml
        );
        assert_eq!(
            ConfigFormat::detect(Path::new("foo.toml.example")),
            ConfigFormat::Toml
        );
        assert_eq!(
            ConfigFormat::detect(Path::new("foo.ini")),
            ConfigFormat::Ini
        );
        assert_eq!(ConfigFormat::detect(Path::new("foo")), ConfigFormat::Ini);
        assert_eq!(
            ConfigFormat::detect(Path::new("foo.conf")),
            ConfigFormat::Ini
        );
    }
}

impl fmt::Display for ConfigFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigFormat::Toml => f.write_str("TOML"),
            ConfigFormat::Ini => f.write_str("INI"),
        }
    }
}

/// Anything that can go wrong loading, parsing, validating, or serializing config.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config file '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse {format} config: {message}")]
    Parse {
        format: ConfigFormat,
        message: String,
    },

    #[error("invalid configuration:\n{0}")]
    Validation(#[from] ValidationErrors),
}
