use rustc_hash::FxHashMap;
use std::sync::Arc;

use ferron_core::config::layer::LayeredConfiguration;
use ferron_core::config::{
    ServerConfigurationDirectiveEntry, ServerConfigurationMatcherExpr,
    ServerConfigurationMatcherOperand, ServerConfigurationMatcherOperator,
    ServerConfigurationValue,
};
use ferron_http::{HttpContext, HttpRequest};
use ferron_observability::CompositeEventSink;
use http_body_util::{BodyExt, Empty};

use super::super::prepare::{
    PreparedConfiguration, PreparedHostConfigurationAccelRedirect, PreparedHostConfigurationBlock,
    PreparedHostConfigurationErrorConfig, PreparedHostConfigurationMatch,
    PreparedHostConfigurationMatcher,
};
use super::resolver::*;
use crate::config::prepare::HostConfigs;

fn make_test_context(req: HttpRequest, hostname: &str) -> HttpContext {
    let mut ctx = HttpContext::default();
    ctx.req = Some(req);
    ctx.events = CompositeEventSink::new(Vec::new());
    ctx.configuration = LayeredConfiguration::default();
    ctx.hostname = Some(hostname.to_string());
    ctx.encrypted = false;
    ctx.local_address = Some("127.0.0.1:80".parse().unwrap());
    ctx.remote_address = Some("127.0.0.1:12345".parse().unwrap());
    ctx
}

fn empty_request() -> HttpRequest {
    http::Request::new(Empty::new().map_err(|e| match e {}).boxed_unsync())
}

fn string_block(name: &str, value: &str) -> PreparedHostConfigurationBlock {
    let mut directives = FxHashMap::default();
    directives.insert(
        name.to_string(),
        vec![ServerConfigurationDirectiveEntry {
            args: vec![ServerConfigurationValue::String(value.to_string(), None)],
            children: None,
            span: None,
        }],
    );

    PreparedHostConfigurationBlock {
        directives: Arc::new(directives),
        matches: Vec::new(),
        error_config: Vec::new(),
        accel_redirects: Vec::new(),
    }
}

fn read_string(config: &LayeredConfiguration, name: &str) -> Option<String> {
    config
        .get_value(name, true)
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

#[test]
fn layers_generic_ip_and_exact_host_blocks_by_specificity() {
    let mut generic_hosts = HostConfigs::new();
    generic_hosts.insert(None, Arc::new(string_block("generic_default", "yes")));
    generic_hosts.insert(
        Some("example.com".to_string()),
        Arc::new(string_block("generic_host", "yes")),
    );

    let mut scoped_hosts = HostConfigs::new();
    scoped_hosts.insert(None, Arc::new(string_block("ip_default", "yes")));
    scoped_hosts.insert(
        Some("example.com".to_string()),
        Arc::new(string_block("ip_host", "yes")),
    );

    let mut prepared = PreparedConfiguration::new();
    prepared.insert(None, generic_hosts);
    prepared.insert(Some("127.0.0.1".parse().unwrap()), scoped_hosts);

    let resolver = ThreeStageResolver::from_prepared(prepared);
    let result = resolver
        .resolve(
            Some("127.0.0.1".parse().unwrap()),
            "example.com",
            "/",
            &make_test_context(empty_request(), "example.com"),
        )
        .expect("request should resolve");

    assert_eq!(
        read_string(&result.configuration, "generic_default").as_deref(),
        Some("yes")
    );
    assert_eq!(
        read_string(&result.configuration, "ip_default").as_deref(),
        Some("yes")
    );
    assert_eq!(
        read_string(&result.configuration, "generic_host").as_deref(),
        Some("yes")
    );
    assert_eq!(
        read_string(&result.configuration, "ip_host").as_deref(),
        Some("yes")
    );
    assert_eq!(
        result.location_path.hostname_segments,
        vec!["example".to_string(), "com".to_string()]
    );
}

#[test]
fn resolves_wildcard_hosts_using_lookup_tree_keys() {
    let mut hosts = HostConfigs::new();
    hosts.insert(
        Some("*.example.com".to_string()),
        Arc::new(string_block("host", "wildcard")),
    );
    hosts.insert(None, Arc::new(string_block("host", "default")));

    let mut prepared = PreparedConfiguration::new();
    prepared.insert(Some("127.0.0.1".parse().unwrap()), hosts);

    let resolver = ThreeStageResolver::from_prepared(prepared);
    let wildcard = resolver
        .resolve(
            Some("127.0.0.1".parse().unwrap()),
            "deep.api.example.com",
            "/",
            &make_test_context(empty_request(), "deep.api.example.com"),
        )
        .expect("wildcard host should resolve");

    assert_eq!(
        read_string(&wildcard.configuration, "host").as_deref(),
        Some("wildcard")
    );
    assert_eq!(
        wildcard.location_path.hostname_segments,
        vec!["*".to_string(), "example".to_string(), "com".to_string()]
    );
}

#[test]
fn layers_multiple_matching_locations_additively() {
    let host = PreparedHostConfigurationBlock {
        directives: Arc::new(FxHashMap::default()),
        matches: vec![
            PreparedHostConfigurationMatch {
                matcher: PreparedHostConfigurationMatcher::Location("/".to_string()),
                config: Arc::new(string_block("root_location", "yes")),
            },
            PreparedHostConfigurationMatch {
                matcher: PreparedHostConfigurationMatcher::Location("/api".to_string()),
                config: Arc::new(string_block("api_location", "yes")),
            },
        ],
        error_config: Vec::new(),
        accel_redirects: Vec::new(),
    };

    let mut hosts = HostConfigs::new();
    hosts.insert(Some("example.com".to_string()), Arc::new(host));

    let mut prepared = PreparedConfiguration::new();
    prepared.insert(Some("127.0.0.1".parse().unwrap()), hosts);

    let resolver = ThreeStageResolver::from_prepared(prepared);
    let result = resolver
        .resolve(
            Some("127.0.0.1".parse().unwrap()),
            "example.com",
            "/api/users",
            &make_test_context(empty_request(), "example.com"),
        )
        .expect("request should resolve");

    assert_eq!(
        read_string(&result.configuration, "root_location").as_deref(),
        Some("yes")
    );
    assert_eq!(
        read_string(&result.configuration, "api_location").as_deref(),
        Some("yes")
    );
    assert_eq!(result.location_path.path_segments, vec!["api".to_string()]);
}

#[test]
fn layers_multiple_matching_conditionals_additively() {
    let expr_get = ServerConfigurationMatcherExpr {
        left: ServerConfigurationMatcherOperand::Identifier("request.method".to_string()),
        right: ServerConfigurationMatcherOperand::String("GET".to_string()),
        op: ServerConfigurationMatcherOperator::Eq,
    };
    let expr_root = ServerConfigurationMatcherExpr {
        left: ServerConfigurationMatcherOperand::Identifier("request.uri.path".to_string()),
        right: ServerConfigurationMatcherOperand::String("/".to_string()),
        op: ServerConfigurationMatcherOperator::Eq,
    };

    let block = PreparedHostConfigurationBlock {
        directives: Arc::new(FxHashMap::default()),
        matches: vec![
            PreparedHostConfigurationMatch {
                matcher: PreparedHostConfigurationMatcher::IfConditional(vec![expr_get]),
                config: Arc::new(string_block("if_get", "yes")),
            },
            PreparedHostConfigurationMatch {
                matcher: PreparedHostConfigurationMatcher::IfConditional(vec![expr_root]),
                config: Arc::new(string_block("if_root", "yes")),
            },
        ],
        error_config: Vec::new(),
        accel_redirects: Vec::new(),
    };

    let mut hosts = HostConfigs::new();
    hosts.insert(Some("example.com".to_string()), Arc::new(block));

    let mut prepared = PreparedConfiguration::new();
    prepared.insert(Some("127.0.0.1".parse().unwrap()), hosts);

    let resolver = ThreeStageResolver::from_prepared(prepared);
    let result = resolver
        .resolve(
            Some("127.0.0.1".parse().unwrap()),
            "example.com",
            "/",
            &make_test_context(empty_request(), "example.com"),
        )
        .expect("request should resolve");

    assert_eq!(
        read_string(&result.configuration, "if_get").as_deref(),
        Some("yes")
    );
    assert_eq!(
        read_string(&result.configuration, "if_root").as_deref(),
        Some("yes")
    );
    assert_eq!(result.location_path.conditionals.len(), 2);
}

#[test]
fn resolves_nested_location_inside_a_conditional_scope() {
    let expr_post = ServerConfigurationMatcherExpr {
        left: ServerConfigurationMatcherOperand::Identifier("request.method".to_string()),
        right: ServerConfigurationMatcherOperand::String("POST".to_string()),
        op: ServerConfigurationMatcherOperator::Eq,
    };

    let conditional_block = PreparedHostConfigurationBlock {
        directives: Arc::new(FxHashMap::default()),
        matches: vec![PreparedHostConfigurationMatch {
            matcher: PreparedHostConfigurationMatcher::Location("/admin".to_string()),
            config: Arc::new(string_block("nested", "hit")),
        }],
        error_config: Vec::new(),
        accel_redirects: Vec::new(),
    };

    let host = PreparedHostConfigurationBlock {
        directives: Arc::new(FxHashMap::default()),
        matches: vec![PreparedHostConfigurationMatch {
            matcher: PreparedHostConfigurationMatcher::IfConditional(vec![expr_post]),
            config: Arc::new(conditional_block),
        }],
        error_config: Vec::new(),
        accel_redirects: Vec::new(),
    };

    let mut hosts = HostConfigs::new();
    hosts.insert(Some("example.com".to_string()), Arc::new(host));

    let mut prepared = PreparedConfiguration::new();
    prepared.insert(Some("127.0.0.1".parse().unwrap()), hosts);

    let resolver = ThreeStageResolver::from_prepared(prepared);
    let mut request = http::Request::new(Empty::new().map_err(|e| match e {}).boxed_unsync());
    *request.method_mut() = http::Method::POST;

    let result = resolver
        .resolve(
            Some("127.0.0.1".parse().unwrap()),
            "example.com",
            "/admin/panel",
            &make_test_context(request, "example.com"),
        )
        .expect("request should resolve");

    assert_eq!(
        read_string(&result.configuration, "nested").as_deref(),
        Some("hit")
    );
    assert_eq!(
        result.location_path.path_segments,
        vec!["admin".to_string()]
    );
    assert_eq!(result.location_path.conditionals.len(), 1);
}

#[test]
fn layers_error_handlers_from_matching_scopes() {
    let api_location = PreparedHostConfigurationBlock {
        directives: Arc::new(FxHashMap::default()),
        matches: Vec::new(),
        error_config: vec![PreparedHostConfigurationErrorConfig {
            error_code: Some(404),
            config: string_block("api_error", "yes"),
        }],
        accel_redirects: Vec::new(),
    };

    let host = PreparedHostConfigurationBlock {
        directives: Arc::new(FxHashMap::default()),
        matches: vec![PreparedHostConfigurationMatch {
            matcher: PreparedHostConfigurationMatcher::Location("/api".to_string()),
            config: Arc::new(api_location),
        }],
        error_config: vec![PreparedHostConfigurationErrorConfig {
            error_code: None,
            config: string_block("host_error", "yes"),
        }],
        accel_redirects: Vec::new(),
    };

    let mut hosts = HostConfigs::new();
    hosts.insert(Some("example.com".to_string()), Arc::new(host));

    let mut prepared = PreparedConfiguration::new();
    prepared.insert(Some("127.0.0.1".parse().unwrap()), hosts);

    let resolver = ThreeStageResolver::from_prepared(prepared);
    let result = resolver
        .resolve_error_scoped(
            Some("127.0.0.1".parse().unwrap()),
            "example.com",
            "/api/users",
            404,
            &make_test_context(empty_request(), "example.com"),
        )
        .expect("error resolution should succeed");

    assert_eq!(
        read_string(&result.configuration, "host_error").as_deref(),
        Some("yes")
    );
    assert_eq!(
        read_string(&result.configuration, "api_error").as_deref(),
        Some("yes")
    );
    assert_eq!(result.location_path.error_key, Some(404));
}

#[test]
fn wildcard_host_directives_do_not_leak_into_named_host() {
    // Reproduces the `* { proxy ... }` + `example.com { root ... }` case:
    // a host-isolated lookup (`inherit = false`) must not see the wildcard
    // `proxy`, while a full lookup (`inherit = true`) still does.
    let mut hosts = HostConfigs::new();
    hosts.insert(
        None,
        Arc::new(string_block("proxy", "http://127.0.0.1:3000/")),
    );
    hosts.insert(
        Some("example.com".to_string()),
        Arc::new(string_block("root", "wwwroot")),
    );

    let mut prepared = PreparedConfiguration::new();
    prepared.insert(Some("127.0.0.1".parse().unwrap()), hosts);

    let resolver = ThreeStageResolver::from_prepared(prepared);
    let result = resolver
        .resolve(
            Some("127.0.0.1".parse().unwrap()),
            "example.com",
            "/",
            &make_test_context(empty_request(), "example.com"),
        )
        .expect("request should resolve");

    assert!(
        result.configuration.get_entries("proxy", false).is_empty(),
        "wildcard proxy must not leak into the named host"
    );
    assert!(!result.configuration.get_entries("proxy", true).is_empty());
    assert!(!result.configuration.get_entries("root", false).is_empty());
}

fn string_directives(
    pairs: &[(&str, &str)],
) -> FxHashMap<String, Vec<ServerConfigurationDirectiveEntry>> {
    let mut directives = FxHashMap::default();
    for (k, v) in pairs {
        directives.insert(
            (*k).to_string(),
            vec![ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::String((*v).to_string(), None)],
                children: None,
                span: None,
            }],
        );
    }
    directives
}

#[test]
fn accel_redirect_is_isolated_from_public_resolve_and_host_handlers() {
    let global = ferron_core::config::ServerConfigurationBlock {
        directives: Arc::new(string_directives(&[("global_default", "yes")])),
        matchers: FxHashMap::default(),
        span: None,
    };

    let host = PreparedHostConfigurationBlock {
        directives: Arc::new(string_directives(&[
            ("proxy", "http://127.0.0.1:8000"),
            ("rewrite", "^/(.*)"),
        ])),
        matches: Vec::new(),
        error_config: Vec::new(),
        accel_redirects: vec![
            PreparedHostConfigurationAccelRedirect {
                target: "/protected".to_string(),
                config: string_block("root", "/srv/protected"),
            },
            PreparedHostConfigurationAccelRedirect {
                target: "/protected/deep".to_string(),
                config: string_block("root", "/srv/deep"),
            },
        ],
    };

    let mut hosts = HostConfigs::new();
    hosts.insert(Some("example.com".to_string()), Arc::new(host));
    let mut prepared = PreparedConfiguration::new();
    prepared.insert(Some("127.0.0.1".parse().unwrap()), hosts);

    let resolver = ThreeStageResolver::from_prepared_with_global(prepared, Arc::new(global));
    let ctx = make_test_context(empty_request(), "example.com");

    // External resolve never matches accel_redirect directives directly.
    let public = resolver
        .resolve(
            Some("127.0.0.1".parse().unwrap()),
            "example.com",
            "/protected/file.pdf",
            &ctx,
        )
        .expect("host should resolve");
    assert!(public.has_accel_redirect_targets);
    assert!(public.configuration.get_value("root", false).is_none());
    assert!(public.configuration.get_value("proxy", false).is_some());

    // Longest prefix wins, strips matched segments, inherits global defaults,
    // and does NOT inherit host proxy/rewrite.
    let deep = resolver
        .resolve_accel_redirect_path(
            &public.accel_redirect_scopes,
            "/protected/deep/file.pdf",
            &ctx,
        )
        .expect("deep target should resolve");
    assert_eq!(
        deep.configuration
            .get_value("root", false)
            .and_then(|v| v.as_str()),
        Some("/srv/deep")
    );
    assert_eq!(
        deep.configuration
            .get_entries("global_default", false)
            .len(),
        1,
        "global default must appear exactly once when inherit=false"
    );
    assert!(deep.configuration.get_value("proxy", true).is_none());
    assert!(deep.configuration.get_value("rewrite", true).is_none());
    assert_eq!(
        deep.location_path.path_segments,
        vec!["protected".to_string(), "deep".to_string()]
    );

    // Non-matching prefix fails closed.
    assert!(resolver
        .resolve_accel_redirect_path(&public.accel_redirect_scopes, "/protected-other/x", &ctx)
        .is_none());
}

#[test]
fn accel_redirect_scopes_isolate_sibling_locations_and_wildcard_hosts() {
    let wildcard = PreparedHostConfigurationBlock {
        directives: Arc::new(FxHashMap::default()),
        matches: Vec::new(),
        error_config: Vec::new(),
        accel_redirects: vec![PreparedHostConfigurationAccelRedirect {
            target: "/wildcard-secret".to_string(),
            config: string_block("root", "/srv/wildcard"),
        }],
    };

    let app_a = PreparedHostConfigurationBlock {
        directives: Arc::new(FxHashMap::default()),
        matches: Vec::new(),
        error_config: Vec::new(),
        accel_redirects: vec![PreparedHostConfigurationAccelRedirect {
            target: "/protected".to_string(),
            config: string_block("root", "/srv/app-a"),
        }],
    };

    let app_b = string_block("proxy", "http://127.0.0.1:8002");

    let named = PreparedHostConfigurationBlock {
        directives: Arc::new(FxHashMap::default()),
        matches: vec![
            PreparedHostConfigurationMatch {
                matcher: PreparedHostConfigurationMatcher::Location("/app-a".to_string()),
                config: Arc::new(app_a),
            },
            PreparedHostConfigurationMatch {
                matcher: PreparedHostConfigurationMatcher::Location("/app-b".to_string()),
                config: Arc::new(app_b),
            },
        ],
        error_config: Vec::new(),
        accel_redirects: vec![PreparedHostConfigurationAccelRedirect {
            target: "/protected".to_string(),
            config: string_block("root", "/srv/host"),
        }],
    };

    let mut hosts = HostConfigs::new();
    hosts.insert(None, Arc::new(wildcard));
    hosts.insert(Some("example.com".to_string()), Arc::new(named));
    let mut prepared = PreparedConfiguration::new();
    prepared.insert(Some("127.0.0.1".parse().unwrap()), hosts);

    let resolver = ThreeStageResolver::from_prepared(prepared);
    let ctx = make_test_context(empty_request(), "example.com");

    let res_a = resolver
        .resolve(
            Some("127.0.0.1".parse().unwrap()),
            "example.com",
            "/app-a/dl",
            &ctx,
        )
        .unwrap();
    let res_b = resolver
        .resolve(
            Some("127.0.0.1".parse().unwrap()),
            "example.com",
            "/app-b/dl",
            &ctx,
        )
        .unwrap();

    // Location target overrides host target for /app-a.
    let target_a = resolver
        .resolve_accel_redirect_path(&res_a.accel_redirect_scopes, "/protected/f", &ctx)
        .unwrap();
    assert_eq!(
        target_a
            .configuration
            .get_value("root", false)
            .and_then(|v| v.as_str()),
        Some("/srv/app-a")
    );

    // /app-b sees host target, NOT /app-a's target.
    let target_b = resolver
        .resolve_accel_redirect_path(&res_b.accel_redirect_scopes, "/protected/f", &ctx)
        .unwrap();
    assert_eq!(
        target_b
            .configuration
            .get_value("root", false)
            .and_then(|v| v.as_str()),
        Some("/srv/host")
    );

    // Named host does not inherit wildcard host's accel_redirect targets.
    assert!(resolver
        .resolve_accel_redirect_path(&res_a.accel_redirect_scopes, "/wildcard-secret/f", &ctx)
        .is_none());
}

#[test]
fn accel_redirect_named_target_and_nested_if() {
    let expr_head = ServerConfigurationMatcherExpr {
        left: ServerConfigurationMatcherOperand::Identifier("request.method".to_string()),
        right: ServerConfigurationMatcherOperand::String("HEAD".to_string()),
        op: ServerConfigurationMatcherOperator::Eq,
    };

    let named_target = PreparedHostConfigurationBlock {
        directives: Arc::new(string_directives(&[("root", "/srv/fallback")])),
        matches: vec![PreparedHostConfigurationMatch {
            matcher: PreparedHostConfigurationMatcher::IfConditional(vec![expr_head]),
            config: Arc::new(string_block("matched_if", "yes")),
        }],
        error_config: Vec::new(),
        accel_redirects: Vec::new(),
    };

    let host = PreparedHostConfigurationBlock {
        directives: Arc::new(string_directives(&[("proxy", "http://127.0.0.1:8000")])),
        matches: Vec::new(),
        error_config: Vec::new(),
        accel_redirects: vec![PreparedHostConfigurationAccelRedirect {
            target: "@fallback".to_string(),
            config: named_target,
        }],
    };

    let mut hosts = HostConfigs::new();
    hosts.insert(Some("example.com".to_string()), Arc::new(host));
    let mut prepared = PreparedConfiguration::new();
    prepared.insert(Some("127.0.0.1".parse().unwrap()), hosts);

    let resolver = ThreeStageResolver::from_prepared(prepared);
    let mut req = empty_request();
    *req.method_mut() = http::Method::HEAD;
    let ctx = make_test_context(req, "example.com");

    let public = resolver
        .resolve(
            Some("127.0.0.1".parse().unwrap()),
            "example.com",
            "/orig/path",
            &ctx,
        )
        .unwrap();
    let target = resolver
        .resolve_accel_redirect_named(
            &public.accel_redirect_scopes,
            "@fallback",
            "/orig/path",
            &ctx,
        )
        .unwrap();
    assert_eq!(
        target
            .configuration
            .get_value("root", false)
            .and_then(|v| v.as_str()),
        Some("/srv/fallback")
    );
    assert_eq!(
        read_string(&target.configuration, "matched_if").as_deref(),
        Some("yes")
    );
    assert!(target.location_path.path_segments.is_empty());
}
