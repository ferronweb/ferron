use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;

use ferron_core::config::layer::LayeredConfiguration;
use ferron_core::config::ServerConfigurationMatcherExpr;

use super::resolver::CompiledBlock;

/// Represents a resolved location path through the configuration tree
#[derive(Debug, Clone, Default)]
pub struct ResolvedLocationPath {
    /// IP address filter (Stage 1)
    pub ip: Option<IpAddr>,
    /// Hostname segments from root to leaf (Stage 2)
    pub hostname_segments: Vec<String>,
    /// Path segments from root to leaf (Stage 2)
    pub path_segments: Vec<String>,
    /// Matched conditional expressions (Stage 2)
    pub conditionals: Vec<ServerConfigurationMatcherExpr>,
    /// Error configuration key (Stage 3)
    pub error_key: Option<u16>,
}

impl fmt::Display for ResolvedLocationPath {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();

        if let Some(ip) = self.ip {
            parts.push(format!("ip={}", ip));
        }

        if !self.hostname_segments.is_empty() {
            parts.push(format!("host={}", self.hostname_segments.join(".")));
        }

        if !self.path_segments.is_empty() {
            parts.push(format!("path=/{}", self.path_segments.join("/")));
        }

        if !self.conditionals.is_empty() {
            parts.push(format!("conditionals={}", self.conditionals.len()));
        }

        if let Some(error_key) = &self.error_key {
            parts.push(format!("error={}", error_key));
        }

        if parts.is_empty() {
            write!(f, "root")
        } else {
            write!(f, "{}", parts.join(" > "))
        }
    }
}

/// Result of a configuration resolution
pub struct ResolutionResult {
    /// The layered configuration from all matched stages
    pub configuration: LayeredConfiguration,
    /// The resolved location path
    pub location_path: ResolvedLocationPath,
    /// Whether error configuration resolution is possible
    pub has_error_config: bool,
    /// Whether any `accel_redirect` target blocks are in scope for this resolution
    pub has_accel_redirect_targets: bool,
    /// Active host/location scopes searched when resolving `X-Accel-Redirect` targets
    pub(crate) accel_redirect_scopes: Vec<Arc<CompiledBlock>>,
}

impl ResolutionResult {
    #[inline]
    pub fn new(
        configuration: LayeredConfiguration,
        location_path: ResolvedLocationPath,
        has_error_config: bool,
    ) -> Self {
        Self {
            configuration,
            location_path,
            has_error_config,
            has_accel_redirect_targets: false,
            accel_redirect_scopes: Vec::new(),
        }
    }

    #[inline]
    pub(crate) fn with_accel_redirect(
        mut self,
        has_accel_redirect_targets: bool,
        accel_redirect_scopes: Vec<Arc<CompiledBlock>>,
    ) -> Self {
        self.has_accel_redirect_targets = has_accel_redirect_targets;
        self.accel_redirect_scopes = accel_redirect_scopes;
        self
    }
}
