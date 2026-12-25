/// Runtime configuration for the control plane.
///
/// All fields can be supplied via environment variables (names match the field
/// names, uppercased).  `database_url` is the only strictly required field at
/// startup; the others have sensible defaults.
#[derive(Clone)]
pub struct CpConfig {
    /// PostgreSQL connection string, e.g. `postgres://user:pass@host/db`.
    pub database_url: String,

    /// Issuer claim (`iss`) embedded in every JWT we sign.
    /// Defaults to `"https://ferrox-cp"`.
    pub cp_issuer: String,

    /// 32-byte hex-encoded key used to AES-256-GCM encrypt private keys at rest.
    /// Must be exactly 64 hex characters.
    pub cp_encryption_key: String,

    /// Static bearer token that protects all admin REST endpoints.
    /// Set via the `CP_ADMIN_KEY` environment variable.
    pub admin_key: String,

    /// TCP port the control-plane HTTP server listens on.  Defaults to `9090`.
    pub port: u16,
}

/// Manual `Debug` impl that redacts secrets so they never appear in logs or
/// panic output.  `database_url` is redacted entirely because it embeds the
/// DB password; `cp_encryption_key` and `admin_key` are replaced with a fixed
/// placeholder.
impl std::fmt::Debug for CpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CpConfig")
            .field("database_url", &"[redacted]")
            .field("cp_issuer", &self.cp_issuer)
            .field("cp_encryption_key", &"[redacted]")
            .field("admin_key", &"[redacted]")
            .field("port", &self.port)
            .finish()
    }
}

impl CpConfig {
    /// Build a `CpConfig` from environment variables.
    ///
    /// Returns an error if any required variable is missing.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    /// Takes the lookup as an argument, so that tests need not change the
    /// environment: other tests in the process read `DATABASE_URL` from it.
    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let required = |name| var(name).ok_or(ConfigError::Missing(name));
        let database_url = required("DATABASE_URL")?;
        let cp_encryption_key = required("CP_ENCRYPTION_KEY")?;
        let admin_key = required("CP_ADMIN_KEY")?;

        if cp_encryption_key.len() != 64 {
            return Err(ConfigError::Invalid(
                "CP_ENCRYPTION_KEY must be exactly 64 hex characters (32 bytes)",
            ));
        }

        Ok(Self {
            database_url,
            cp_issuer: var("CP_ISSUER").unwrap_or_else(|| "https://ferrox-cp".to_string()),
            cp_encryption_key,
            admin_key,
            port: var("CP_PORT").and_then(|v| v.parse().ok()).unwrap_or(9090),
        })
    }
}

/// Errors that can occur while loading [`CpConfig`].
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("required environment variable {0} is not set")]
    Missing(&'static str),

    #[error("invalid configuration: {0}")]
    Invalid(&'static str),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(vars: &[(&str, &str)]) -> Result<CpConfig, ConfigError> {
        CpConfig::from_vars(|name| {
            let (_, value) = vars.iter().find(|(n, _)| *n == name)?;
            Some(value.to_string())
        })
    }

    #[test]
    fn the_required_vars_are_enough() {
        let key = "a".repeat(64);
        let cfg = load(&[
            ("DATABASE_URL", "postgres://localhost/test"),
            ("CP_ENCRYPTION_KEY", &key),
            ("CP_ADMIN_KEY", "admin-secret"),
        ])
        .expect("should succeed");
        assert_eq!(cfg.database_url, "postgres://localhost/test");
        assert_eq!(cfg.cp_encryption_key, key);
        assert_eq!(cfg.admin_key, "admin-secret");
        assert_eq!(cfg.cp_issuer, "https://ferrox-cp");
        assert_eq!(cfg.port, 9090);
    }

    #[test]
    fn issuer_and_port_can_be_set() {
        let cfg = load(&[
            ("DATABASE_URL", "postgres://localhost/test"),
            ("CP_ENCRYPTION_KEY", &"b".repeat(64)),
            ("CP_ADMIN_KEY", "k"),
            ("CP_ISSUER", "https://my-issuer"),
            ("CP_PORT", "8443"),
        ])
        .expect("should succeed");
        assert_eq!(cfg.cp_issuer, "https://my-issuer");
        assert_eq!(cfg.port, 8443);
    }

    #[test]
    fn a_missing_required_var_is_named() {
        let key = "c".repeat(64);
        let all = [
            ("DATABASE_URL", "postgres://localhost/test"),
            ("CP_ENCRYPTION_KEY", key.as_str()),
            ("CP_ADMIN_KEY", "k"),
        ];
        for (missing, _) in all {
            let vars: Vec<_> = all.into_iter().filter(|(n, _)| *n != missing).collect();
            let err = load(&vars).unwrap_err();
            assert!(err.to_string().contains(missing), "{err}");
        }
    }

    #[test]
    fn debug_output_redacts_secrets() {
        let key = "d".repeat(64);
        let cfg = load(&[
            ("DATABASE_URL", "postgres://user:secret@host/db"),
            ("CP_ENCRYPTION_KEY", &key),
            ("CP_ADMIN_KEY", "super-secret-admin"),
        ])
        .expect("should succeed");
        let debug = format!("{cfg:?}");
        assert!(
            !debug.contains("secret"),
            "debug output must not contain the raw password or admin key: {debug}"
        );
        assert!(
            !debug.contains(&key),
            "debug output must not contain the raw encryption key: {debug}"
        );
        assert!(
            debug.contains("[redacted]"),
            "debug output should show [redacted]: {debug}"
        );
    }

    #[test]
    fn an_encryption_key_of_the_wrong_length_is_refused() {
        let err = load(&[
            ("DATABASE_URL", "postgres://localhost/test"),
            ("CP_ENCRYPTION_KEY", "tooshort"),
            ("CP_ADMIN_KEY", "k"),
        ])
        .unwrap_err();
        assert!(err.to_string().contains("64 hex characters"));
    }
}
