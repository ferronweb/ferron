use std::sync::Arc;
use std::time::Instant;

use ferron_core::pipeline::{PipelineError, Stage};
use ferron_http::accel_redirect::{extract_accel_redirect, AccelRedirectAction};
use ferron_http::access_log::{custom_access_log_fields, CustomAccessLogField};
use ferron_http::span::HttpContextSpanExt;
use ferron_http::{HttpFileContext, HttpResponse};
use ferron_observability::{
    Event, LogAttributeValue, LogEvent, MetricAttributeValue, MetricEvent, MetricType, MetricValue,
    TraceAttributeValue,
};
use http::Response;
use http_body_util::BodyExt;
use tokio::io::AsyncReadExt;

use crate::client::{ClientError, FcgiClient};
use crate::config::FcgiConfiguration;
use crate::util::{drain_accel_redirect_body, SendWrapBody, TrackedBody};

pub struct FcgiFileStage {
    client: Arc<FcgiClient>,
}

impl FcgiFileStage {
    pub fn new(client: Arc<FcgiClient>) -> Self {
        Self { client }
    }

    #[inline]
    async fn run_once(
        &self,
        ctx: &mut HttpFileContext,
        config: FcgiConfiguration,
    ) -> Result<bool, PipelineError> {
        if config.pass {
            // Pass
            return Ok(true);
        }

        if !ctx
            .file_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| {
                config
                    .extensions
                    .contains(&format!(".{}", e.to_lowercase()))
            })
        {
            // FastCGI not applicable for this file extension
            return Ok(true);
        }

        let Some(mut request) = ctx.http.req.take() else {
            // Request struct not found
            return Ok(true);
        };

        // -- set environment variables --

        // Remove "Proxy" header from the request to prevent "httpoxy" vulnerability
        request
            .headers_mut()
            .remove(http::header::HeaderName::from_static("proxy"));

        // Inject trace context into the request environment
        if let Some(tc) = ctx
            .http
            .get::<ferron_http::trace_context::TraceContextKey>()
        {
            ferron_http::trace_context::inject_trace_headers(request.headers_mut(), tc);
        }

        let original_request_uri = ctx.http.original_uri.as_ref().unwrap_or(request.uri());
        let mut env_builder = cegla_fcgi::client::CgiBuilder::new();

        if let Some(auth_user) = ctx.http.auth_user.as_deref() {
            let authorization_type = if let Some(authorization_value) = request
                .headers()
                .get(http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
            {
                let mut authorization_value_split = authorization_value.split_whitespace();
                authorization_value_split
                    .next()
                    .map(|authorization_type| authorization_type.to_string())
            } else {
                None
            };
            env_builder = env_builder.auth(authorization_type, auth_user.to_string());
        }

        if let Some(server_administrator_email) = ctx
            .http
            .configuration
            .get_value("admin_email", true)
            .and_then(|v| v.as_string_with_interpolations(&ctx.http))
        {
            env_builder = env_builder.server_admin(server_administrator_email);
        }

        if ctx.http.encrypted {
            env_builder = env_builder.https();
        }

        // Canonicalize the file path and root if they are relative paths
        let file_path = if ctx.file_path.has_root()
            && !ctx.file_path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            }) {
            ctx.file_path.clone()
        } else {
            zincio::fs::canonicalize(&ctx.file_path)
                .await
                .unwrap_or(ctx.file_path.clone())
        };
        let file_root = if ctx.file_path.has_root()
            && !ctx.file_root.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            }) {
            ctx.file_root.clone()
        } else {
            zincio::fs::canonicalize(&ctx.file_root)
                .await
                .unwrap_or(ctx.file_root.clone())
        };

        // `cegla` automatically adds leading `/` to `PATH_INFO` env variable name,
        // so strip it here to avoid double slashes in the env var value.
        let path_info = ctx
            .path_info
            .clone()
            .and_then(|p| p.strip_prefix('/').map(|p| p.to_owned()));
        env_builder = env_builder
            .server("Ferron".to_string())
            .script_path(file_path, file_root, path_info)
            .request_uri(original_request_uri);

        if let Some(addr) = ctx.http.local_address {
            env_builder = env_builder.server_address(std::net::SocketAddr::new(
                addr.ip().to_canonical(),
                addr.port(),
            ));
        }
        if let Some(addr) = ctx.http.remote_address {
            env_builder = env_builder.client_address(std::net::SocketAddr::new(
                addr.ip().to_canonical(),
                addr.port(),
            ));
        }

        if let Some(hostname) = ctx.http.hostname.clone() {
            env_builder = env_builder.server(hostname);
        }

        for (env_var_key, env_var_value) in config.environment {
            env_builder = env_builder.var(env_var_key, env_var_value);
        }

        // -- execute FastCGI --
        let scgi_to_fixed = if let Some(stripped) = config.backend_server.strip_prefix("unix:///") {
            // hyper::Uri fails to parse a string if there is an empty authority, so add an "ignore" authority to Unix socket URLs
            &format!("unix://ignore/{stripped}")
        } else {
            &config.backend_server
        };

        if let Some(limit) = config.local_limit {
            self.client.set_local_limit(scgi_to_fixed, limit).await;
        }
        let local_limit = self.client.get_local_limit(scgi_to_fixed).await;

        let request_start = Instant::now();

        let mut conn_item = match self
            .client
            .get_connection(scgi_to_fixed, config.keepalive, local_limit)
            .await
        {
            Ok(conn) => conn,
            Err(ClientError::ServiceUnavailable(err)) => {
                ctx.http.events.emit(Event::Log(LogEvent {
                    level: ferron_observability::LogLevel::Error,
                    message: format!("Service unavailable: {err}"),
                    summary: "FastCGI service unavailable".into(),
                    target: "ferron-http-scgi",
                    attributes: vec![(
                        "upstream.address",
                        LogAttributeValue::String(scgi_to_fixed.to_string()),
                    )],
                    trace_context: ferron_http::trace_context::current_event_trace_context(
                        &ctx.http,
                    ),
                }));
                ctx.http.events.emit(Event::Metric(MetricEvent {
                    name: "ferron.fcgi.failures",
                    attributes: vec![
                        (
                            "error.type",
                            MetricAttributeValue::StaticStr("service_unavailable"),
                        ),
                        (
                            "ferron.fcgi.backend_url",
                            MetricAttributeValue::String(scgi_to_fixed.to_string()),
                        ),
                    ],
                    ty: MetricType::Counter,
                    value: MetricValue::U64(1),
                    unit: Some("{request}"),
                    description: Some(
                        "Number of FastCGI requests that failed before a backend response was returned.",
                    ),
                    trace_context: ferron_http::trace_context::current_event_trace_context(
                        &ctx.http,
                    ),

                }));
                ctx.http.res = Some(HttpResponse::BuiltinError(503, None));
                ctx.get_span_attributes().insert(
                    "error.type",
                    TraceAttributeValue::StaticStr("service_unavailable"),
                );
                ctx.get_span_attributes()
                    .insert("http.response.status_code", TraceAttributeValue::I64(503));
                ctx.get_span_attributes().insert(
                    "ferron.fcgi.backend_url",
                    TraceAttributeValue::String(scgi_to_fixed.to_string()),
                );
                custom_access_log_fields(&mut ctx.http).insert(
                    "ferron.fcgi.backend_url".into(),
                    CustomAccessLogField::String(scgi_to_fixed.to_string()),
                );
                return Ok(false);
            }
            Err(ClientError::Other(err)) => {
                return Err(PipelineError::custom(err.to_string()));
            }
        };

        let conn = conn_item.inner().as_ref().ok_or_else(|| {
            // This would be a rare edge case (see `client.rs`)...
            PipelineError::custom("FastCGI connection is not available")
        })?;
        let (response, mut stderr) = conn
            .send_request(request, env_builder)
            .await
            .map_err(|e| PipelineError::custom(e.to_string()))?;

        let events = ctx.http.events.clone();
        zincio::spawn_detached(async move {
            let mut stderr_string = String::new();
            stderr
                .read_to_string(&mut stderr_string)
                .await
                .unwrap_or_default();
            let stderr_string_trimmed = stderr_string.trim();
            if !stderr_string_trimmed.is_empty() {
                events.emit(Event::Log(LogEvent {
                    level: ferron_observability::LogLevel::Warn,
                    message: format!("There were FastCGI errors: {stderr_string_trimmed}"),
                    summary: "FastCGI errors on stderr".into(),
                    target: "ferron-http-fcgi",
                    attributes: vec![(
                        "error.message",
                        LogAttributeValue::String(stderr_string_trimmed.to_string()),
                    )],
                    trace_context: None,
                }));
                events.emit(Event::Metric(MetricEvent {
                    name: "ferron.fcgi.stderr_errors",
                    attributes: vec![],
                    ty: MetricType::Counter,
                    value: MetricValue::U64(1),
                    unit: Some("{error}"),
                    description: Some(
                        "Number of FastCGI requests that produced non-empty stderr output.",
                    ),
                    trace_context: None,
                }));
            }
        });

        if !config.keepalive {
            conn_item.inner_mut().take();
        }

        let (parts, body) = response.into_parts();
        let status_code = parts.status.as_u16();
        if let Some(action) = extract_accel_redirect(
            &parts.headers,
            &config.x_accel_redirect,
            ctx.http.has_accel_redirect_targets,
        ) {
            drain_accel_redirect_body(body, conn_item, config.keepalive);
            match action {
                AccelRedirectAction::Redirect {
                    target,
                    preserved_headers,
                    allowed_prefixes,
                } => {
                    ctx.http.res = Some(HttpResponse::InternalRedirect {
                        target,
                        preserved_headers,
                        allowed_prefixes,
                    });
                }
                AccelRedirectAction::Forbidden { target } => {
                    let message = if target.is_empty() {
                        "FastCGI backend sent an invalid or empty X-Accel-Redirect header"
                            .to_string()
                    } else {
                        format!("FastCGI backend sent an invalid X-Accel-Redirect header: {target}")
                    };
                    ctx.http.events.emit(Event::Log(LogEvent {
                        level: ferron_observability::LogLevel::Error,
                        message,
                        summary: "Invalid FastCGI X-Accel-Redirect header".into(),
                        target: "ferron-http-fcgi",
                        attributes: vec![(
                            "error.type",
                            LogAttributeValue::StaticStr("accel_redirect_error"),
                        )],
                        trace_context: ferron_http::trace_context::current_event_trace_context(
                            &ctx.http,
                        ),
                    }));
                    ctx.http.res = Some(HttpResponse::BuiltinError(502, None));
                }
            }
        } else {
            let response = Response::from_parts(
                parts,
                TrackedBody::new(SendWrapBody::new(body), conn_item).boxed_unsync(),
            );

            // FastCGI response
            ctx.http.res = Some(HttpResponse::Custom(response));
        }

        let upstream_duration = request_start.elapsed().as_secs_f64();
        ctx.http.events.emit(Event::Metric(MetricEvent {
            name: "ferron.fcgi.upstream.duration",
            attributes: vec![(
                "ferron.fcgi.backend_url",
                MetricAttributeValue::String(scgi_to_fixed.to_string()),
            )],
            ty: MetricType::Histogram(None),
            value: MetricValue::F64(upstream_duration),
            unit: Some("s"),
            description: Some("Duration of FastCGI upstream request processing."),
            trace_context: ferron_http::trace_context::current_event_trace_context(&ctx.http),
        }));
        ctx.http.events.emit(Event::Metric(MetricEvent {
            name: "ferron.fcgi.requests",
            attributes: vec![],
            ty: MetricType::Counter,
            value: MetricValue::U64(1),
            unit: Some("{request}"),
            description: Some("Number of FastCGI requests processed."),
            trace_context: ferron_http::trace_context::current_event_trace_context(&ctx.http),
        }));

        let script_filename = ctx.file_path.to_string_lossy().to_string();
        ctx.get_span_attributes().insert(
            "http.response.status_code",
            TraceAttributeValue::I64(status_code as i64),
        );
        ctx.get_span_attributes().insert(
            "ferron.fcgi.backend_url",
            TraceAttributeValue::String(scgi_to_fixed.to_string()),
        );
        ctx.get_span_attributes().insert(
            "ferron.fcgi.script_filename",
            TraceAttributeValue::String(script_filename.clone()),
        );
        let log_fields = custom_access_log_fields(&mut ctx.http);
        log_fields.insert(
            "ferron.fcgi.backend_url".into(),
            CustomAccessLogField::String(scgi_to_fixed.to_string()),
        );
        log_fields.insert(
            "ferron.fcgi.script_filename".into(),
            CustomAccessLogField::String(script_filename),
        );

        Ok(false)
    }
}

#[async_trait::async_trait(?Send)]
impl Stage<HttpFileContext> for FcgiFileStage {
    fn name(&self) -> &str {
        "fcgi"
    }

    fn constraints(&self) -> Vec<ferron_core::registry::StageConstraint> {
        vec![ferron_core::registry::StageConstraint::Before(
            "static_file".to_string(),
        )]
    }

    fn is_applicable(
        &self,
        config: Option<&ferron_core::config::ServerConfigurationBlock>,
    ) -> bool {
        config.is_some_and(|b| b.has_directive("fcgi") || b.has_directive("fcgi_php"))
    }

    async fn run(&self, ctx: &mut HttpFileContext) -> Result<bool, PipelineError> {
        let configs = FcgiConfiguration::from_http_ctx(&ctx.http);
        if configs.is_empty() {
            return Ok(true);
        };
        for config in configs {
            if !self.run_once(ctx, config).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
