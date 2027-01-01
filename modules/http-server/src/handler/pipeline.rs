use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ferron_core::pipeline::Pipeline;
use ferron_http::accel_redirect::{
    merge_accumulated_preserved_headers, merge_preserved_headers, target_matches_allowed_prefix,
    validate_accel_redirect_target,
};
use ferron_http::access_log::{
    custom_access_log_fields, CustomAccessLogField, CustomAccessLogFields,
};
use ferron_http::mtls::MtlsCertificates;
use ferron_http::span::HttpContextSpanExt;
use ferron_http::{trace_context, HttpContext, HttpFileContext, HttpResponse};
use ferron_observability::{
    CompositeEventSink, Event, LogAttributeValue, Parent, TraceAttributeValue, TraceEvent,
};
use http_body_util::{BodyExt, Empty};

use crate::config::resolver::CompiledBlock;
use crate::config::ThreeStageResolver;
use crate::util::canonicalize_url::canonicalize_path;

use super::observability::PerStageSpanHooks;

use super::file_pipeline::{
    execute_http_file_pipeline, strip_matched_path_prefix, FilePipelineExecutionError,
};
use super::request_utils::{check_backslash_in_path, emit_error_with_trace};

/// Maximum number of chained `X-Accel-Redirect` hops per request.
const MAX_INTERNAL_REDIRECTS: usize = 10;

/// Context needed to resolve and execute `X-Accel-Redirect` target blocks.
pub(super) struct AccelRedirectContext<'a> {
    pub config_resolver: &'a ThreeStageResolver,
    pub scopes: &'a [Arc<CompiledBlock>],
    pub saved_request_parts: Option<&'a http::request::Parts>,
    pub url_sanitize_enabled: bool,
    pub reject_backslash: bool,
}

#[inline]
fn strip_request_path_prefix(ctx: &mut HttpContext, path_segments: &[String]) -> bool {
    if path_segments.is_empty() {
        return true;
    }
    if let Some(req) = ctx.req.take() {
        let (mut parts, body) = req.into_parts();
        let mut uri_parts = parts.uri.into_parts();
        if let Some(path_and_query) = uri_parts.path_and_query {
            uri_parts.path_and_query =
                strip_matched_path_prefix(&path_and_query, path_segments.len());
            if uri_parts.path_and_query.is_none() {
                ctx.res = Some(HttpResponse::BuiltinError(400, None));
                return false;
            }
        }
        let Ok(new_uri) = http::Uri::from_parts(uri_parts) else {
            ctx.res = Some(HttpResponse::BuiltinError(400, None));
            return false;
        };
        parts.uri = new_uri;
        ctx.req = Some(http::Request::from_parts(parts, body));
    }
    true
}

#[inline]
fn transfer_shared_extensions(src: &mut ferron_http::TypeMap, dst: &mut ferron_http::TypeMap) {
    if let Some(tc) = src.get::<trace_context::TraceContextKey>().cloned() {
        dst.insert::<trace_context::TraceContextKey>(tc);
    }
    if let Some(mtls) = src.remove::<MtlsCertificates>() {
        dst.insert::<MtlsCertificates>(mtls);
    }
    if let Some(log_fields) = src.remove::<CustomAccessLogFields>() {
        dst.insert::<CustomAccessLogFields>(log_fields);
    }
}

#[inline]
fn emit_accel_redirect_error(
    events: &CompositeEventSink,
    message: String,
    error_type: &'static str,
    log_trace_context: &Option<ferron_observability::EventTraceContext>,
) {
    emit_error_with_trace(
        events,
        message,
        log_trace_context.clone(),
        vec![("error.type", LogAttributeValue::String(error_type.into()))],
    );
}

#[inline]
fn build_redirect_request(
    base_parts: &http::request::Parts,
    new_uri: http::Uri,
) -> ferron_http::HttpRequest {
    let mut parts = base_parts.clone();
    parts.uri = new_uri;
    if parts.method != http::Method::HEAD {
        parts.method = http::Method::GET;
    }
    parts.headers.remove(http::header::CONTENT_LENGTH);
    parts.headers.remove(http::header::CONTENT_TYPE);
    parts.headers.remove(http::header::TRANSFER_ENCODING);
    http::Request::from_parts(
        parts,
        Empty::<Bytes>::new().map_err(|e| match e {}).boxed_unsync(),
    )
}

#[inline]
fn format_path_and_query(
    path: &str,
    query: Option<&str>,
) -> Result<http::Uri, http::uri::InvalidUri> {
    match query {
        Some(q) if !q.is_empty() => format!("{path}?{q}").parse::<http::Uri>(),
        _ => path.parse::<http::Uri>(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_forward_and_file_stages<'a>(
    ctx: &mut HttpContext,
    pipeline: &'a Pipeline<HttpContext>,
    file_pipeline: &Pipeline<HttpFileContext>,
    events: &'a CompositeEventSink,
    log_prefix: &str,
    path_segments: &[String],
    pipeline_span_key: Option<&'a str>,
    timeout_duration: Option<Duration>,
    control_plane_metadata: Option<Arc<std::collections::BTreeMap<String, String>>>,
    log_trace_context: &Option<ferron_observability::EventTraceContext>,
) -> Option<(
    Vec<&'a Arc<dyn ferron_core::pipeline::Stage<HttpContext>>>,
    PerStageSpanHooks<'a>,
)> {
    if !strip_request_path_prefix(ctx, path_segments) {
        return None;
    }

    let has_traces = events.has_trace_sinks();
    let instant = std::time::Instant::now();

    let mut stage_hooks = PerStageSpanHooks::new(
        events,
        has_traces && pipeline_span_key.is_some(),
        pipeline_span_key.unwrap_or(""),
        "http",
        control_plane_metadata.clone(),
    );

    let executed_stages = match if let Some(timeout_duration) =
        timeout_duration.map(|d| d.saturating_sub(instant.elapsed()))
    {
        zincio::time::timeout(
            timeout_duration,
            pipeline.execute_without_inverse_with_hooks(ctx, &mut stage_hooks),
        )
        .await
    } else {
        Ok(pipeline
            .execute_without_inverse_with_hooks(ctx, &mut stage_hooks)
            .await)
    } {
        Ok(Ok(executed_stages)) => Some(executed_stages),
        Ok(Err(error)) => {
            emit_error_with_trace(
                events,
                format!("{log_prefix}Pipeline execution error: {error}"),
                log_trace_context.clone(),
                vec![
                    (
                        "error.type",
                        LogAttributeValue::String("pipeline_error".into()),
                    ),
                    (
                        "error.message",
                        LogAttributeValue::String(error.to_string()),
                    ),
                ],
            );
            ctx.res = Some(HttpResponse::BuiltinError(500, None));
            None
        }
        Err(_) => {
            if let Some(timeout) = timeout_duration {
                ctx.get_span_attributes().insert(
                    "ferron.pipeline.timeout_secs",
                    TraceAttributeValue::F64(timeout.as_secs_f64()),
                );
            }
            stage_hooks.flush_with_context(ctx);
            emit_error_with_trace(
                events,
                format!("{log_prefix}Pipeline execution timeout"),
                log_trace_context.clone(),
                vec![(
                    "error.type",
                    LogAttributeValue::String("pipeline_timeout".into()),
                )],
            );
            ctx.res = Some(HttpResponse::BuiltinError(408, None));
            None
        }
    };

    let executed_stages = executed_stages?;

    if ctx.res.is_none() {
        match execute_http_file_pipeline(
            ctx,
            file_pipeline,
            timeout_duration.map(|d| d.saturating_sub(instant.elapsed())),
            pipeline_span_key,
            control_plane_metadata,
        )
        .await
        {
            Ok(()) => {}
            Err(FilePipelineExecutionError::Forbidden { .. }) => {
                ctx.res = Some(HttpResponse::BuiltinError(403, None));
            }
            Err(FilePipelineExecutionError::BadRequest { .. }) => {
                ctx.res = Some(HttpResponse::BuiltinError(400, None));
            }
            Err(FilePipelineExecutionError::Timeout) => {
                ctx.res = Some(HttpResponse::BuiltinError(408, None));
            }
            Err(FilePipelineExecutionError::Io(error)) => {
                emit_error_with_trace(
                    events,
                    format!("{log_prefix}HTTP file resolution error: {error}"),
                    log_trace_context.clone(),
                    vec![
                        (
                            "error.type",
                            LogAttributeValue::String("file_resolution_error".into()),
                        ),
                        (
                            "error.message",
                            LogAttributeValue::String(error.to_string()),
                        ),
                    ],
                );
                ctx.res = Some(HttpResponse::BuiltinError(500, None));
            }
            Err(FilePipelineExecutionError::Pipeline(error)) => {
                emit_error_with_trace(
                    events,
                    format!("{log_prefix}Pipeline execution error: {error}"),
                    log_trace_context.clone(),
                    vec![
                        (
                            "error.type",
                            LogAttributeValue::String("pipeline_error".into()),
                        ),
                        (
                            "error.message",
                            LogAttributeValue::String(error.to_string()),
                        ),
                    ],
                );
                ctx.res = Some(HttpResponse::BuiltinError(500, None));
            }
        }
    }

    Some((executed_stages, stage_hooks))
}

#[allow(clippy::too_many_arguments)]
async fn execute_accel_redirect_chain(
    ctx: &mut HttpContext,
    pipeline: &Pipeline<HttpContext>,
    file_pipeline: &Pipeline<HttpFileContext>,
    events: &CompositeEventSink,
    accel_ctx: AccelRedirectContext<'_>,
    parent_span_key: Option<&str>,
    timeout_duration: Option<Duration>,
    control_plane_metadata: Option<Arc<std::collections::BTreeMap<String, String>>>,
) {
    let has_traces = events.has_trace_sinks();
    let log_trace_context = ctx
        .get::<trace_context::TraceContextKey>()
        .map(trace_context::to_event_trace_context);

    // Isolate target resolution and per-hop stage extensions from the outer pass
    // so e.g. HeadersStage (which uses `get` rather than `remove`) and cache/buffer
    // state from the upstream location never collide with the target location.
    let outer_configuration = std::mem::take(&mut ctx.configuration);
    let outer_original_uri = ctx.original_uri.take();
    let outer_routing_uri = ctx.routing_uri.take();
    let outer_has_targets = ctx.has_accel_redirect_targets;
    let mut outer_extensions = std::mem::replace(&mut ctx.extensions, ferron_http::TypeMap::new());
    transfer_shared_extensions(&mut outer_extensions, &mut ctx.extensions);

    let mut redirect_depth: usize = 0;
    let mut accumulated_headers = http::HeaderMap::new();
    let mut current_scopes: Vec<Arc<CompiledBlock>> = accel_ctx.scopes.to_vec();
    let chain_start = std::time::Instant::now();

    loop {
        let Some(HttpResponse::InternalRedirect {
            target,
            preserved_headers,
            allowed_prefixes,
        }) = ctx.res.take()
        else {
            break;
        };

        merge_accumulated_preserved_headers(&mut accumulated_headers, preserved_headers);

        redirect_depth += 1;
        if redirect_depth > MAX_INTERNAL_REDIRECTS {
            emit_accel_redirect_error(
                events,
                format!("X-Accel-Redirect exceeded maximum internal redirect depth ({MAX_INTERNAL_REDIRECTS})"),
                "accel_redirect_loop",
                &log_trace_context,
            );
            ctx.res = Some(HttpResponse::BuiltinError(500, None));
            break;
        }

        let Some(base_parts) = accel_ctx.saved_request_parts else {
            emit_accel_redirect_error(
                events,
                "X-Accel-Redirect cannot run because original request metadata was not saved"
                    .to_string(),
                "accel_redirect_error",
                &log_trace_context,
            );
            ctx.res = Some(HttpResponse::BuiltinError(500, None));
            break;
        };

        let remaining_timeout = timeout_duration.map(|d| d.saturating_sub(chain_start.elapsed()));
        if remaining_timeout == Some(Duration::ZERO) {
            emit_accel_redirect_error(
                events,
                "X-Accel-Redirect timeout".to_string(),
                "pipeline_timeout",
                &log_trace_context,
            );
            ctx.res = Some(HttpResponse::BuiltinError(408, None));
            break;
        }

        let hop_span_key = (has_traces && parent_span_key.is_some())
            .then(|| super::observability::next_span_key("accel_redirect"));
        if let (Some(parent_key), Some(span_key)) = (parent_span_key, hop_span_key.as_ref()) {
            events.emit(Event::Trace(TraceEvent::StartSpan {
                key: Cow::Owned(span_key.clone()),
                name: Cow::Borrowed("ferron.accel_redirect"),
                parent: Some(Parent::ByKey(parent_key.to_string())),
                trace_context: None,
                builder_attributes: vec![],
                attributes: vec![
                    (
                        "ferron.accel_redirect.target",
                        TraceAttributeValue::String(target.clone()),
                    ),
                    (
                        "ferron.accel_redirect.depth",
                        TraceAttributeValue::I64(redirect_depth as i64),
                    ),
                ],
                links: vec![],
                control_plane_metadata: control_plane_metadata.clone(),
            }));
        }

        let resolution = if target.starts_with('@') {
            let (raw_name, target_query) = match target.split_once('?') {
                Some((name, query)) => (name, Some(query)),
                None => (target.as_str(), None),
            };
            if let Err(err) = validate_accel_redirect_target(raw_name) {
                emit_accel_redirect_error(
                    events,
                    format!("Invalid X-Accel-Redirect target '{target}': {err}"),
                    "accel_redirect_error",
                    &log_trace_context,
                );
                ctx.res = Some(HttpResponse::BuiltinError(502, None));
                if let Some(span_key) = hop_span_key {
                    events.emit(Event::Trace(TraceEvent::EndSpan {
                        key: Cow::Owned(span_key),
                        name: Cow::Borrowed("ferron.accel_redirect"),
                        error: Some(err.to_string()),
                        attributes: vec![],
                        control_plane_metadata: control_plane_metadata.clone(),
                    }));
                }
                break;
            }
            if let Some(ref allowed) = allowed_prefixes {
                if !allowed
                    .iter()
                    .any(|prefix| target_matches_allowed_prefix(raw_name, prefix))
                {
                    emit_accel_redirect_error(
                        events,
                        format!(
                            "X-Accel-Redirect target '{target}' is not allowed for this upstream"
                        ),
                        "accel_redirect_error",
                        &log_trace_context,
                    );
                    ctx.res = Some(HttpResponse::BuiltinError(502, None));
                    if let Some(span_key) = hop_span_key {
                        events.emit(Event::Trace(TraceEvent::EndSpan {
                            key: Cow::Owned(span_key),
                            name: Cow::Borrowed("ferron.accel_redirect"),
                            error: Some("disallowed target".to_string()),
                            attributes: vec![],
                            control_plane_metadata: control_plane_metadata.clone(),
                        }));
                    }
                    break;
                }
            }
            let effective_query = target_query.or_else(|| base_parts.uri.query());
            let Ok(new_uri) = format_path_and_query(base_parts.uri.path(), effective_query) else {
                emit_accel_redirect_error(
                    events,
                    format!("Invalid X-Accel-Redirect URI for target '{target}'"),
                    "accel_redirect_error",
                    &log_trace_context,
                );
                ctx.res = Some(HttpResponse::BuiltinError(502, None));
                if let Some(span_key) = hop_span_key {
                    events.emit(Event::Trace(TraceEvent::EndSpan {
                        key: Cow::Owned(span_key),
                        name: Cow::Borrowed("ferron.accel_redirect"),
                        error: Some("invalid uri".to_string()),
                        attributes: vec![],
                        control_plane_metadata: control_plane_metadata.clone(),
                    }));
                }
                break;
            };
            ctx.req = Some(build_redirect_request(base_parts, new_uri.clone()));
            ctx.original_uri = Some(new_uri);
            ctx.routing_uri = base_parts.uri.path().parse().ok();

            accel_ctx.config_resolver.resolve_accel_redirect_named(
                &current_scopes,
                raw_name,
                base_parts.uri.path(),
                ctx,
            )
        } else if target.starts_with('/') {
            let (raw_path, target_query) = match target.split_once('?') {
                Some((path, query)) => (path, Some(query)),
                None => (target.as_str(), None),
            };
            if let Err(err) = check_backslash_in_path(raw_path, accel_ctx.reject_backslash) {
                emit_accel_redirect_error(
                    events,
                    format!("Invalid X-Accel-Redirect path '{target}': {err}"),
                    "accel_redirect_error",
                    &log_trace_context,
                );
                ctx.res = Some(HttpResponse::BuiltinError(502, None));
                if let Some(span_key) = hop_span_key {
                    events.emit(Event::Trace(TraceEvent::EndSpan {
                        key: Cow::Owned(span_key),
                        name: Cow::Borrowed("ferron.accel_redirect"),
                        error: Some(err.to_string()),
                        attributes: vec![],
                        control_plane_metadata: control_plane_metadata.clone(),
                    }));
                }
                break;
            }
            let canonicalized = match canonicalize_path(raw_path) {
                Ok(c) => c,
                Err(err) => {
                    emit_accel_redirect_error(
                        events,
                        format!("Invalid X-Accel-Redirect path '{target}': {err}"),
                        "accel_redirect_error",
                        &log_trace_context,
                    );
                    ctx.res = Some(HttpResponse::BuiltinError(502, None));
                    if let Some(span_key) = hop_span_key {
                        events.emit(Event::Trace(TraceEvent::EndSpan {
                            key: Cow::Owned(span_key),
                            name: Cow::Borrowed("ferron.accel_redirect"),
                            error: Some(err.to_string()),
                            attributes: vec![],
                            control_plane_metadata: control_plane_metadata.clone(),
                        }));
                    }
                    break;
                }
            };
            // Check per-upstream allowlist after canonicalization so paths like
            // `/allowed/../secret` cannot bypass prefix restrictions.
            if let Some(ref allowed) = allowed_prefixes {
                if !allowed
                    .iter()
                    .any(|prefix| target_matches_allowed_prefix(&canonicalized.routing, prefix))
                {
                    emit_accel_redirect_error(
                        events,
                        format!(
                            "X-Accel-Redirect target '{target}' is not allowed for this upstream"
                        ),
                        "accel_redirect_error",
                        &log_trace_context,
                    );
                    ctx.res = Some(HttpResponse::BuiltinError(502, None));
                    if let Some(span_key) = hop_span_key {
                        events.emit(Event::Trace(TraceEvent::EndSpan {
                            key: Cow::Owned(span_key),
                            name: Cow::Borrowed("ferron.accel_redirect"),
                            error: Some("disallowed target".to_string()),
                            attributes: vec![],
                            control_plane_metadata: control_plane_metadata.clone(),
                        }));
                    }
                    break;
                }
            }
            let effective_query = target_query.or_else(|| base_parts.uri.query());
            let forwarding_path = if accel_ctx.url_sanitize_enabled {
                canonicalized.forwarding.as_ref()
            } else {
                raw_path
            };
            let Ok(new_uri) = format_path_and_query(forwarding_path, effective_query) else {
                emit_accel_redirect_error(
                    events,
                    format!("Invalid X-Accel-Redirect URI for target '{target}'"),
                    "accel_redirect_error",
                    &log_trace_context,
                );
                ctx.res = Some(HttpResponse::BuiltinError(502, None));
                if let Some(span_key) = hop_span_key {
                    events.emit(Event::Trace(TraceEvent::EndSpan {
                        key: Cow::Owned(span_key),
                        name: Cow::Borrowed("ferron.accel_redirect"),
                        error: Some("invalid uri".to_string()),
                        attributes: vec![],
                        control_plane_metadata: control_plane_metadata.clone(),
                    }));
                }
                break;
            };
            ctx.req = Some(build_redirect_request(base_parts, new_uri.clone()));
            ctx.original_uri = Some(new_uri);
            ctx.routing_uri = canonicalized.routing.parse().ok();

            accel_ctx.config_resolver.resolve_accel_redirect_path(
                &current_scopes,
                &canonicalized.routing,
                ctx,
            )
        } else {
            emit_accel_redirect_error(
                events,
                format!("Invalid X-Accel-Redirect target '{target}': must start with '/' or '@'"),
                "accel_redirect_error",
                &log_trace_context,
            );
            ctx.res = Some(HttpResponse::BuiltinError(502, None));
            if let Some(span_key) = hop_span_key {
                events.emit(Event::Trace(TraceEvent::EndSpan {
                    key: Cow::Owned(span_key),
                    name: Cow::Borrowed("ferron.accel_redirect"),
                    error: Some("invalid target".to_string()),
                    attributes: vec![],
                    control_plane_metadata: control_plane_metadata.clone(),
                }));
            }
            break;
        };

        let Some(target_resolution) = resolution else {
            emit_accel_redirect_error(
                events,
                format!("X-Accel-Redirect target '{target}' did not match any configured accel_redirect block"),
                "accel_redirect_error",
                &log_trace_context,
            );
            ctx.res = Some(HttpResponse::BuiltinError(502, None));
            if let Some(span_key) = hop_span_key {
                events.emit(Event::Trace(TraceEvent::EndSpan {
                    key: Cow::Owned(span_key),
                    name: Cow::Borrowed("ferron.accel_redirect"),
                    error: Some("unmatched target".to_string()),
                    attributes: vec![],
                    control_plane_metadata: control_plane_metadata.clone(),
                }));
            }
            break;
        };

        ctx.configuration = target_resolution.configuration;
        ctx.has_accel_redirect_targets = target_resolution.has_accel_redirect_targets;
        current_scopes = target_resolution.accel_redirect_scopes;

        let log_fields = custom_access_log_fields(ctx);
        log_fields.insert(
            "ferron.accel_redirect.target".into(),
            CustomAccessLogField::String(target),
        );
        log_fields.insert(
            "ferron.accel_redirect.depth".into(),
            CustomAccessLogField::U64(redirect_depth as u64),
        );

        let mut chained = false;
        {
            let hop_outcome = run_forward_and_file_stages(
                ctx,
                pipeline,
                file_pipeline,
                events,
                "AccelRedirect ",
                &target_resolution.location_path.path_segments,
                hop_span_key.as_deref(),
                remaining_timeout,
                control_plane_metadata.clone(),
                &log_trace_context,
            )
            .await;

            if let Some((hop_executed_stages, mut hop_stage_hooks)) = hop_outcome {
                if matches!(ctx.res, Some(HttpResponse::InternalRedirect { .. })) {
                    drop(hop_stage_hooks);
                    let mut prev_extensions =
                        std::mem::replace(&mut ctx.extensions, ferron_http::TypeMap::new());
                    transfer_shared_extensions(&mut prev_extensions, &mut ctx.extensions);
                    chained = true;
                } else {
                    if let Some(HttpResponse::Custom(ref mut response)) = ctx.res {
                        merge_preserved_headers(response, &accumulated_headers);
                    }
                    if let Err(error) = pipeline
                        .execute_inverse_with_hooks(ctx, hop_executed_stages, &mut hop_stage_hooks)
                        .await
                    {
                        emit_error_with_trace(
                            events,
                            format!("AccelRedirect Pipeline inverse execution error: {error}"),
                            log_trace_context.clone(),
                            vec![(
                                "error.type",
                                LogAttributeValue::String("pipeline_inverse_error".into()),
                            )],
                        );
                        ctx.res = Some(HttpResponse::BuiltinError(500, None));
                    }
                    drop(hop_stage_hooks);
                }
            }
        }

        if let Some(span_key) = hop_span_key {
            events.emit(Event::Trace(TraceEvent::EndSpan {
                key: Cow::Owned(span_key),
                name: Cow::Borrowed("ferron.accel_redirect"),
                error: ctx.res.as_ref().and_then(|r| match r {
                    HttpResponse::BuiltinError(s, _) if *s >= 400 => {
                        Some(format!("builtin error {s}"))
                    }
                    _ => None,
                }),
                attributes: vec![],
                control_plane_metadata: control_plane_metadata.clone(),
            }));
        }

        if !chained {
            break;
        }
    }

    // Always restore outer state before outer `run_inverse` stages execute.
    let mut hop_extensions = std::mem::replace(&mut ctx.extensions, outer_extensions);
    if let Some(mtls) = hop_extensions.remove::<MtlsCertificates>() {
        ctx.extensions.insert::<MtlsCertificates>(mtls);
    }
    if let Some(log_fields) = hop_extensions.remove::<CustomAccessLogFields>() {
        ctx.extensions.insert::<CustomAccessLogFields>(log_fields);
    }
    ctx.configuration = outer_configuration;
    ctx.original_uri = outer_original_uri;
    ctx.routing_uri = outer_routing_uri;
    ctx.has_accel_redirect_targets = outer_has_targets;
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_pipeline_stages(
    ctx: &mut HttpContext,
    pipeline: &Pipeline<HttpContext>,
    file_pipeline: &Pipeline<HttpFileContext>,
    events: &CompositeEventSink,
    log_prefix: &str,
    path_segments: &[String],
    request_span_key: Option<&str>,
    timeout_duration: Option<Duration>,
    control_plane_metadata: Option<Arc<std::collections::BTreeMap<String, String>>>,
    accel_redirect_ctx: Option<AccelRedirectContext<'_>>,
) {
    let has_traces = events.has_trace_sinks();
    let pipeline_span_key =
        request_span_key.map(|_| super::observability::next_span_key("pipeline"));
    let log_trace_context = ctx
        .get::<trace_context::TraceContextKey>()
        .map(trace_context::to_event_trace_context);

    // Remove the base URL if path segments were matched
    if !strip_request_path_prefix(ctx, path_segments) {
        return;
    }

    if let (true, Some(request_span_key), Some(pipeline_span_key)) =
        (has_traces, request_span_key, pipeline_span_key.as_ref())
    {
        events.emit(Event::Trace(TraceEvent::StartSpan {
            key: Cow::Owned(pipeline_span_key.clone()),
            name: Cow::Borrowed("ferron.pipeline.execute"),
            parent: Some(Parent::ByKey(request_span_key.to_string())),
            trace_context: None,
            builder_attributes: vec![],
            attributes: vec![(
                "ferron.pipeline.log_prefix",
                TraceAttributeValue::String(log_prefix.to_string()),
            )],
            links: vec![],
            control_plane_metadata: control_plane_metadata.clone(),
        }));
    }

    let instant = std::time::Instant::now();

    if let Some((executed_stages, mut stage_hooks)) = run_forward_and_file_stages(
        ctx,
        pipeline,
        file_pipeline,
        events,
        log_prefix,
        &[],
        pipeline_span_key.as_deref(),
        timeout_duration,
        control_plane_metadata.clone(),
        &log_trace_context,
    )
    .await
    {
        if matches!(ctx.res, Some(HttpResponse::InternalRedirect { .. })) {
            if let Some(accel_ctx) = accel_redirect_ctx {
                execute_accel_redirect_chain(
                    ctx,
                    pipeline,
                    file_pipeline,
                    events,
                    accel_ctx,
                    pipeline_span_key.as_deref().or(request_span_key),
                    timeout_duration.map(|d| d.saturating_sub(instant.elapsed())),
                    control_plane_metadata.clone(),
                )
                .await;
            } else {
                ctx.res = Some(HttpResponse::BuiltinError(500, None));
            }
        }

        if let Err(error) = pipeline
            .execute_inverse_with_hooks(ctx, executed_stages, &mut stage_hooks)
            .await
        {
            emit_error_with_trace(
                events,
                format!("{log_prefix}Pipeline inverse execution error: {error}"),
                log_trace_context,
                vec![(
                    "error.type",
                    LogAttributeValue::String("pipeline_inverse_error".into()),
                )],
            );
            ctx.res = Some(HttpResponse::BuiltinError(500, None));
        }

        // Flush any remaining stage spans before ending the pipeline execution span.
        drop(stage_hooks);
    }

    // End pipeline execution span
    if let Some(pipeline_span_key) = pipeline_span_key {
        events.emit(Event::Trace(TraceEvent::EndSpan {
            key: Cow::Owned(pipeline_span_key),
            name: Cow::Borrowed("ferron.pipeline.execute"),
            error: ctx.res.as_ref().and_then(|r| match r {
                HttpResponse::BuiltinError(s, _) if *s >= 400 => {
                    Some(format!("builtin error {}", s))
                }
                _ => None,
            }),
            attributes: vec![],
            control_plane_metadata: control_plane_metadata.clone(),
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ferron_core::config::{
        ServerConfigurationBlock, ServerConfigurationDirectiveEntry,
        ServerConfigurationHostFilters, ServerConfigurationPort, ServerConfigurationValue,
    };
    use ferron_core::pipeline::{PipelineError, Stage};
    use ferron_http::accel_redirect::extract_accel_redirect;
    use ferron_http::HttpRequest;
    use http::{header, HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
    use http_body_util::Full;
    use rustc_hash::FxHashMap;

    use crate::config::prepare_host_config;
    use crate::handler::request_handler;

    struct MockHeaderStage;
    struct MockHeaderState;
    impl ferron_http::TypeMapKey for MockHeaderState {
        type Value = HeaderValue;
    }

    #[async_trait::async_trait(?Send)]
    impl Stage<HttpContext> for MockHeaderStage {
        fn name(&self) -> &str {
            "mock_header"
        }

        async fn run(&self, ctx: &mut HttpContext) -> Result<bool, PipelineError> {
            if let Some(val) = ctx
                .configuration
                .get_value("mock_header", false)
                .and_then(|v| v.as_str())
                .and_then(|s| HeaderValue::from_str(s).ok())
            {
                ctx.extensions.insert::<MockHeaderState>(val);
            }
            Ok(true)
        }

        async fn run_inverse(&self, ctx: &mut HttpContext) -> Result<(), PipelineError> {
            // Intentionally uses `get` (not `remove`) like real HeadersStage!
            let Some(val) = ctx.extensions.get::<MockHeaderState>().cloned() else {
                return Ok(());
            };
            if let Some(HttpResponse::Custom(ref mut resp)) = ctx.res {
                resp.headers_mut()
                    .insert(header::HeaderName::from_static("x-mock-header"), val);
            }
            Ok(())
        }
    }

    struct MockUpstreamStage {
        call_count: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait(?Send)]
    impl Stage<HttpContext> for MockUpstreamStage {
        fn name(&self) -> &str {
            "mock_upstream"
        }

        async fn run(&self, ctx: &mut HttpContext) -> Result<bool, PipelineError> {
            let Some(target) = ctx
                .configuration
                .get_value("mock_redirect", false)
                .and_then(|v| v.as_str())
                .map(str::to_owned)
            else {
                return Ok(true);
            };
            self.call_count.fetch_add(1, Ordering::Relaxed);
            // Consume ctx.req just like ReverseProxyStage does.
            let _req = ctx.req.take();

            let mut headers = HeaderMap::new();
            headers.insert(
                ferron_http::accel_redirect::X_ACCEL_REDIRECT_HEADER,
                HeaderValue::from_str(&target).unwrap(),
            );
            if let Some(ct) = ctx
                .configuration
                .get_value("mock_ct", false)
                .and_then(|v| v.as_str())
                .and_then(|s| HeaderValue::from_str(s).ok())
            {
                headers.insert(header::CONTENT_TYPE, ct);
            }
            if let Some(cd) = ctx
                .configuration
                .get_value("mock_cd", false)
                .and_then(|v| v.as_str())
                .and_then(|s| HeaderValue::from_str(s).ok())
            {
                headers.insert(header::CONTENT_DISPOSITION, cd);
            }
            if let Some(cookie) = ctx
                .configuration
                .get_value("mock_cookie", false)
                .and_then(|v| v.as_str())
                .and_then(|s| HeaderValue::from_str(s).ok())
            {
                headers.append(header::SET_COOKIE, cookie);
            }
            let policy = ferron_http::accel_redirect::parse_accel_redirect_policy(
                ctx.configuration.layers.last().unwrap(),
            );
            if let Some(action) =
                extract_accel_redirect(&headers, &policy, ctx.has_accel_redirect_targets)
            {
                ctx.res = Some(match action {
                    ferron_http::accel_redirect::AccelRedirectAction::Redirect {
                        target,
                        preserved_headers,
                        allowed_prefixes,
                    } => HttpResponse::InternalRedirect {
                        target,
                        preserved_headers,
                        allowed_prefixes,
                    },
                    ferron_http::accel_redirect::AccelRedirectAction::Forbidden { .. } => {
                        HttpResponse::BuiltinError(502, None)
                    }
                });
                return Ok(false);
            }
            ctx.res = Some(HttpResponse::Custom(
                Response::builder()
                    .status(StatusCode::OK)
                    .body(
                        Full::new(Bytes::from_static(b"upstream"))
                            .map_err(|e| match e {})
                            .boxed_unsync(),
                    )
                    .unwrap(),
            ));
            Ok(false)
        }
    }

    struct MockTargetResponderStage;

    #[async_trait::async_trait(?Send)]
    impl Stage<HttpContext> for MockTargetResponderStage {
        fn name(&self) -> &str {
            "mock_target"
        }

        async fn run(&self, ctx: &mut HttpContext) -> Result<bool, PipelineError> {
            let Some(kind) = ctx
                .configuration
                .get_value("mock_serve", false)
                .and_then(|v| v.as_str())
                .map(str::to_owned)
            else {
                return Ok(true);
            };
            let req = ctx.req.as_ref().unwrap();
            let method = req.method().clone();
            let uri = req.uri().to_string();

            if kind == "404" {
                ctx.res = Some(HttpResponse::BuiltinError(404, None));
                return Ok(false);
            }
            if kind == "multipart" {
                let resp = Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_TYPE, "multipart/byteranges; boundary=xyz")
                    .header("x-seen-method", method.as_str())
                    .header("x-seen-uri", &uri)
                    .body(
                        Full::new(Bytes::from_static(b"part"))
                            .map_err(|e| match e {})
                            .boxed_unsync(),
                    )
                    .unwrap();
                ctx.res = Some(HttpResponse::Custom(resp));
                return Ok(false);
            }
            let body_bytes = if method == Method::HEAD {
                Bytes::new()
            } else {
                Bytes::from(format!("served:{kind}:{method}:{uri}"))
            };
            let resp = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::CONTENT_LENGTH, "123")
                .header("x-seen-method", method.as_str())
                .header("x-seen-uri", &uri)
                .body(Full::new(body_bytes).map_err(|e| match e {}).boxed_unsync())
                .unwrap();
            ctx.res = Some(HttpResponse::Custom(resp));
            Ok(false)
        }
    }

    fn make_block(
        directives: Vec<(
            &str,
            Vec<ServerConfigurationValue>,
            Option<ServerConfigurationBlock>,
        )>,
    ) -> ServerConfigurationBlock {
        let mut map = FxHashMap::default();
        for (name, args, children) in directives {
            map.entry(name.to_string()).or_insert_with(Vec::new).push(
                ServerConfigurationDirectiveEntry {
                    args,
                    children,
                    span: None,
                },
            );
        }
        ServerConfigurationBlock {
            directives: Arc::new(map),
            matchers: FxHashMap::default(),
            span: None,
        }
    }

    fn s(val: &str) -> ServerConfigurationValue {
        ServerConfigurationValue::String(val.to_string(), None)
    }

    async fn run_req(
        host_block: ServerConfigurationBlock,
        method: Method,
        uri: &str,
        extra_headers: &[(&str, &str)],
    ) -> (Response<crate::handler::ResponseBody>, usize) {
        let calls = Arc::new(AtomicUsize::new(0));
        let pipeline = Pipeline::new()
            .add_stage(Arc::new(MockHeaderStage))
            .add_stage(Arc::new(MockUpstreamStage {
                call_count: Arc::clone(&calls),
            }))
            .add_stage(Arc::new(MockTargetResponderStage));
        let port = ServerConfigurationPort {
            port: Some(80),
            hosts: vec![(
                ServerConfigurationHostFilters {
                    ip: None,
                    host: Some("example.com".to_string()),
                },
                host_block,
            )],
        };
        let resolver = ThreeStageResolver::from_prepared(prepare_host_config(port).unwrap());
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "example.com");
        for (k, v) in extra_headers {
            builder = builder.header(*k, *v);
        }
        let req: HttpRequest = builder
            .body(Empty::new().map_err(|e| match e {}).boxed_unsync())
            .unwrap();
        let resp = request_handler(
            req,
            &pipeline,
            &Pipeline::new(),
            &Pipeline::new(),
            &resolver,
            Some("127.0.0.1:80".parse::<SocketAddr>().unwrap()),
            Some("127.0.0.1:12345".parse::<SocketAddr>().unwrap()),
            None,
            Some("example.com".to_string()),
            false,
            false,
            None,
            CompositeEventSink::new(Vec::new()),
            None,
            None,
            None,
            None,
            None,
            Arc::new(crate::config::HttpTraceSettings::default()),
        )
        .await
        .unwrap();
        (resp, calls.load(Ordering::Relaxed))
    }

    #[tokio::test]
    async fn basic_redirect_strips_prefix_merges_headers_and_blocks_direct_access() {
        let target = make_block(vec![("mock_serve", vec![s("file")], None)]);
        let host = make_block(vec![
            ("mock_header", vec![s("outer")], None),
            ("mock_redirect", vec![s("/protected/hello.txt")], None),
            ("mock_ct", vec![s("text/custom")], None),
            ("mock_cd", vec![s("attachment; filename=\"hi.txt\"")], None),
            ("mock_cookie", vec![s("tok=1")], None),
            ("accel_redirect", vec![s("/protected")], Some(target)),
        ]);

        let (resp, _) = run_req(host.clone(), Method::GET, "/download?orig=1", &[]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp
            .headers()
            .get(&ferron_http::accel_redirect::X_ACCEL_REDIRECT_HEADER)
            .is_none());
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/custom"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"hi.txt\""
        );
        assert_eq!(resp.headers().get(header::SET_COOKIE).unwrap(), "tok=1");
        assert_eq!(resp.headers().get("x-mock-header").unwrap(), "outer");
        assert_eq!(
            resp.headers().get("x-seen-uri").unwrap(),
            "/hello.txt?orig=1"
        );
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            body,
            Bytes::from_static(b"served:file:GET:/hello.txt?orig=1")
        );

        // Direct client access never matches accel_redirect (hits upstream instead).
        let (direct, calls) = run_req(
            make_block(vec![(
                "accel_redirect",
                vec![s("/protected")],
                Some(make_block(vec![("mock_serve", vec![s("file")], None)])),
            )]),
            Method::GET,
            "/protected/hello.txt",
            &[],
        )
        .await;
        assert_eq!(direct.status(), StatusCode::NOT_FOUND);
        assert_eq!(calls, 0);
    }

    #[tokio::test]
    async fn converts_post_put_to_get_preserves_head_and_query_replacement() {
        let target = make_block(vec![("mock_serve", vec![s("file")], None)]);
        let host = make_block(vec![
            ("mock_redirect", vec![s("/protected/a.bin?new=2")], None),
            ("accel_redirect", vec![s("/protected")], Some(target)),
        ]);

        for method in [Method::POST, Method::PUT] {
            let (resp, _) = run_req(host.clone(), method, "/dl?old=1", &[]).await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(resp.headers().get("x-seen-method").unwrap(), "GET");
            assert_eq!(resp.headers().get("x-seen-uri").unwrap(), "/a.bin?new=2");
        }

        let (head_resp, _) = run_req(host, Method::HEAD, "/dl?old=1", &[]).await;
        assert_eq!(head_resp.status(), StatusCode::OK);
        assert_eq!(head_resp.headers().get("x-seen-method").unwrap(), "HEAD");
        assert_eq!(
            head_resp.headers().get(header::CONTENT_LENGTH).unwrap(),
            "123"
        );
        let body = head_resp.into_body().collect().await.unwrap().to_bytes();
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn rejects_traversal_unconfigured_external_and_allowlist_bypass() {
        for bad in [
            "/protected/../../etc/passwd",
            "/protected/%2e%2e/other/x",
            "/protected/%00file",
            "/protected\\file",
            "http://evil.com/x",
            "/unknown/file",
        ] {
            let target = make_block(vec![("mock_serve", vec![s("ok")], None)]);
            let host = make_block(vec![
                ("mock_redirect", vec![s(bad)], None),
                ("accel_redirect", vec![s("/protected")], Some(target)),
            ]);
            let (resp, _) = run_req(host, Method::GET, "/dl", &[]).await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_GATEWAY,
                "expected 502 for {bad}"
            );
        }

        // Post-canonicalization allowlist bypass: /allowed/../other must fail 502.
        let host = make_block(vec![
            ("mock_redirect", vec![s("/allowed/../other/secret")], None),
            ("x_accel_redirect", vec![s("/allowed")], None),
            (
                "accel_redirect",
                vec![s("/allowed")],
                Some(make_block(vec![("mock_serve", vec![s("allowed")], None)])),
            ),
            (
                "accel_redirect",
                vec![s("/other")],
                Some(make_block(vec![("mock_serve", vec![s("secret")], None)])),
            ),
        ]);
        let (resp, _) = run_req(host, Method::GET, "/dl", &[]).await;
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn chained_redirects_accumulate_headers_and_loops_return_500() {
        let hop2 = make_block(vec![
            ("mock_serve", vec![s("final")], None),
            ("mock_header", vec![s("inner")], None),
        ]);
        let hop1 = make_block(vec![
            ("mock_redirect", vec![s("/step2/doc.txt")], None),
            ("mock_cookie", vec![s("hop1=1")], None),
            ("mock_ct", vec![s("text/plain")], None),
        ]);
        let host = make_block(vec![
            ("mock_redirect", vec![s("/step1/start")], None),
            ("mock_cookie", vec![s("hop0=1")], None),
            ("accel_redirect", vec![s("/step1")], Some(hop1)),
            ("accel_redirect", vec![s("/step2")], Some(hop2)),
        ]);

        let (resp, _) = run_req(host, Method::GET, "/dl", &[]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let cookies: Vec<_> = resp
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(cookies, vec!["hop0=1", "hop1=1"]);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain"
        );
        assert_eq!(resp.headers().get("x-mock-header").unwrap(), "inner");

        // Self-loop exceeds MAX_INTERNAL_REDIRECTS and returns 500.
        let loop_target = make_block(vec![("mock_redirect", vec![s("/loop/again")], None)]);
        let loop_host = make_block(vec![
            ("mock_redirect", vec![s("/loop/start")], None),
            ("accel_redirect", vec![s("/loop")], Some(loop_target)),
        ]);
        let (resp, _) = run_req(loop_host, Method::GET, "/dl", &[]).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn named_target_404_and_multipart_header_preservation() {
        let named = make_block(vec![("mock_serve", vec![s("named")], None)]);
        let host_named = make_block(vec![
            ("mock_redirect", vec![s("@fallback")], None),
            ("accel_redirect", vec![s("@fallback")], Some(named)),
        ]);
        let (resp, _) = run_req(host_named, Method::GET, "/orig/path?q=9", &[]).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("x-seen-uri").unwrap(), "/orig/path?q=9");

        // 404 target does not inherit upstream Content-Disposition / Content-Type.
        let host_404 = make_block(vec![
            ("mock_redirect", vec![s("/protected/missing")], None),
            ("mock_ct", vec![s("application/pdf")], None),
            ("mock_cd", vec![s("attachment")], None),
            (
                "accel_redirect",
                vec![s("/protected")],
                Some(make_block(vec![("mock_serve", vec![s("404")], None)])),
            ),
        ]);
        let (resp_404, _) = run_req(host_404, Method::GET, "/dl", &[]).await;
        assert_eq!(resp_404.status(), StatusCode::NOT_FOUND);
        assert!(resp_404
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .is_none());

        // Multi-range 206 keeps multipart/byteranges Content-Type.
        let host_mp = make_block(vec![
            ("mock_redirect", vec![s("/protected/file")], None),
            ("mock_ct", vec![s("text/plain")], None),
            ("mock_cd", vec![s("attachment")], None),
            (
                "accel_redirect",
                vec![s("/protected")],
                Some(make_block(vec![("mock_serve", vec![s("multipart")], None)])),
            ),
        ]);
        let (resp_mp, _) = run_req(host_mp, Method::GET, "/dl", &[]).await;
        assert_eq!(resp_mp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp_mp.headers().get(header::CONTENT_TYPE).unwrap(),
            "multipart/byteranges; boundary=xyz"
        );
        assert_eq!(
            resp_mp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment"
        );
    }

    #[tokio::test]
    async fn sibling_location_scopes_stay_isolated() {
        let app_a = make_block(vec![
            ("mock_redirect", vec![s("/secret/doc")], None),
            (
                "accel_redirect",
                vec![s("/secret")],
                Some(make_block(vec![("mock_serve", vec![s("app-a")], None)])),
            ),
        ]);
        let app_b = make_block(vec![("mock_redirect", vec![s("/secret/doc")], None)]);
        let host = make_block(vec![
            ("location", vec![s("/app-a")], Some(app_a.clone())),
            ("location", vec![s("/app-b")], Some(app_b)),
        ]);

        let (resp_a, _) = run_req(host.clone(), Method::GET, "/app-a/dl", &[]).await;
        assert_eq!(resp_a.status(), StatusCode::OK);
        let body_a = resp_a.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body_a, Bytes::from_static(b"served:app-a:GET:/doc"));

        let (resp_b, _) = run_req(host.clone(), Method::GET, "/app-b/dl", &[]).await;
        // No accel_redirect targets are in scope for /app-b, so X-Accel-Redirect is inert.
        assert_eq!(resp_b.status(), StatusCode::OK);
        let body_b = resp_b.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body_b, Bytes::from_static(b"upstream"));

        // Even when /app-b has its own unrelated target, it cannot access /app-a's /secret.
        let app_c = make_block(vec![
            ("mock_redirect", vec![s("/secret/doc")], None),
            (
                "accel_redirect",
                vec![s("/other")],
                Some(make_block(vec![("mock_serve", vec![s("app-c")], None)])),
            ),
        ]);
        let host_c = make_block(vec![
            ("location", vec![s("/app-a")], Some(app_a)),
            ("location", vec![s("/app-c")], Some(app_c)),
        ]);
        let (resp_c, _) = run_req(host_c, Method::GET, "/app-c/dl", &[]).await;
        assert_eq!(resp_c.status(), StatusCode::BAD_GATEWAY);
    }
}
