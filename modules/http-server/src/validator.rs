use std::collections::HashMap;

use cidr::IpCidr;
use ferron_core::config::validator::{
    entry_span, first_entry_span, validate_scoped_block, ConfigurationValidationError,
    ConfigurationValidatorContext,
};
use ferron_core::config::{
    ServerConfigurationBlock, ServerConfigurationDirectiveEntry, ServerConfigurationValue,
};
use ferron_core::{check_unused_subdirectives, validate_directive, validate_nested};

pub struct HttpConfigurationValidator;

impl ferron_core::config::validator::ConfigurationValidator for HttpConfigurationValidator {
    fn validate_block(
        &self,
        config: &ferron_core::config::ServerConfigurationBlock,
        ctx: &mut ferron_core::config::validator::ConfigurationValidatorContext,
    ) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
        let is_global = ctx.is_global;
        // Global-only directives (default port configuration)
        if is_global {
            validate_directive!(config, ctx.used_directives, default_http_port, optional args(1) => [
                ServerConfigurationValue::Number(_, _)
                    | ServerConfigurationValue::Boolean(_, _)
            ], {});

            validate_directive!(config, ctx.used_directives, default_https_port, optional args(1) => [
                ServerConfigurationValue::Number(_, _)
                    | ServerConfigurationValue::Boolean(_, _)
            ], {});

            if config
                .get_value("default_http_port")
                .and_then(ServerConfigurationValue::as_number)
                .is_some_and(|p| !(0..=65535).contains(&p))
            {
                return Err(ConfigurationValidationError::from(
                    "default_http_port must be a number between 0 and 65535",
                )
                .with_span(
                    config
                        .directives
                        .get("default_http_port")
                        .and_then(|d| d.first())
                        .and_then(|d| d.span.clone()),
                ));
            }
            if config
                .get_value("default_https_port")
                .and_then(ServerConfigurationValue::as_number)
                .is_some_and(|p| !(0..=65535).contains(&p))
            {
                return Err(ConfigurationValidationError::from(
                    "default_https_port must be a number between 0 and 65535",
                )
                .with_span(
                    config
                        .directives
                        .get("default_https_port")
                        .and_then(|d| d.first())
                        .and_then(|d| d.span.clone()),
                ));
            }

            if config
                .get_value("default_http_port")
                .and_then(ServerConfigurationValue::as_boolean)
                == Some(false)
                && config
                    .get_value("default_https_port")
                    .and_then(ServerConfigurationValue::as_boolean)
                    == Some(false)
            {
                ctx.add_best_practice_violation(
                    "`default_http_port false` and `default_https_port false` disable implicit listeners for host blocks without explicit ports",
                    config.span.clone(),
                );
            }
        }

        // TLS settings
        validate_directive!(config, ctx.used_directives, tls, optional
            args(1) => [ServerConfigurationValue::Boolean(_, _)]
            | args(2) => [
                ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _),
                ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)
            ],
            {
              validate_scoped_block(tls, ctx, "provider", "tls", Some("manual"))?;
        });

        // HTTP settings
        validate_directive!(config, ctx.used_directives, http, no_args, {
            let mut sub = std::collections::HashSet::new();

            validate_nested!(http, used(sub), protocols, args(*) => [ServerConfigurationValue::String(_, _)]);
            if let Some(protocols) = http.directives.get("protocols").and_then(|p| p.first()) {
                if let Err(e) = crate::server::resolve_http_protocols(Some(http)) {
                    return Err(
                        ferron_core::config::validator::ConfigurationValidationError::from(e)
                            .with_span(protocols.span.clone()),
                    );
                }
            }

            // OPTIONS * allowed methods
            validate_nested!(http, used(sub), options_allowed_methods, args(1) => [
                ServerConfigurationValue::String(_, _)
                    | ServerConfigurationValue::InterpolatedString(_, _)
            ]);
            // The value is sent as an `Allow` response header.
            if let Some(entry) = http
                .directives
                .get("options_allowed_methods")
                .and_then(|entries| entries.first())
            {
                if let Some((value, span)) = entry.args.first().and_then(|arg| match arg {
                    ServerConfigurationValue::String(value, span) => Some((value, span)),
                    _ => None,
                }) {
                    if http::HeaderValue::from_str(value).is_err() {
                        return Err(ferron_core::config::validator::ConfigurationValidationError::from(
                            "`options_allowed_methods` value is not a valid `Allow` header value; it must not contain control bytes or line breaks",
                        ).with_span(span.clone()));
                    }
                }
            }

            // Timeout
            validate_nested!(http, used(sub), timeout, args(1) => [
                ServerConfigurationValue::Number(_, _)
                    | ServerConfigurationValue::Boolean(false, _)
                    | ServerConfigurationValue::String(_, _)
                    | ServerConfigurationValue::InterpolatedString(_, _)
            ]);

            // URL sanitization
            if is_global {
                validate_nested!(http, used(sub), url_sanitize, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
                validate_nested!(http, used(sub), url_reject_backslash, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
            }

            // HTTP/1.x settings
            validate_nested!(http, used(sub), h1_enable_early_hints, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);

            // 103 Early Hints
            validate_nested!(http, used(sub), early_hints, optional);

            // HTTP/2 settings
            validate_nested!(http, used(sub), h2_initial_window_size, args(1) => [ServerConfigurationValue::Number(_, _)]);
            validate_nested!(http, used(sub), h2_max_frame_size, args(1) => [ServerConfigurationValue::Number(_, _)]);
            validate_nested!(http, used(sub), h2_max_concurrent_streams, args(1) => [ServerConfigurationValue::Number(_, _)]);
            validate_nested!(http, used(sub), h2_max_header_list_size, args(1) => [ServerConfigurationValue::Number(_, _)]);
            validate_nested!(http, used(sub), h2_enable_connect_protocol, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
            if let Err(e) = crate::server::validate_http_settings(Some(http)) {
                return Err(
                    ferron_core::config::validator::ConfigurationValidationError::from(e)
                        .with_span(http.span.clone()),
                );
            }

            // HTTP/3 settings
            validate_nested!(http, used(sub), h3_qpack_max_table_capacity, args(1) => [ServerConfigurationValue::Number(_, _)]);
            validate_nested!(http, used(sub), h3_qpack_blocked_streams, args(1) => [ServerConfigurationValue::Number(_, _)]);
            validate_nested!(http, used(sub), h3_max_field_section_size, args(1) => [ServerConfigurationValue::Number(_, _)]);
            validate_nested!(http, used(sub), h3_enable_connect_protocol, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);

            // W3C Trace Context
            validate_nested!(http, used(sub), trace, {
                let mut trace_sub = std::collections::HashSet::new();
                validate_nested!(trace, used(trace_sub), generate, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
                validate_nested!(trace, used(trace_sub), trust_request, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
                check_unused_subdirectives!(
                    trace,
                    trace_sub,
                    &mut ctx.diagnostics,
                    ctx.scope.clone()
                );
            });

            // Trace sampling
            validate_nested!(http, used(sub), trace_sampling, {
                if let Some(entries) = http.directives.get("trace_sampling") {
                    for entry in entries {
                        ferron_observability::sampler::validate_trace_sampling_directive(
                            entry, ctx,
                        )?;
                    }
                }
            });

            // PROXY protocol. The PROXY header is parsed before the request, so
            // this setting only applies from the global `http` block or from the
            // host block without a hostname.
            validate_nested!(http, used(sub), protocol_proxy, optional args(1) => [
                ServerConfigurationValue::Boolean(_, _)
            ] | args(0) => [
                ServerConfigurationValue::Boolean(_, _)
            ]);
            if first_flag(http, "protocol_proxy") == Some(true) {
                ctx.add_best_practice_violation(
                    "`protocol_proxy` trusts client-provided PROXY protocol addresses; enable it only on listeners reachable exclusively by trusted load balancers",
                    first_entry_span(http, "protocol_proxy"),
                );
            }

            add_http_block_best_practice_diagnostics(http, ctx);
            check_unused_subdirectives!(http, sub, &mut ctx.diagnostics, ctx.scope.clone());
        });

        // Webroot
        validate_directive!(config, ctx.used_directives, root, args(1) => [
            ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)
        ], {});
        validate_directive!(config, ctx.used_directives, disable_symlinks, optional args(1) => [
            ServerConfigurationValue::Boolean(_, _) | ServerConfigurationValue::String(_, _)
        ] | args(0) => [
            ServerConfigurationValue::Boolean(_, _)
        ], {});

        // Server administrator's email address
        validate_directive!(config, ctx.used_directives, admin_email, args(1) => [
            ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)
        ], {});

        // Index file names
        validate_directive!(config, ctx.used_directives, index, optional args(?), {});

        // Trailing slash redirect for directories
        validate_directive!(config, ctx.used_directives, trailing_slash_redirect, optional args(1) => [
            ServerConfigurationValue::Boolean(_, _)
        ], {});

        // HTTPS redirect toggle
        validate_directive!(config, ctx.used_directives, https_redirect, optional args(1) => [
            ServerConfigurationValue::Boolean(_, _)
        ], {});

        // Client IP from forwarded header
        if let Some(entries) = config.directives.get("client_ip_from_header") {
            ctx.used_directives
                .insert("client_ip_from_header".to_string());
            for entry in entries {
                if entry.args.len() != 1 {
                    return Err(ConfigurationValidationError::from(format!(
                        "Invalid directive 'client_ip_from_header': expected 1 argument, got {}",
                        entry.args.len()
                    ))
                    .with_span(entry_span(entry)));
                }
                if !matches!(
                    entry.args.first(),
                    Some(ServerConfigurationValue::String(_, _))
                        | Some(ServerConfigurationValue::InterpolatedString(_, _))
                ) {
                    return Err(ConfigurationValidationError::from(
                        "Invalid directive 'client_ip_from_header': argument type mismatch",
                    )
                    .with_span(entry_span(entry)));
                }

                if let Some(children) = &entry.children {
                    for directive_name in children.directives.keys() {
                        if directive_name != "trusted_proxy" {
                            return Err(ConfigurationValidationError::from(format!(
                                "Invalid directive 'client_ip_from_header': unknown nested directive '{directive_name}'"
                            ))
                            .with_span(entry_span(entry)));
                        }
                    }

                    if let Some(trusted_proxy_entries) = children.directives.get("trusted_proxy") {
                        ctx.used_directives.insert("trusted_proxy".to_string());
                        let mut has_trusted_proxy = false;
                        for trusted_proxy_entry in trusted_proxy_entries {
                            if trusted_proxy_entry.args.is_empty() {
                                return Err(ConfigurationValidationError::from(
                                    "Invalid directive 'trusted_proxy': expected at least one IP or CIDR",
                                )
                                .with_span(entry_span(trusted_proxy_entry)));
                            }

                            for arg in &trusted_proxy_entry.args {
                                if !matches!(
                                    arg,
                                    ServerConfigurationValue::String(_, _)
                                        | ServerConfigurationValue::InterpolatedString(_, _)
                                ) {
                                    return Err(ConfigurationValidationError::from(
                                        "Invalid directive 'trusted_proxy': argument type mismatch",
                                    )
                                    .with_span(entry_span(trusted_proxy_entry)));
                                }

                                let expanded = match arg.as_string_with_interpolations(&HashMap::<
                                    String,
                                    String,
                                >::new(
                                )) {
                                    Some(value) => value,
                                    None => {
                                        return Err(ConfigurationValidationError::from(
                                            "Invalid directive 'trusted_proxy': argument type mismatch",
                                        )
                                        .with_span(entry_span(trusted_proxy_entry)));
                                    }
                                };
                                if expanded.parse::<IpCidr>().is_err() {
                                    return Err(ConfigurationValidationError::from(format!(
                                        "Invalid directive 'trusted_proxy': '{expanded}' is not a valid IP or CIDR"
                                    ))
                                    .with_span(entry_span(trusted_proxy_entry)));
                                }
                                has_trusted_proxy = true;
                                if expanded == "0.0.0.0/0" || expanded == "::/0" {
                                    ctx.add_best_practice_violation(
                                        "`trusted_proxy` trusts every source address; restrict forwarded client IP headers to reverse proxies you control",
                                        trusted_proxy_entry.span.clone(),
                                    );
                                }
                            }
                        }
                        if !has_trusted_proxy {
                            ctx.add_best_practice_violation(
                                "`client_ip_from_header` has no trusted proxy ranges, so forwarded client IP headers will be ignored",
                                entry.span.clone(),
                            );
                        }
                    } else {
                        ctx.add_best_practice_violation(
                            "`client_ip_from_header` should include `trusted_proxy` ranges for the reverse proxies allowed to supply client IP headers",
                            entry.span.clone(),
                        );
                    }
                } else {
                    ctx.add_best_practice_violation(
                        "`client_ip_from_header` should include a nested `trusted_proxy` block so untrusted clients cannot spoof forwarded client IP headers",
                        entry.span.clone(),
                    );
                }
            }
        }

        // Conditional directives
        if config.has_directive("if") {
            ctx.used_directives.insert("if".to_string());
            for if_block in config.directives.get("if").iter().flat_map(|v| v.iter()) {
                if if_block.children.is_none() {
                    return Err(ConfigurationValidationError::from(
                        "`if` directive must have a block",
                    )
                    .with_span(entry_span(if_block)));
                }
                if let Some(matcher) = if_block.get_value().and_then(|v| v.as_str()) {
                    if !config.matchers.contains_key(matcher) {
                        return Err(ConfigurationValidationError::from(format!(
                            "Undefined matcher '{matcher}' for `if` block"
                        ))
                        .with_span(entry_span(if_block)));
                    }
                }
            }
        }
        if config.has_directive("if_not") {
            ctx.used_directives.insert("if_not".to_string());
            for if_not_block in config
                .directives
                .get("if_not")
                .iter()
                .flat_map(|v| v.iter())
            {
                if if_not_block.children.is_none() {
                    return Err(ConfigurationValidationError::from(
                        "`if_not` directive must have a block",
                    )
                    .with_span(entry_span(if_not_block)));
                }
                if let Some(matcher) = if_not_block.get_value().and_then(|v| v.as_str()) {
                    if !config.matchers.contains_key(matcher) {
                        return Err(ConfigurationValidationError::from(format!(
                            "Undefined matcher '{matcher}' for `if_not` block"
                        ))
                        .with_span(entry_span(if_not_block)));
                    }
                }
            }
        }
        if config.has_directive("location") {
            ctx.used_directives.insert("location".to_string());
            for location_block in config
                .directives
                .get("location")
                .iter()
                .flat_map(|v| v.iter())
            {
                if location_block.children.is_none() {
                    return Err(ConfigurationValidationError::from(
                        "`location` directive must have a block",
                    )
                    .with_span(entry_span(location_block)));
                }
            }
        }
        if config.has_directive("handle_error") {
            ctx.used_directives.insert("handle_error".to_string());
            for handle_error_block in config
                .directives
                .get("handle_error")
                .iter()
                .flat_map(|v| v.iter())
            {
                if handle_error_block.children.is_none() {
                    return Err(ConfigurationValidationError::from(
                        "`handle_error` directive must have a block",
                    )
                    .with_span(entry_span(handle_error_block)));
                }
            }
        }
        if config.has_directive("accel_redirect") {
            ctx.used_directives.insert("accel_redirect".to_string());
            if is_global {
                return Err(ConfigurationValidationError::from(
                    "`accel_redirect` directive is not allowed in the global block; place it inside a host or location block",
                )
                .with_span(first_entry_span(config, "accel_redirect")));
            }
            for accel_block in config
                .directives
                .get("accel_redirect")
                .iter()
                .flat_map(|v| v.iter())
            {
                if accel_block.args.len() != 1 {
                    return Err(ConfigurationValidationError::from(format!(
                        "Invalid directive 'accel_redirect': expected 1 argument, got {}",
                        accel_block.args.len()
                    ))
                    .with_span(entry_span(accel_block)));
                }
                let Some(target) = accel_block.args.first().and_then(|v| match v {
                    ServerConfigurationValue::String(s, _) => Some(s.as_str()),
                    _ => None,
                }) else {
                    return Err(ConfigurationValidationError::from(
                        "Invalid directive 'accel_redirect': target must be a plain string starting with '/' or '@'",
                    )
                    .with_span(entry_span(accel_block)));
                };
                if let Err(msg) =
                    ferron_http::accel_redirect::validate_accel_redirect_target(target)
                {
                    return Err(ConfigurationValidationError::from(format!(
                        "Invalid directive 'accel_redirect': {msg}"
                    ))
                    .with_span(entry_span(accel_block)));
                }
                if accel_block.children.is_none() {
                    return Err(ConfigurationValidationError::from(
                        "`accel_redirect` directive must have a block",
                    )
                    .with_span(entry_span(accel_block)));
                }
            }
        }

        // HTTP-only deployment check (per-host only)
        if !is_global {
            add_http_only_best_practice_diagnostics(config, ctx);
            add_location_best_practice_diagnostics(config, ctx);
            add_accel_redirect_best_practice_diagnostics(config, ctx);
        }

        Ok(())
    }
}

fn first_flag(block: &ServerConfigurationBlock, directive: &str) -> Option<bool> {
    block
        .directives
        .get(directive)
        .and_then(|entries| entries.first())
        .map(ServerConfigurationDirectiveEntry::get_flag)
}

fn add_http_block_best_practice_diagnostics(
    http: &ServerConfigurationBlock,
    ctx: &mut ConfigurationValidatorContext,
) {
    if first_flag(http, "url_sanitize") == Some(false) {
        ctx.add_best_practice_violation(
            "`url_sanitize false` disables request path traversal normalization before routing; keep URL sanitization enabled unless a specific backend requires raw paths",
            first_entry_span(http, "url_sanitize"),
        );
    }

    if first_flag(http, "url_reject_backslash") == Some(false) {
        ctx.add_best_practice_violation(
            "`url_reject_backslash false` permits backslashes in request paths; keep rejection enabled to avoid backend path interpretation issues",
            first_entry_span(http, "url_reject_backslash"),
        );
    }

    if first_flag(http, "timeout") == Some(false) {
        ctx.add_best_practice_violation(
            "`timeout false` disables request pipeline timeouts; configure a bounded timeout to reduce slow request resource exhaustion",
            first_entry_span(http, "timeout"),
        );
    }

    if let Some(entries) = http.directives.get("options_allowed_methods") {
        for entry in entries {
            if let Some(methods) = entry
                .args
                .first()
                .and_then(|value| value.as_string_with_interpolations(&HashMap::new()))
            {
                let has_sensitive_method = methods.split(',').map(str::trim).any(|method| {
                    method.eq_ignore_ascii_case("TRACE") || method.eq_ignore_ascii_case("CONNECT")
                });
                if has_sensitive_method {
                    ctx.add_best_practice_violation(
                        "`options_allowed_methods` advertises TRACE or CONNECT; avoid exposing methods you do not intentionally support",
                        entry_span(entry),
                    );
                }
            }
        }
    }
}

fn add_location_best_practice_diagnostics(
    http: &ServerConfigurationBlock,
    ctx: &mut ConfigurationValidatorContext,
) {
    // Detect "location" block duplicates
    let mut unique_pathnames = std::collections::HashSet::new();

    for entry in http.directives.get("location").unwrap_or(&vec![]) {
        if let Some(pathname) = entry.args.first().and_then(|value| value.as_str()) {
            if unique_pathnames.contains(pathname) {
                // Duplicate pathname!
                ctx.add_best_practice_violation(
                    format!("`location` block with duplicate pathname: {pathname}"),
                    entry_span(entry),
                );
            } else {
                unique_pathnames.insert(pathname.to_string());
            }
        }
    }
}

fn add_accel_redirect_best_practice_diagnostics(
    http: &ServerConfigurationBlock,
    ctx: &mut ConfigurationValidatorContext,
) {
    let mut unique_targets = std::collections::HashSet::new();

    for entry in http.directives.get("accel_redirect").unwrap_or(&vec![]) {
        if let Some(target) = entry.args.first().and_then(|value| value.as_str()) {
            if !unique_targets.insert(target.to_string()) {
                ctx.add_best_practice_violation(
                    format!("`accel_redirect` block with duplicate target: {target}"),
                    entry_span(entry),
                );
            }
        }
    }
}

/// Emit a best-practice violation when a non-localhost host block has no TLS
/// configuration, reminding the operator to ensure TLS termination happens
/// somewhere in the request path.
fn add_http_only_best_practice_diagnostics(
    config: &ServerConfigurationBlock,
    ctx: &mut ConfigurationValidatorContext,
) {
    if config.directives.contains_key("tls") {
        return;
    }

    if let Some(scope) = &ctx.scope {
        if let Some(hostname) = extract_hostname_from_scope(scope) {
            if !is_localhost_hostname(&hostname) {
                ctx.add_best_practice_violation(
                    "HTTP-only deployment detected. Ensure TLS termination is performed by an upstream proxy or load balancer.",
                    config.span.clone(),
                );
            }
        }
    }
}

/// Extract hostname from a scope string like "http port 80 host example.com".
fn extract_hostname_from_scope(scope: &str) -> Option<String> {
    let rest = scope.strip_prefix("http ")?;
    let after_port = rest.split_whitespace().nth(1)?;
    let hostname = after_port.strip_prefix("host ")?;
    Some(hostname.split_whitespace().next()?.to_string())
}

/// Check if a hostname refers to a loopback or otherwise local address.
fn is_localhost_hostname(hostname: &str) -> bool {
    let lower = hostname.to_ascii_lowercase();
    lower == "localhost"
        || lower == "127.0.0.1"
        || lower == "::1"
        || lower == "[::1]"
        || lower.starts_with("127.")
        || lower.ends_with(".localhost")
}
