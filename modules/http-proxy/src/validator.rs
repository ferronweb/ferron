use std::collections::HashMap;
use std::str::FromStr;

use ferron_core::config::parse_duration;
use ferron_core::config::validator::{
    entry_span, first_entry_span, ConfigurationValidationError, ConfigurationValidator,
    ConfigurationValidatorContext,
};
use ferron_core::config::{
    ServerConfigurationBlock, ServerConfigurationDirectiveEntry,
    ServerConfigurationInterpolatedStringPart, ServerConfigurationValue,
};
use http::header::HeaderName;

pub struct ProxyConfigurationValidator;

impl ConfigurationValidator for ProxyConfigurationValidator {
    fn validate_block(
        &self,
        config: &ServerConfigurationBlock,
        ctx: &mut ferron_core::config::validator::ConfigurationValidatorContext,
    ) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
        let is_global = ctx.is_global;
        let used_directives = &mut ctx.used_directives;
        if is_global {
            if let Some(entries) = config.directives.get("proxy_concurrent_conns") {
                used_directives.insert("proxy_concurrent_conns".to_string());
                for e in entries {
                    if let Some(val) = e.args.first().and_then(|v| v.as_number()) {
                        if val < 0 {
                            return Err(ConfigurationValidationError::from(
                                "Invalid `proxy_concurrent_conns` — must be non-negative",
                            )
                            .with_span(entry_span(e)));
                        }
                    } else {
                        return Err(ConfigurationValidationError::from(
                            "Invalid `proxy_concurrent_conns` — expected a number",
                        )
                        .with_span(entry_span(e)));
                    }
                }
            }
        }
        if let Some(entries) = config.directives.get("proxy") {
            used_directives.insert("proxy".to_string());
            validate_proxy_entries(entries, ctx)?;
        }
        Ok(())
    }
}

fn validate_proxy_entries(
    entries: &[ServerConfigurationDirectiveEntry],
    ctx: &mut ConfigurationValidatorContext,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    for entry in entries {
        if entry.args.len() > 1 {
            return Err(ConfigurationValidationError::from(
                "The `proxy` directive may have at most one shorthand upstream argument",
            )
            .with_span(entry_span(entry)));
        }
        for arg in &entry.args {
            if arg.as_string_with_interpolations(&HashMap::new()).is_none() {
                return Err(ConfigurationValidationError::from(
                    "Invalid proxy upstream URL — expected a string",
                )
                .with_span(entry_span(entry)));
            }
            warn_user_controlled_upstream(arg, entry, ctx);
        }
        if let Some(block) = &entry.children {
            validate_proxy_block(block, ctx)?;
        }
    }
    Ok(())
}

fn validate_lb_algorithm(
    block: &ServerConfigurationBlock,
    ctx: &mut ConfigurationValidatorContext,
    sub: &mut std::collections::HashSet<String>,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    ferron_core::validate_nested!(block, used(sub), algorithm, args(1) => [ServerConfigurationValue::String(_, _)]);
    if let Some(algorithm) = block.directives.get("algorithm").and_then(|a| a.first()) {
        if algorithm
            .args
            .first()
            .is_some_and(|v| v.as_str() == Some("p2c_ewma"))
        {
            if let Some(algo_children) = &algorithm.children {
                let mut sub = std::collections::HashSet::new();
                ferron_core::validate_nested!(algo_children, used(sub), alpha, args(1) => [ServerConfigurationValue::Number(_, _) | ServerConfigurationValue::Float(_, _)]);
                ferron_core::validate_nested!(algo_children, used(sub), connection_penalty, args(1) => [ServerConfigurationValue::Number(_, _) | ServerConfigurationValue::Float(_, _)]);
                if block.directives.contains_key("decay_half_life") {
                    sub.insert("decay_half_life".to_string());
                }
                validate_duration(block, "decay_half_life")?;
                if block.directives.contains_key("default_ewma") {
                    sub.insert("default_ewma".to_string());
                }
                validate_duration(block, "default_ewma")?;

                ferron_core::check_unused_subdirectives!(
                    block,
                    sub,
                    &mut ctx.diagnostics,
                    ctx.scope.clone()
                );
            }
        }
    }

    Ok(())
}

fn validate_proxy_block(
    block: &ServerConfigurationBlock,
    ctx: &mut ConfigurationValidatorContext,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    let mut sub = std::collections::HashSet::new();

    validate_lb_algorithm(block, ctx, &mut sub)?;
    validate_circuit_breaker_directives(block, ctx, &mut sub)?;
    ferron_core::validate_nested!(block, used(sub), retry_connection, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
    validate_retry_budget_directives(block, ctx, &mut sub)?;
    if block.directives.contains_key("max_retries_per_upstream") {
        sub.insert("max_retries_per_upstream".to_string());
    }
    validate_number(block, "max_retries_per_upstream", 0)?;
    if block.directives.contains_key("retry_interval") {
        sub.insert("retry_interval".to_string());
    }
    validate_duration(block, "retry_interval")?;
    ferron_core::validate_nested!(block, used(sub), keepalive, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
    ferron_core::validate_nested!(block, used(sub), http2, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
    ferron_core::validate_nested!(block, used(sub), http2_only, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
    ferron_core::validate_nested!(block, used(sub), intercept_errors, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
    ferron_http::accel_redirect::validate_x_accel_redirect_directive(block, &mut sub)?;
    ferron_core::validate_nested!(block, used(sub), no_verification, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
    if block_flag(block, "no_verification") == Some(true) {
        ctx.add_best_practice_violation(
            "`proxy.no_verification` disables TLS certificate verification for HTTPS upstreams; use it only for testing or tightly controlled internal networks",
            first_entry_span(block, "no_verification"),
        );
    }
    ferron_core::validate_nested!(block, used(sub), proxy_header, optional args(1) => [ServerConfigurationValue::String(_, _)]);
    if block.directives.contains_key("request_header") {
        sub.insert("request_header".to_string());
    }
    validate_request_header(block)?;
    validate_upstream_directives(block, ctx, &mut sub)?;
    validate_srv_directives(block, ctx, &mut sub)?;

    ferron_core::check_unused_subdirectives!(block, sub, &mut ctx.diagnostics, ctx.scope.clone());
    Ok(())
}

fn validate_number(
    block: &ServerConfigurationBlock,
    name: &str,
    min: i64,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    if let Some(entries) = block.directives.get(name) {
        for e in entries {
            if let Some(val) = e.args.first().and_then(|v| v.as_number()) {
                if val < min {
                    return Err(ConfigurationValidationError::from(format!(
                        "Invalid `{name}` — must be >= {min}"
                    ))
                    .with_span(entry_span(e)));
                }
            } else {
                return Err(ConfigurationValidationError::from(format!(
                    "Invalid `{name}` — expected a number"
                ))
                .with_span(entry_span(e)));
            }
        }
    }
    Ok(())
}

fn validate_duration(
    block: &ServerConfigurationBlock,
    name: &str,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    if let Some(entries) = block.directives.get(name) {
        for entry in entries {
            if let Some(val) = entry.args.first().and_then(|v| v.as_str()) {
                parse_duration(val).map_err(|parse_err| {
                    ConfigurationValidationError::from(format!(
                        "Invalid `{name}` duration: {parse_err}"
                    ))
                    .with_span(entry_span(entry))
                })?;
            } else {
                return Err(ConfigurationValidationError::from(format!(
                    "Invalid `{name}` — expected a duration string"
                ))
                .with_span(entry_span(entry)));
            }
        }
    }
    Ok(())
}

fn validate_request_header(
    block: &ServerConfigurationBlock,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    if let Some(entries) = block.directives.get("request_header") {
        for entry in entries {
            if entry.args.is_empty() {
                return Err(ConfigurationValidationError::from(
                    "request_header requires at least one argument",
                )
                .with_span(entry_span(entry)));
            }
            let first = entry.args[0].as_str().ok_or_else(|| {
                ConfigurationValidationError::from("The header name must be a string")
                    .with_span(entry_span(entry))
            })?;
            let (name, needs_value) = match first.chars().next() {
                Some('+') => (&first[1..], true),
                Some('-') => (&first[1..], false),
                _ => (first, true),
            };
            HeaderName::from_str(name).map_err(|parse_err| {
                ConfigurationValidationError::from(format!(
                    "Invalid header name '{name}': {parse_err}"
                ))
                .with_span(entry_span(entry))
            })?;
            if needs_value
                && entry
                    .args
                    .get(1)
                    .and_then(|v| v.as_string_with_interpolations(&HashMap::new()))
                    .is_none()
            {
                return Err(ConfigurationValidationError::from(
                    "request_header requires a value for add/replace operations",
                )
                .with_span(entry_span(entry)));
            }
        }
    }
    Ok(())
}

fn validate_upstream_directives(
    block: &ServerConfigurationBlock,
    ctx: &mut ConfigurationValidatorContext,
    parent_used: &mut std::collections::HashSet<String>,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    if let Some(entries) = block.directives.get("upstream") {
        parent_used.insert("upstream".to_string());
        for e in entries {
            if e.args
                .first()
                .and_then(|v| v.as_string_with_interpolations(&HashMap::new()))
                .is_none()
            {
                return Err(ConfigurationValidationError::from(
                    "The `upstream` directive requires a URL argument",
                )
                .with_span(entry_span(e)));
            }
            if let Some(value) = e.args.first() {
                warn_user_controlled_upstream(value, e, ctx);
            }
            if let Some(up_block) = &e.children {
                validate_upstream_block(up_block, ctx)?;
            }
        }
    }
    Ok(())
}

fn validate_upstream_block(
    block: &ServerConfigurationBlock,
    ctx: &mut ConfigurationValidatorContext,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    let mut sub = std::collections::HashSet::new();

    validate_active_check_directives(block, ctx, &mut sub)?;
    ferron_core::validate_nested!(block, used(sub), limit, args(1) => [ServerConfigurationValue::Number(_, _)]);
    if block.directives.contains_key("idle_timeout") {
        sub.insert("idle_timeout".to_string());
    }
    if block
        .get_value("idle_timeout")
        .is_none_or(|v| v.as_boolean() != Some(false))
    {
        validate_duration(block, "idle_timeout")?;
    }
    ferron_core::validate_nested!(block, used(sub), unix, args(1) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)]);
    ferron_core::validate_nested!(block, used(sub), weight, args(1) => [ServerConfigurationValue::Number(_, _)]);
    ferron_core::validate_nested!(block, used(sub), priority, args(1) => [ServerConfigurationValue::Number(_, _)]);
    ferron_core::validate_nested!(block, used(sub), cert, args(1) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)]);
    ferron_core::validate_nested!(block, used(sub), key, args(1) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)]);
    ferron_core::validate_nested!(block, used(sub), logical_dns, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
    ferron_core::validate_nested!(block, used(sub), dns_servers, args(1) => [ServerConfigurationValue::String(_, _)]);
    if block.directives.contains_key("connection_timeout") {
        sub.insert("connection_timeout".to_string());
    }
    validate_duration(block, "connection_timeout")?;
    // STUB: Intentional platform stub. The `unix` subdirective is rejected on non-Unix
    // platforms; on Unix the full validation below applies.
    #[cfg(not(unix))]
    if block.directives.contains_key("unix") {
        return Err(ConfigurationValidationError::from(
            "Unix sockets are not supported on this platform",
        )
        .with_span(first_entry_span(block, "unix")));
    }

    ferron_core::check_unused_subdirectives!(block, sub, &mut ctx.diagnostics, ctx.scope.clone());
    Ok(())
}

fn validate_srv_directives(
    block: &ServerConfigurationBlock,
    ctx: &mut ferron_core::config::validator::ConfigurationValidatorContext,
    parent_used: &mut std::collections::HashSet<String>,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    if let Some(entries) = block.directives.get("srv") {
        parent_used.insert("srv".to_string());
        for e in entries {
            if e.args.first().and_then(|v| v.as_str()).is_none() {
                return Err(ConfigurationValidationError::from(
                    "The `srv` directive requires an SRV record name argument",
                )
                .with_span(entry_span(e)));
            }
            if let Some(srv_block) = &e.children {
                validate_srv_block(srv_block, ctx)?;
            }
        }
    }
    Ok(())
}

fn validate_srv_block(
    block: &ServerConfigurationBlock,
    ctx: &mut ferron_core::config::validator::ConfigurationValidatorContext,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    let mut sub = std::collections::HashSet::new();

    if block.directives.contains_key("limit") {
        sub.insert("limit".to_string());
    }
    validate_number(block, "limit", 1)?;
    if block.directives.contains_key("idle_timeout") {
        sub.insert("idle_timeout".to_string());
    }
    validate_duration(block, "idle_timeout")?;
    ferron_core::validate_nested!(block, used(sub), dns_servers, args(1) => [ServerConfigurationValue::String(_, _)]);
    ferron_core::validate_nested!(block, used(sub), weight, args(1) => [ServerConfigurationValue::Number(_, _)]);
    ferron_core::validate_nested!(block, used(sub), priority, args(1) => [ServerConfigurationValue::Number(_, _)]);
    ferron_core::validate_nested!(block, used(sub), cert, args(1) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)]);
    ferron_core::validate_nested!(block, used(sub), key, args(1) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)]);

    ferron_core::check_unused_subdirectives!(block, sub, &mut ctx.diagnostics, ctx.scope.clone());
    Ok(())
}

fn validate_active_check_directives(
    block: &ServerConfigurationBlock,
    ctx: &mut ConfigurationValidatorContext,
    parent_used: &mut std::collections::HashSet<String>,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    if let Some(ac_entry) = block.directives.get("active_check").and_then(|d| d.first()) {
        parent_used.insert("active_check".to_string());
        if let Some(active_block) = ac_entry.children.as_ref() {
            let mut sub = std::collections::HashSet::new();

            ferron_core::validate_nested!(active_block, used(sub), uri, args(1) => [ServerConfigurationValue::String(_, _)]);
            ferron_core::validate_nested!(active_block, used(sub), method, args(1) => [ServerConfigurationValue::String(_, _)]);
            if active_block.directives.contains_key("interval") {
                sub.insert("interval".to_string());
            }
            validate_duration(active_block, "interval")?;
            if active_block.directives.contains_key("timeout") {
                sub.insert("timeout".to_string());
            }
            validate_duration(active_block, "timeout")?;
            ferron_core::validate_nested!(active_block, used(sub), expect_status, args(1) => [ServerConfigurationValue::String(_, _)]);
            if active_block
                .directives
                .contains_key("response_time_threshold")
            {
                sub.insert("response_time_threshold".to_string());
            }
            validate_duration(active_block, "response_time_threshold")?;
            ferron_core::validate_nested!(active_block, used(sub), body_match, args(1) => [ServerConfigurationValue::String(_, _)]);
            if active_block.directives.contains_key("consecutive_fails") {
                sub.insert("consecutive_fails".to_string());
            }
            validate_number(active_block, "consecutive_fails", 1)?;
            if active_block.directives.contains_key("consecutive_passes") {
                sub.insert("consecutive_passes".to_string());
            }
            validate_number(active_block, "consecutive_passes", 1)?;
            ferron_core::validate_nested!(active_block, used(sub), no_verification, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
            if block_flag(active_block, "no_verification") == Some(true) {
                ctx.add_best_practice_violation(
                "`active_check.no_verification` disables TLS certificate verification for health checks; keep verification enabled unless probes target a strictly internal endpoint",
                first_entry_span(active_block, "no_verification"),
            );
            }

            ferron_core::check_unused_subdirectives!(
                active_block,
                sub,
                &mut ctx.diagnostics,
                ctx.scope.clone()
            );
        }
    }

    Ok(())
}

fn validate_circuit_breaker_directives(
    block: &ServerConfigurationBlock,
    ctx: &mut ConfigurationValidatorContext,
    parent_used: &mut std::collections::HashSet<String>,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    if let Some(cb_entry) = block
        .directives
        .get("circuit_breaker")
        .and_then(|d| d.first())
    {
        parent_used.insert("circuit_breaker".to_string());
        if let Some(cb_block) = cb_entry.children.as_ref() {
            let mut sub = std::collections::HashSet::new();

            if cb_block.directives.contains_key("max_fails") {
                sub.insert("max_fails".to_string());
            }
            validate_number(cb_block, "max_fails", 1)?;
            if cb_block.directives.contains_key("window") {
                sub.insert("window".to_string());
            }
            validate_duration(cb_block, "window")?;
            if cb_block.directives.contains_key("open_duration") {
                sub.insert("open_duration".to_string());
            }
            validate_duration(cb_block, "open_duration")?;
            if cb_block.directives.contains_key("consecutive_passes") {
                sub.insert("consecutive_passes".to_string());
            }
            validate_number(cb_block, "consecutive_passes", 1)?;
            ferron_core::validate_nested!(cb_block, used(sub), record_5xx, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
            if cb_block.directives.contains_key("latency_threshold") {
                sub.insert("latency_threshold".to_string());
            }
            validate_duration(cb_block, "latency_threshold")?;
            if cb_block.directives.contains_key("flapping_transitions") {
                sub.insert("flapping_transitions".to_string());
            }
            validate_number(cb_block, "flapping_transitions", 1)?;
            if cb_block.directives.contains_key("flapping_window") {
                sub.insert("flapping_window".to_string());
            }
            validate_duration(cb_block, "flapping_window")?;
            if cb_block.directives.contains_key("slow_start") {
                sub.insert("slow_start".to_string());
            }
            validate_duration(cb_block, "slow_start")?;

            ferron_core::check_unused_subdirectives!(
                cb_block,
                sub,
                &mut ctx.diagnostics,
                ctx.scope.clone()
            );
        }
    }

    Ok(())
}

fn validate_retry_budget_directives(
    block: &ServerConfigurationBlock,
    ctx: &mut ConfigurationValidatorContext,
    parent_used: &mut std::collections::HashSet<String>,
) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
    if let Some(rb_entry) = block.directives.get("retry_budget").and_then(|d| d.first()) {
        parent_used.insert("retry_budget".to_string());
        if let Some(rb_block) = rb_entry.children.as_ref() {
            let mut sub = std::collections::HashSet::new();

            if rb_block.directives.contains_key("max_retry_rate") {
                sub.insert("max_retry_rate".to_string());
            }
            if let Some(entries) = rb_block.directives.get("max_retry_rate") {
                for e in entries {
                    if let Some(val) = e.args.first() {
                        let rate = val
                            .as_number()
                            .map(|n| n as f64 / 100.0)
                            .or_else(|| val.as_float());
                        match rate {
                            Some(r) if (0.0..=1.0).contains(&r) => {}
                            _ => {
                                return Err(ConfigurationValidationError::from(
                                    "Invalid `retry_budget.max_retry_rate` — must be between 0.0 and 1.0 (or 0-100 as percentage)",
                                )
                                .with_span(entry_span(e)));
                            }
                        }
                    } else {
                        return Err(ConfigurationValidationError::from(
                            "Invalid `retry_budget.max_retry_rate` — expected a number",
                        )
                        .with_span(entry_span(e)));
                    }
                }
            }
            if rb_block.directives.contains_key("max_tokens") {
                sub.insert("max_tokens".to_string());
            }
            validate_number(rb_block, "max_tokens", 1)?;
            if rb_block.directives.contains_key("refill_rate") {
                sub.insert("refill_rate".to_string());
            }
            if let Some(entries) = rb_block.directives.get("refill_rate") {
                for e in entries {
                    if let Some(val) = e.args.first() {
                        let rate = val.as_number().map(|n| n as f64).or_else(|| val.as_float());
                        match rate {
                            Some(r) if r >= 0.0 => {}
                            _ => {
                                return Err(ConfigurationValidationError::from(
                                    "Invalid `retry_budget.refill_rate` — must be non-negative",
                                )
                                .with_span(entry_span(e)));
                            }
                        }
                    } else {
                        return Err(ConfigurationValidationError::from(
                            "Invalid `retry_budget.refill_rate` — expected a number",
                        )
                        .with_span(entry_span(e)));
                    }
                }
            }

            ferron_core::check_unused_subdirectives!(
                rb_block,
                sub,
                &mut ctx.diagnostics,
                ctx.scope.clone()
            );
        }
    }

    Ok(())
}

fn block_flag(block: &ServerConfigurationBlock, directive: &str) -> Option<bool> {
    block
        .directives
        .get(directive)
        .and_then(|entries| entries.first())
        .map(ServerConfigurationDirectiveEntry::get_flag)
}

fn value_uses_request_header_interpolation(value: &ServerConfigurationValue) -> bool {
    match value {
        ServerConfigurationValue::InterpolatedString(parts, _) => parts.iter().any(|part| {
            matches!(
                part,
                ServerConfigurationInterpolatedStringPart::Variable(variable)
                    if variable.starts_with("request.header.")
            )
        }),
        ServerConfigurationValue::String(value, _) => value.contains("{{request.header."),
        _ => false,
    }
}

fn warn_user_controlled_upstream(
    value: &ServerConfigurationValue,
    entry: &ServerConfigurationDirectiveEntry,
    ctx: &mut ConfigurationValidatorContext,
) {
    if value_uses_request_header_interpolation(value) {
        ctx.add_best_practice_violation(
            "Proxy upstream URLs interpolate user-controlled request headers; derive upstream targets from static configuration or trusted server-controlled variables to avoid SSRF",
            entry_span(entry),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;

    use ferron_core::config::{
        ServerConfigurationBlock, ServerConfigurationDirectiveEntry, ServerConfigurationValue,
    };
    use rustc_hash::FxHashMap;

    use super::{
        ConfigurationValidator, ConfigurationValidatorContext, ProxyConfigurationValidator,
    };

    #[allow(clippy::arc_with_non_send_sync)]
    fn make_validator_ctx() -> ConfigurationValidatorContext {
        ConfigurationValidatorContext {
            used_directives: HashSet::new(),
            is_global: false,
            scoped_validators: Arc::new(HashMap::new()),
            diagnostics: Vec::new(),
            scope: None,
        }
    }

    fn make_proxy_block(
        x_accel_args: Option<Vec<ServerConfigurationValue>>,
    ) -> ServerConfigurationBlock {
        let mut inner_directives = FxHashMap::default();
        if let Some(args) = x_accel_args {
            inner_directives.insert(
                "x_accel_redirect".to_string(),
                vec![ServerConfigurationDirectiveEntry {
                    args,
                    children: None,
                    span: None,
                }],
            );
        }
        let inner_block = ServerConfigurationBlock {
            directives: Arc::new(inner_directives),
            matchers: FxHashMap::default(),
            span: None,
        };
        let mut outer_directives = FxHashMap::default();
        outer_directives.insert(
            "proxy".to_string(),
            vec![ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::String(
                    "http://127.0.0.1:8080".to_string(),
                    None,
                )],
                children: Some(inner_block),
                span: None,
            }],
        );
        ServerConfigurationBlock {
            directives: Arc::new(outer_directives),
            matchers: FxHashMap::default(),
            span: None,
        }
    }

    #[test]
    fn validates_x_accel_redirect_valid_forms() {
        let validator = ProxyConfigurationValidator;

        let mut ctx = make_validator_ctx();
        assert!(validator
            .validate_block(&make_proxy_block(None), &mut ctx)
            .is_ok());
        assert!(ctx.diagnostics.is_empty());

        let mut ctx = make_validator_ctx();
        assert!(validator
            .validate_block(
                &make_proxy_block(Some(vec![ServerConfigurationValue::Boolean(false, None)])),
                &mut ctx,
            )
            .is_ok());
        assert!(ctx.diagnostics.is_empty());

        let mut ctx = make_validator_ctx();
        assert!(validator
            .validate_block(
                &make_proxy_block(Some(vec![
                    ServerConfigurationValue::String("/protected".to_string(), None),
                    ServerConfigurationValue::String("@internal".to_string(), None),
                ])),
                &mut ctx,
            )
            .is_ok());
        assert!(ctx.diagnostics.is_empty());
    }

    #[test]
    fn rejects_invalid_x_accel_redirect_prefix() {
        let validator = ProxyConfigurationValidator;
        let mut ctx = make_validator_ctx();
        let res = validator.validate_block(
            &make_proxy_block(Some(vec![ServerConfigurationValue::String(
                "not-absolute".to_string(),
                None,
            )])),
            &mut ctx,
        );
        assert!(res.is_err());
    }
}
