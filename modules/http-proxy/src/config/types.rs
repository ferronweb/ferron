use std::time::Duration;

use crate::types::lb::LoadBalancerAlgorithm;
use crate::types::upstream::{ProxyHeader, Upstream};

/// Retry budget configuration for the reverse proxy.
#[derive(Clone)]
pub struct RetryBudgetConfig {
    /// Maximum retry rate as a fraction of steady-state traffic (0.0-1.0).
    pub max_retry_rate: f64,
    /// Maximum number of tokens in the bucket (burst capacity).
    pub max_tokens: u64,
    /// Tokens added per second (steady-state traffic deposit rate).
    pub refill_rate: f64,
}

impl Default for RetryBudgetConfig {
    #[inline]
    fn default() -> Self {
        Self {
            max_retry_rate: 0.1,
            max_tokens: 10,
            refill_rate: 2.0,
        }
    }
}

/// Circuit breaker configuration for the reverse proxy.
#[derive(Clone)]
pub struct CircuitBreakerConfig {
    pub enabled: bool,
    pub max_fails: u64,
    pub window: Duration,
    pub open_duration: Duration,
    pub consecutive_passes: u64,
    pub record_5xx: bool,
    pub latency_threshold: Option<Duration>,
    pub flapping_transitions: u64,
    pub flapping_window: Duration,
    pub slow_start_duration: Duration,
}

impl Default for CircuitBreakerConfig {
    #[inline]
    fn default() -> Self {
        Self {
            enabled: true,
            max_fails: 5,
            window: Duration::from_secs(30),
            open_duration: Duration::from_secs(5),
            consecutive_passes: 1,
            record_5xx: false,
            latency_threshold: None,
            flapping_transitions: 3,
            flapping_window: Duration::from_secs(10),
            slow_start_duration: Duration::ZERO,
        }
    }
}

/// Parsed reverse proxy configuration.
#[derive(Clone)]
pub struct ProxyConfig {
    pub upstreams: Vec<Upstream>,
    pub algorithm: LoadBalancerAlgorithm,
    pub circuit_breaker: CircuitBreakerConfig,
    pub retry_connection: bool,
    pub max_retries_per_upstream: u32,
    /// Delay between same-upstream retry attempts (plus up to 25% jitter).
    /// Covers brief backend restarts (Docker Compose recreates, Apache
    /// graceful reloads) without holding the client for long. Zero disables waiting.
    pub retry_interval: Duration,
    pub retry_budget: Option<RetryBudgetConfig>,
    pub keepalive: bool,
    pub http2: bool,
    pub http2_only: bool,
    pub intercept_errors: bool,
    pub x_accel_redirect: ferron_http::accel_redirect::AccelRedirectPolicy,
    pub no_verification: bool,
    pub proxy_header: Option<ProxyHeader>,
    pub headers_to_add: Vec<(http::header::HeaderName, String)>,
    pub headers_to_replace: Vec<(http::header::HeaderName, String)>,
    pub headers_to_remove: Vec<http::header::HeaderName>,
    pub concurrent_conns: Option<usize>,
    pub affinity: Option<crate::types::affinity::AffinityConfig>,
    pub metrics_resolved_ip: bool,
    pub ca_bundle: Option<std::sync::Arc<Vec<rustls::pki_types::CertificateDer<'static>>>>,
}

impl Default for ProxyConfig {
    #[inline]
    fn default() -> Self {
        Self {
            upstreams: Vec::new(),
            algorithm: LoadBalancerAlgorithm::TwoRandomChoices,
            circuit_breaker: CircuitBreakerConfig::default(),
            retry_connection: true,
            max_retries_per_upstream: 1,
            retry_interval: Duration::from_millis(200),
            retry_budget: None,
            keepalive: true,
            http2: false,
            http2_only: false,
            intercept_errors: false,
            x_accel_redirect: ferron_http::accel_redirect::AccelRedirectPolicy::AnyConfigured,
            no_verification: false,
            proxy_header: None,
            headers_to_add: Vec::new(),
            headers_to_replace: Vec::new(),
            headers_to_remove: Vec::new(),
            concurrent_conns: None,
            affinity: None,
            metrics_resolved_ip: false,
            ca_bundle: None,
        }
    }
}

/// Tunable parameters for the P2C+EWMA algorithm.
///
/// Defaults are chosen for general-purpose HTTP reverse proxy workloads.
#[derive(Copy, Clone, Debug)]
pub struct P2cEwmaParams {
    /// EWMA smoothing factor (α). Higher values weight the most recent
    /// observation more heavily. Default: 0.3
    pub alpha: f64,
    /// Half-life in seconds for time-based decay of unused backends.
    /// After this duration without updates, the EWMA decays by 50%.
    /// Default: 5.0
    pub decay_half_life_secs: f64,
    /// Penalty multiplier applied to active connection count in the
    /// combined score. Default: 0.5
    /// (meaning 2 active connections ≈ 1 second of latency)
    pub connection_penalty: f64,
    /// Default EWMA value (in seconds) assigned to backends with no
    /// recorded data yet. Default: 0.1
    pub default_ewma: f64,
}

impl Default for P2cEwmaParams {
    #[inline]
    fn default() -> Self {
        Self {
            alpha: 0.3,
            decay_half_life_secs: 5.0,
            connection_penalty: 0.5,
            default_ewma: 0.1,
        }
    }
}
