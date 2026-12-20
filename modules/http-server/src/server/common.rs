use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use arc_swap::ArcSwap;
use ferron_core::admin::ADMIN_METRICS;
use ferron_core::pipeline::Pipeline;
use ferron_core::providers::Provider;
use ferron_http::{HttpContext, HttpErrorContext, HttpFileContext};
use ferron_observability::{
    CompositeEventSink, Event, EventSink, LogAttributeValue, LogEvent, LogLevel,
    ObservabilityContext,
};
use http::Request;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::BodyExt;

use crate::config::{HttpTraceSettings, ThreeStageResolver};
use crate::handler::request_handler;
use crate::server::tls_resolve::RadixTree;
use crate::server::HttpServerConfig;

pub const LOG_TARGET: &str = "ferron-http-server";
pub type ResponseBody = UnsyncBoxBody<bytes::Bytes, io::Error>;
pub type RequestHandlerFuture =
    Pin<Box<dyn std::future::Future<Output = Result<http::Response<ResponseBody>, io::Error>>>>;

/// Bundled shared state for the per-request handler closure.
/// Cloning a single `Arc<RequestHandlerState>` replaces cloning 6 individual
/// `Arc`s plus a `String` and a `CompositeEventSink`, reducing atomic
/// refcount contention at high RPS.
///
/// # Performance optimization
/// Connection-scoped radix tree lookups (observability, HTTP connection options)
/// are resolved once at connection setup and cached here, avoiding redundant
/// tree traversals on every HTTP request within the same connection.
pub struct RequestHandlerState {
    pub pipeline: Arc<Pipeline<HttpContext>>,
    pub file_pipeline: Arc<Pipeline<HttpFileContext>>,
    pub error_pipeline: Arc<Pipeline<HttpErrorContext>>,
    pub config_resolver: Arc<ThreeStageResolver>,
    /// Pre-resolved observability sinks for this connection's IP + SNI hostname.
    pub connection_observability: CompositeEventSink,
    /// Kept for virtual-hosting lookups when request Host header differs from SNI.
    pub observability_resolver: Arc<RadixTree<Vec<ObservabilityProviderEntry>>>,
    /// Per-host `http { trace { generate, trust_request }, trace_sampling }` settings.
    ///
    /// Looked up per request (not cached per connection) because virtual hosts
    /// can share one connection.
    pub trace_settings_resolver: Arc<RadixTree<Arc<HttpTraceSettings>>>,
    /// Trace sampler already attached to `connection_observability`.
    ///
    /// Compared against the per-host sampler so that requests for the
    /// connection's own host reuse the sink instead of rebuilding it.
    pub connection_trace_sampler: Option<ferron_observability::sampler::TraceSampler>,
    pub local_address: Option<SocketAddr>,
    pub remote_address: Option<SocketAddr>,
    pub unix_socket_path: Option<PathBuf>,
    /// Pre-normalized hostname from TLS SNI (available for per-request Host header overrides).
    pub hinted_hostname: Option<String>,
    pub encrypted: bool,
    pub http3_alt_svc: bool,
    pub https_port: Option<u16>,
    pub timeout_duration: Option<std::time::Duration>,
    pub peer_identity: Option<Vec<rustls::pki_types::CertificateDer<'static>>>,
    /// Negotiated TLS parameters from the handshake (protocol version and cipher suite).
    pub tls_params: Option<ferron_tls::TlsConnectionParams>,
    /// Host-level control plane metadata (used as fallback for pre-resolution events).
    pub host_control_plane_metadata: Option<Arc<std::collections::BTreeMap<String, String>>>,
    /// Host-level control plane span links (used for pre-resolution events).
    pub host_control_plane_span_links:
        Option<Arc<Vec<ferron_observability::control_plane::SpanLinkConfig>>>,
}

// Type alias for the config ArcSwap
pub type ConfigArcSwap = Arc<ArcSwap<HttpServerConfig>>;

pub type ObservabilityProviderEntry = (
    Arc<dyn Provider<ObservabilityContext>>,
    Arc<ferron_core::config::ServerConfigurationBlock>,
    Option<Arc<std::collections::BTreeMap<String, String>>>,
    Option<Arc<Vec<ferron_observability::control_plane::SpanLinkConfig>>>,
);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HttpProtocols {
    pub http1: bool,
    pub http2: bool,
    pub http2_cleartext: bool,
    pub http3: bool,
}

impl HttpProtocols {
    pub const fn empty() -> Self {
        Self {
            http1: false,
            http2: false,
            http2_cleartext: false,
            http3: false,
        }
    }

    #[inline]
    pub fn alpn_protocols_tcp(self) -> Vec<Vec<u8>> {
        let mut protocols = Vec::new();
        if self.http2 {
            protocols.push(b"h2".to_vec());
        }
        if self.http1 {
            protocols.push(b"http/1.1".to_vec());
            protocols.push(b"http/1.0".to_vec());
        }
        protocols
    }
}

impl Default for HttpProtocols {
    #[inline]
    fn default() -> Self {
        Self {
            http1: true,
            http2: true,
            http2_cleartext: false,
            http3: true,
        }
    }
}

#[inline]
pub fn resolve_http_connection_options(
    resolver: &RadixTree<HttpConnectionOptions>,
    ip: IpAddr,
    hostname: Option<&str>,
) -> HttpConnectionOptions {
    let normalized_hostname = hostname.and_then(normalize_host_for_lookup);
    match normalized_hostname.as_deref() {
        Some(hostname) => resolver
            .lookup_ip_and_hostname(ip, hostname)
            .or_else(|| resolver.lookup_ip(ip)),
        None => resolver.lookup_ip(ip),
    }
    .or_else(|| resolver.root_data())
    .unwrap_or_default()
}

/// Initialize event sinks from provider entries (called at request/connection time).
#[inline]
fn initialize_sinks_from_providers(
    entries: &[ObservabilityProviderEntry],
) -> Vec<Arc<dyn EventSink>> {
    let mut sinks = Vec::with_capacity(entries.len());
    for (provider, log_config, control_plane_metadata, _control_plane_span_links) in entries {
        let mut ctx = ObservabilityContext {
            log_config: log_config.clone(),
            sink: None,
            control_plane_metadata: control_plane_metadata.clone(),
        };
        if let Ok(()) = provider.execute(&mut ctx) {
            if let Some(sink) = ctx.sink {
                sinks.push(sink);
            }
        }
    }
    sinks
}

/// Helper to resolve root-level observability sinks (for pre-connection errors).
#[inline]
pub fn resolve_root_observability_sink(
    observability_resolver: &RadixTree<Vec<ObservabilityProviderEntry>>,
    trace_sampler: Option<&ferron_observability::sampler::TraceSampler>,
) -> CompositeEventSink {
    let sinks = observability_resolver
        .root_data()
        .map(|e| initialize_sinks_from_providers(&e))
        .unwrap_or_default();
    CompositeEventSink::with_sampler(sinks, trace_sampler.cloned())
}

/// Resolve host-level trace settings from the trace settings resolver.
///
/// Uses the same lookup order as [`resolve_observability_sink`]: IP plus
/// hostname, then IP only, then hostname only (which includes the global
/// fallback stored as root data).
#[inline]
pub fn resolve_host_trace_settings(
    trace_settings_resolver: &RadixTree<Arc<HttpTraceSettings>>,
    ip: Option<IpAddr>,
    hostname: Option<&str>,
) -> Arc<HttpTraceSettings> {
    let normalized_hostname = hostname.and_then(normalize_host_for_lookup);
    let settings = match (ip, normalized_hostname.as_deref()) {
        (Some(ip), Some(hostname)) => trace_settings_resolver.lookup_ip_and_hostname(ip, hostname),
        (Some(ip), None) => trace_settings_resolver.lookup_ip(ip),
        (None, Some(hostname)) => trace_settings_resolver.lookup_hostname(hostname),
        (None, None) => trace_settings_resolver.root_data(),
    };

    settings.unwrap_or_else(|| Arc::new(HttpTraceSettings::default()))
}

/// Resolve host-level control plane metadata from the observability resolver.
///
/// Falls back to global (root) entries when the most specific entry has no
/// metadata, so global `control_plane { metadata { ... } }` still applies to
/// hosts that define their own `observability` block.
#[inline]
pub fn resolve_host_control_plane_metadata(
    observability_resolver: &RadixTree<Vec<ObservabilityProviderEntry>>,
    ip: Option<IpAddr>,
    hostname: Option<&str>,
) -> Option<Arc<std::collections::BTreeMap<String, String>>> {
    let normalized_hostname = hostname.and_then(normalize_host_for_lookup);
    let entries = observability_resolver
        .lookup_ip_and_hostname(ip?, normalized_hostname.as_deref().unwrap_or(""))?;
    // first entry = most specific
    if let Some(metadata) = entries
        .first()
        .and_then(|(_, _, metadata, _)| metadata.clone())
    {
        return Some(metadata);
    }
    if let Some(root_entries) = observability_resolver.root_data() {
        if let Some((_, _, metadata, _)) = root_entries.first() {
            return metadata.clone();
        }
    }
    None
}

/// Resolve host-level control plane span links from the observability resolver.
///
/// Falls back to global (root) entries when the most specific entry has no
/// span links, so global `control_plane { span_links { ... } }` still applies
/// to hosts that define their own `observability` block.
#[inline]
pub fn resolve_host_control_plane_span_links(
    observability_resolver: &RadixTree<Vec<ObservabilityProviderEntry>>,
    ip: Option<IpAddr>,
    hostname: Option<&str>,
) -> Option<Arc<Vec<ferron_observability::control_plane::SpanLinkConfig>>> {
    let normalized_hostname = hostname.and_then(normalize_host_for_lookup);
    let entries = observability_resolver
        .lookup_ip_and_hostname(ip?, normalized_hostname.as_deref().unwrap_or(""))?;
    // first entry = most specific
    if let Some(span_links) = entries
        .first()
        .and_then(|(_, _, _, span_links)| span_links.clone())
    {
        return Some(span_links);
    }
    if let Some(root_entries) = observability_resolver.root_data() {
        if let Some((_, _, _, span_links)) = root_entries.first() {
            return span_links.clone();
        }
    }
    None
}

#[inline]
pub fn resolve_observability_sink(
    observability_resolver: &RadixTree<Vec<ObservabilityProviderEntry>>,
    ip: Option<IpAddr>,
    hostname: Option<&str>,
    fallback: &CompositeEventSink,
) -> CompositeEventSink {
    // Normalize hostname once to avoid redundant string operations
    let normalized_hostname = hostname.and_then(normalize_host_for_lookup);
    resolve_observability_sink_with_normalized_and_resolver(
        observability_resolver,
        ip,
        normalized_hostname.as_deref(),
        fallback,
    )
}

/// Core implementation that performs the radix tree lookup with pre-normalized values.
#[inline]
fn resolve_observability_sink_with_normalized_and_resolver(
    observability_resolver: &RadixTree<Vec<ObservabilityProviderEntry>>,
    ip: Option<IpAddr>,
    hostname: Option<&str>,
    fallback: &CompositeEventSink,
) -> CompositeEventSink {
    let entries = match (ip, hostname) {
        (Some(ip), Some(hostname)) => observability_resolver.lookup_ip_and_hostname(ip, hostname),
        (Some(ip), None) => observability_resolver.lookup_ip(ip),
        (None, Some(hostname)) => observability_resolver.lookup_hostname(hostname),
        (None, None) => observability_resolver.root_data(),
    };

    let sinks = entries
        .map(|e| initialize_sinks_from_providers(&e))
        .unwrap_or_default();
    if sinks.is_empty() {
        fallback.clone()
    } else {
        CompositeEventSink::with_sampler(sinks, fallback.trace_sampler().cloned())
    }
}

#[inline]
fn request_hostname_for_lookup<B>(
    request: &Request<B>,
    hinted_hostname: Option<&str>,
) -> Option<String> {
    request
        .headers()
        .get(http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(normalize_host_for_lookup)
        .or_else(|| {
            request
                .uri()
                .authority()
                .map(|authority| authority.as_str())
                .and_then(normalize_host_for_lookup)
        })
        .or_else(|| hinted_hostname.map(std::borrow::ToOwned::to_owned))
}

#[inline]
pub fn emit_error(
    observability: &CompositeEventSink,
    message: impl Into<String>,
    attributes: Vec<(&'static str, LogAttributeValue)>,
) {
    observability.emit(Event::Log(LogEvent {
        level: LogLevel::Error,
        message: message.into(),
        summary: "Server error".into(),
        target: LOG_TARGET,
        attributes,
        trace_context: None,
    }));
}

#[inline]
pub fn normalize_host_for_lookup(host: &str) -> Option<String> {
    let host = host.trim();
    if host.is_empty() {
        return None;
    }

    if let Some(rest) = host.strip_prefix('[') {
        let end = rest.find(']')?;
        return Some(rest[..end].to_ascii_lowercase());
    }

    let host_without_port = match host.rsplit_once(':') {
        Some((candidate, port))
            if !candidate.contains(':') && port.chars().all(|c| c.is_ascii_digit()) =>
        {
            candidate
        }
        _ => host,
    };
    let normalized = host_without_port.trim().trim_end_matches('.');
    if normalized.is_empty() {
        return None;
    }

    Some(normalized.to_ascii_lowercase())
}

#[inline]
pub fn build_request_handler(
    state: std::rc::Rc<RequestHandlerState>,
) -> impl Fn(Request<zincio_http::Incoming>) -> RequestHandlerFuture {
    move |request: Request<zincio_http::Incoming>| {
        let state = std::rc::Rc::clone(&state);
        Box::pin(async move {
            let hostname = request_hostname_for_lookup(&request, state.hinted_hostname.as_deref());
            // Reuse the connection-level observability sink; only re-resolve if the request
            // Host header differs from the SNI hostname (virtual hosting on the same connection).
            let request_observability = match hostname.as_deref() {
                Some(host) if state.hinted_hostname.as_deref() != Some(host) => {
                    resolve_observability_sink_with_normalized_and_resolver(
                        &state.observability_resolver,
                        state.local_address.map(|addr| addr.ip()),
                        Some(host),
                        &state.connection_observability,
                    )
                }
                _ => state.connection_observability.clone(),
            };
            // Trace context and the request span are created before routing, so
            // sampling and trace-header trust are looked up per request instead
            // of per connection.
            let trace_settings = resolve_host_trace_settings(
                &state.trace_settings_resolver,
                state.local_address.map(|addr| addr.ip()),
                hostname.as_deref(),
            );
            let sampler = trace_settings.sampler();
            let request_observability = if state.connection_trace_sampler.as_ref() == Some(&sampler)
            {
                request_observability
            } else {
                request_observability.with_trace_sampler(Some(sampler))
            };
            let (parts, body) = request.into_parts();
            let request = Request::from_parts(parts, body.boxed_unsync());
            request_handler(
                request,
                &state.pipeline,
                &state.file_pipeline,
                &state.error_pipeline,
                &state.config_resolver,
                state.local_address,
                state.remote_address,
                state.unix_socket_path.clone(),
                hostname,
                state.encrypted,
                state.http3_alt_svc,
                state.https_port,
                request_observability,
                state.timeout_duration,
                state.peer_identity.clone(),
                state.tls_params.as_ref(),
                state.host_control_plane_metadata.clone(),
                state.host_control_plane_span_links.clone(),
                trace_settings,
            )
            .await
        })
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Http2Settings {
    pub initial_window_size: Option<u32>,
    pub max_frame_size: Option<u32>,
    pub max_concurrent_streams: Option<u32>,
    pub max_header_list_size: Option<u32>,
    pub enable_connect_protocol: bool,
    /// Close an idle HTTP/2 connection after this long with no frame from
    /// the peer (RFC 9113 Section 10.5). `Some` is the configured timeout,
    /// `None` disables the idle timeout. Ferron defaults this to 75 seconds
    /// when the directive is unset, so idle connections behind a CDN cannot
    /// pile up without bound; set `h2_idle_timeout false` to restore the
    /// previous never-close behavior.
    pub idle_timeout: Option<std::time::Duration>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Http3Settings {
    pub qpack_max_table_capacity: Option<u64>,
    pub qpack_blocked_streams: Option<u64>,
    pub max_field_section_size: Option<u64>,
    pub enable_connect_protocol: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HttpConnectionOptions {
    pub timeout: Option<std::time::Duration>,
    pub protocols: HttpProtocols,
    pub h1_enable_early_hints: bool,
    pub h2: Http2Settings,
    pub h3: Http3Settings,
    pub proxy_protocol_enabled: bool,
}

impl HttpConnectionOptions {
    pub fn alpn_protocols(&self) -> Vec<Vec<u8>> {
        self.protocols.alpn_protocols_tcp()
    }
}

/// RAII guard that decrements the active connection counter on drop.
pub struct ConnectionCountGuard;

impl ConnectionCountGuard {
    pub fn new() -> Self {
        ADMIN_METRICS
            .connections_active
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self
    }
}

impl Drop for ConnectionCountGuard {
    fn drop(&mut self) {
        ADMIN_METRICS
            .connections_active
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[derive(Debug)]
pub struct NoCertResolver;

impl rustls::server::ResolvesServerCert for NoCertResolver {
    #[inline]
    fn resolve(
        &self,
        _client_hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        None
    }
}
