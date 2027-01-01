//! Shared helpers for `X-Accel-Redirect` internal redirection.
//!
//! Trusted upstream modules inspect response headers with
//! [`extract_accel_redirect`] according to their [`AccelRedirectPolicy`] and
//! emit [`HttpResponse::InternalRedirect`](crate::HttpResponse::InternalRedirect)
//! when explicit `accel_redirect` target blocks are in scope. The HTTP server
//! pipeline then validates, canonicalizes, allowlist-checks, and resolves the
//! target against the non-public `accel_redirect` table.

use std::collections::HashSet;

use bytes::Bytes;
use ferron_core::config::validator::{entry_span, ConfigurationValidationError};
use ferron_core::config::{ServerConfigurationBlock, ServerConfigurationValue};
use http::header::{self, HeaderMap, HeaderName};
use http::{Response, StatusCode};
use http_body_util::combinators::UnsyncBoxBody;

/// Header emitted by trusted upstreams to trigger an internal redirect.
pub const X_ACCEL_REDIRECT_HEADER: HeaderName = HeaderName::from_static("x-accel-redirect");

/// `X-Accel-Buffering` response header preserved across internal redirects.
const X_ACCEL_BUFFERING_HEADER: HeaderName = HeaderName::from_static("x-accel-buffering");

/// Single-value upstream headers preserved across `X-Accel-Redirect` hops
/// and applied on successful (`2xx`) or `304 Not Modified` target responses.
#[inline]
fn preserved_metadata_headers() -> [HeaderName; 3] {
    [
        header::CACHE_CONTROL,
        header::EXPIRES,
        X_ACCEL_BUFFERING_HEADER,
    ]
}

/// Single-value representation headers preserved across `X-Accel-Redirect` hops
/// and applied on `2xx` target responses (excluding `304` and multi-range
/// `Content-Type` overrides).
#[inline]
fn preserved_representation_headers() -> [HeaderName; 3] {
    [
        header::CONTENT_TYPE,
        header::CONTENT_DISPOSITION,
        header::ACCEPT_RANGES,
    ]
}

/// Per-upstream policy controlling whether and where `X-Accel-Redirect` may route.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AccelRedirectPolicy {
    /// Ignore `X-Accel-Redirect` headers from this upstream even when targets exist.
    Disabled,
    /// Honor `X-Accel-Redirect` whenever at least one `accel_redirect` target is in scope.
    #[default]
    AnyConfigured,
    /// Restrict `X-Accel-Redirect` to the listed path prefixes or `@name` targets.
    AllowPrefixes(Vec<String>),
}

/// Outcome of inspecting an upstream response's headers for `X-Accel-Redirect`.
#[derive(Debug)]
pub enum AccelRedirectAction {
    /// Perform an internal redirect to `target`, carrying `preserved_headers`.
    Redirect {
        target: String,
        preserved_headers: HeaderMap,
        allowed_prefixes: Option<Vec<String>>,
    },
    /// The upstream sent a malformed or empty `X-Accel-Redirect` header.
    Forbidden { target: String },
}

/// Validate a configured `accel_redirect` target prefix or `@name` pattern.
///
/// Rejects empty strings, leading/trailing whitespace, ASCII control bytes,
/// query strings, and malformed `@name` targets.
pub fn validate_accel_redirect_target(target: &str) -> Result<(), &'static str> {
    if target.is_empty() {
        return Err("accel_redirect target must not be empty");
    }
    if target.trim() != target {
        return Err("accel_redirect target must not have leading or trailing whitespace");
    }
    if target.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err("accel_redirect target must not contain control characters");
    }
    if target.contains('?') {
        return Err("accel_redirect target must not contain a query string ('?')");
    }
    if target.starts_with('/') {
        return Ok(());
    }
    if let Some(name) = target.strip_prefix('@') {
        if name.is_empty() {
            return Err("named accel_redirect target '@' must include a name");
        }
        if name.contains('/') || name.contains('\\') || name.chars().any(char::is_whitespace) {
            return Err("named accel_redirect target must not contain slashes or whitespace");
        }
        return Ok(());
    }
    Err("accel_redirect target must start with '/' or '@'")
}

/// Validate an optional `x_accel_redirect` subdirective inside an upstream block.
///
/// Accepts:
/// - `x_accel_redirect` (no arguments, equivalent to `true`)
/// - `x_accel_redirect true` / `x_accel_redirect false`
/// - `x_accel_redirect <prefix|@name>...`
pub fn validate_x_accel_redirect_directive(
    block: &ServerConfigurationBlock,
    used: &mut HashSet<String>,
) -> Result<(), ConfigurationValidationError> {
    let Some(entries) = block.directives.get("x_accel_redirect") else {
        return Ok(());
    };
    used.insert("x_accel_redirect".to_string());

    for entry in entries {
        if entry.args.is_empty()
            || (entry.args.len() == 1
                && matches!(entry.args[0], ServerConfigurationValue::Boolean(_, _)))
        {
            continue;
        }
        for arg in &entry.args {
            let Some(target) = arg.as_str() else {
                return Err(ConfigurationValidationError::from(
                    "Invalid `x_accel_redirect`: expected a boolean or one or more string target prefixes ('/...' or '@...')",
                )
                .with_span(entry_span(entry)));
            };
            validate_accel_redirect_target(target).map_err(|msg| {
                ConfigurationValidationError::from(format!("Invalid `x_accel_redirect`: {msg}"))
                    .with_span(entry_span(entry))
            })?;
        }
    }

    Ok(())
}

/// Parse `x_accel_redirect` entries from an upstream configuration block.
///
/// Returns [`AccelRedirectPolicy::AnyConfigured`] when omitted.
pub fn parse_accel_redirect_policy(block: &ServerConfigurationBlock) -> AccelRedirectPolicy {
    let Some(entries) = block.directives.get("x_accel_redirect") else {
        return AccelRedirectPolicy::AnyConfigured;
    };

    let mut policy = AccelRedirectPolicy::AnyConfigured;
    for entry in entries {
        if entry.args.is_empty() {
            policy = AccelRedirectPolicy::AnyConfigured;
            continue;
        }
        if let [ServerConfigurationValue::Boolean(value, _)] = entry.args.as_slice() {
            policy = if *value {
                AccelRedirectPolicy::AnyConfigured
            } else {
                AccelRedirectPolicy::Disabled
            };
            continue;
        }

        let new_prefixes: Vec<String> = entry
            .args
            .iter()
            .filter_map(|arg| arg.as_str().map(str::to_owned))
            .collect();
        if !new_prefixes.is_empty() {
            match &mut policy {
                AccelRedirectPolicy::AllowPrefixes(existing) => existing.extend(new_prefixes),
                _ => policy = AccelRedirectPolicy::AllowPrefixes(new_prefixes),
            }
        }
    }

    policy
}

/// Check whether a canonicalized redirect target matches an allowed prefix or `@name`.
///
/// Matching respects `/` segment boundaries so `/priv` does not match `/private/file`.
pub fn target_matches_allowed_prefix(raw_target: &str, allowed: &str) -> bool {
    let target_path = raw_target.split_once('?').map_or(raw_target, |(p, _)| p);
    if allowed.starts_with('@') {
        return target_path == allowed;
    }
    if allowed == "/" {
        return target_path.starts_with('/');
    }
    let prefix = allowed.trim_end_matches('/');
    if prefix.is_empty() {
        return target_path.starts_with('/');
    }
    target_path == prefix
        || (target_path.starts_with(prefix)
            && target_path.as_bytes().get(prefix.len()) == Some(&b'/'))
}

/// Inspect upstream response headers for `X-Accel-Redirect`.
///
/// Returns `None` when no `accel_redirect` target blocks are in scope, when
/// `policy` is [`AccelRedirectPolicy::Disabled`], or when the header is absent.
/// Allowlist enforcement is deferred via `allowed_prefixes` so `http-server`
/// checks it after path canonicalization.
pub fn extract_accel_redirect(
    headers: &HeaderMap,
    policy: &AccelRedirectPolicy,
    has_targets: bool,
) -> Option<AccelRedirectAction> {
    if !has_targets || matches!(policy, AccelRedirectPolicy::Disabled) {
        return None;
    }

    let raw_header = headers.get(&X_ACCEL_REDIRECT_HEADER)?;
    let Ok(target_str) = raw_header.to_str() else {
        return Some(AccelRedirectAction::Forbidden {
            target: String::new(),
        });
    };
    let target = target_str.trim();
    if target.is_empty() {
        return Some(AccelRedirectAction::Forbidden {
            target: String::new(),
        });
    }

    let allowed_prefixes = match policy {
        AccelRedirectPolicy::AllowPrefixes(prefixes) => Some(prefixes.clone()),
        AccelRedirectPolicy::AnyConfigured => None,
        AccelRedirectPolicy::Disabled => return None,
    };

    Some(AccelRedirectAction::Redirect {
        target: target.to_string(),
        preserved_headers: extract_preserved_headers(headers),
        allowed_prefixes,
    })
}

/// Extract the safe subset of upstream headers preserved across `X-Accel-Redirect`.
///
/// Entity-specific headers (`Content-Length`, `Content-Encoding`, `Content-Range`,
/// `ETag`, `Last-Modified`, `Transfer-Encoding`, `Location`, hop-by-hop headers)
/// and `X-Accel-*` control headers (other than `X-Accel-Buffering`) are excluded.
pub fn extract_preserved_headers(headers: &HeaderMap) -> HeaderMap {
    let mut preserved = HeaderMap::new();

    for name in preserved_metadata_headers()
        .into_iter()
        .chain(preserved_representation_headers())
    {
        if let Some(value) = headers.get(&name) {
            preserved.insert(name, value.clone());
        }
    }

    for cookie in headers.get_all(header::SET_COOKIE) {
        preserved.append(header::SET_COOKIE, cookie.clone());
    }

    preserved
}

/// Merge preserved headers across chained `X-Accel-Redirect` hops.
///
/// Single-value headers from `next` overwrite earlier values; `Set-Cookie`
/// headers are appended so cookies from every hop are preserved.
pub fn merge_accumulated_preserved_headers(acc: &mut HeaderMap, next: HeaderMap) {
    for name in preserved_metadata_headers()
        .into_iter()
        .chain(preserved_representation_headers())
    {
        if let Some(value) = next.get(&name) {
            acc.insert(name, value.clone());
        }
    }

    for cookie in next.get_all(header::SET_COOKIE) {
        acc.append(header::SET_COOKIE, cookie.clone());
    }
}

/// Merge preserved upstream headers onto the final target response.
///
/// Only mutates `response.headers_mut()` so `response.extensions` (including
/// `zincio_http` sendfile zerocopy metadata) remain intact.
pub fn merge_preserved_headers(
    response: &mut Response<UnsyncBoxBody<Bytes, std::io::Error>>,
    preserved: &HeaderMap,
) {
    let status = response.status();
    if !status.is_success() && status != StatusCode::NOT_MODIFIED {
        return;
    }

    let headers = response.headers_mut();

    for cookie in preserved.get_all(header::SET_COOKIE) {
        headers.append(header::SET_COOKIE, cookie.clone());
    }

    for name in preserved_metadata_headers() {
        if let Some(value) = preserved.get(&name) {
            headers.insert(name, value.clone());
        }
    }

    if status == StatusCode::NOT_MODIFIED {
        return;
    }

    for name in [header::CONTENT_DISPOSITION, header::ACCEPT_RANGES] {
        if let Some(value) = preserved.get(&name) {
            headers.insert(name, value.clone());
        }
    }

    if let Some(content_type) = preserved.get(header::CONTENT_TYPE) {
        let is_multipart_byteranges = status == StatusCode::PARTIAL_CONTENT
            && headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    v.len() >= "multipart/byteranges".len()
                        && v[.."multipart/byteranges".len()]
                            .eq_ignore_ascii_case("multipart/byteranges")
                });
        if !is_multipart_byteranges {
            headers.insert(header::CONTENT_TYPE, content_type.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferron_core::config::ServerConfigurationDirectiveEntry;
    use http::HeaderValue;
    use http_body_util::{BodyExt, Empty};
    use rustc_hash::FxHashMap;
    use std::sync::Arc;

    fn empty_response(status: StatusCode) -> Response<UnsyncBoxBody<Bytes, std::io::Error>> {
        Response::builder()
            .status(status)
            .body(Empty::new().map_err(|e| match e {}).boxed_unsync())
            .unwrap()
    }

    fn make_block_with_entries(
        entries: Vec<ServerConfigurationDirectiveEntry>,
    ) -> ServerConfigurationBlock {
        let mut directives = FxHashMap::default();
        directives.insert("x_accel_redirect".to_string(), entries);
        ServerConfigurationBlock {
            directives: Arc::new(directives),
            matchers: FxHashMap::default(),
            span: None,
        }
    }

    #[test]
    fn validates_targets() {
        assert!(validate_accel_redirect_target("/").is_ok());
        assert!(validate_accel_redirect_target("/protected").is_ok());
        assert!(validate_accel_redirect_target("/protected/files").is_ok());
        assert!(validate_accel_redirect_target("@fallback").is_ok());
        assert!(validate_accel_redirect_target("@s3_download-1").is_ok());

        assert!(validate_accel_redirect_target("").is_err());
        assert!(validate_accel_redirect_target("protected").is_err());
        assert!(validate_accel_redirect_target(" /protected").is_err());
        assert!(validate_accel_redirect_target("/protected ").is_err());
        assert!(validate_accel_redirect_target("/protected?a=1").is_err());
        assert!(validate_accel_redirect_target("/protected\r\n").is_err());
        assert!(validate_accel_redirect_target("@").is_err());
        assert!(validate_accel_redirect_target("@foo/bar").is_err());
        assert!(validate_accel_redirect_target("@foo\\bar").is_err());
        assert!(validate_accel_redirect_target("@foo bar").is_err());
    }

    #[test]
    fn validates_directive_forms() {
        let mut used = HashSet::new();
        let flag = make_block_with_entries(vec![ServerConfigurationDirectiveEntry {
            args: vec![],
            children: None,
            span: None,
        }]);
        assert!(validate_x_accel_redirect_directive(&flag, &mut used).is_ok());
        assert!(used.contains("x_accel_redirect"));

        let bool_false = make_block_with_entries(vec![ServerConfigurationDirectiveEntry {
            args: vec![ServerConfigurationValue::Boolean(false, None)],
            children: None,
            span: None,
        }]);
        assert!(validate_x_accel_redirect_directive(&bool_false, &mut used).is_ok());

        let prefixes = make_block_with_entries(vec![ServerConfigurationDirectiveEntry {
            args: vec![
                ServerConfigurationValue::String("/protected".into(), None),
                ServerConfigurationValue::String("@fallback".into(), None),
            ],
            children: None,
            span: None,
        }]);
        assert!(validate_x_accel_redirect_directive(&prefixes, &mut used).is_ok());

        let invalid_prefix = make_block_with_entries(vec![ServerConfigurationDirectiveEntry {
            args: vec![ServerConfigurationValue::String("relative".into(), None)],
            children: None,
            span: None,
        }]);
        assert!(validate_x_accel_redirect_directive(&invalid_prefix, &mut used).is_err());

        let mixed = make_block_with_entries(vec![ServerConfigurationDirectiveEntry {
            args: vec![
                ServerConfigurationValue::Boolean(true, None),
                ServerConfigurationValue::String("/protected".into(), None),
            ],
            children: None,
            span: None,
        }]);
        assert!(validate_x_accel_redirect_directive(&mixed, &mut used).is_err());
    }

    #[test]
    fn parses_policy_variants() {
        let empty = ServerConfigurationBlock {
            directives: Arc::new(FxHashMap::default()),
            matchers: FxHashMap::default(),
            span: None,
        };
        assert_eq!(
            parse_accel_redirect_policy(&empty),
            AccelRedirectPolicy::AnyConfigured
        );

        let disabled = make_block_with_entries(vec![ServerConfigurationDirectiveEntry {
            args: vec![ServerConfigurationValue::Boolean(false, None)],
            children: None,
            span: None,
        }]);
        assert_eq!(
            parse_accel_redirect_policy(&disabled),
            AccelRedirectPolicy::Disabled
        );

        let accumulated = make_block_with_entries(vec![
            ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::String("/a".into(), None)],
                children: None,
                span: None,
            },
            ServerConfigurationDirectiveEntry {
                args: vec![
                    ServerConfigurationValue::String("/b".into(), None),
                    ServerConfigurationValue::String("@c".into(), None),
                ],
                children: None,
                span: None,
            },
        ]);
        assert_eq!(
            parse_accel_redirect_policy(&accumulated),
            AccelRedirectPolicy::AllowPrefixes(vec!["/a".into(), "/b".into(), "@c".into()])
        );

        let overridden = make_block_with_entries(vec![
            ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::String("/a".into(), None)],
                children: None,
                span: None,
            },
            ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::Boolean(false, None)],
                children: None,
                span: None,
            },
        ]);
        assert_eq!(
            parse_accel_redirect_policy(&overridden),
            AccelRedirectPolicy::Disabled
        );
    }

    #[test]
    fn prefix_matching_respects_segment_boundaries() {
        assert!(target_matches_allowed_prefix("/priv", "/priv"));
        assert!(target_matches_allowed_prefix("/priv/file.pdf", "/priv"));
        assert!(target_matches_allowed_prefix(
            "/priv/file.pdf?x=1",
            "/priv/"
        ));
        assert!(!target_matches_allowed_prefix("/private/file.pdf", "/priv"));
        assert!(target_matches_allowed_prefix("/anything", "/"));
        assert!(target_matches_allowed_prefix("@fallback", "@fallback"));
        assert!(target_matches_allowed_prefix("@fallback?a=1", "@fallback"));
        assert!(!target_matches_allowed_prefix("@fallback2", "@fallback"));
    }

    #[test]
    fn extracts_and_filters_preserved_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            X_ACCEL_REDIRECT_HEADER,
            HeaderValue::from_static(" /protected/file.pdf "),
        );
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/pdf"),
        );
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=\"a.pdf\""),
        );
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private"));
        headers.insert(
            header::EXPIRES,
            HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT"),
        );
        headers.insert(X_ACCEL_BUFFERING_HEADER, HeaderValue::from_static("no"));
        headers.append(header::SET_COOKIE, HeaderValue::from_static("a=1"));
        headers.append(header::SET_COOKIE, HeaderValue::from_static("b=2"));
        // Excluded headers
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        headers.insert(header::ETAG, HeaderValue::from_static("\"abc\""));
        headers.insert(header::LAST_MODIFIED, HeaderValue::from_static("x"));
        headers.insert(header::LOCATION, HeaderValue::from_static("/other"));
        headers.insert("x-accel-expires", HeaderValue::from_static("60"));

        assert!(
            extract_accel_redirect(&headers, &AccelRedirectPolicy::AnyConfigured, false).is_none()
        );
        assert!(extract_accel_redirect(&headers, &AccelRedirectPolicy::Disabled, true).is_none());

        let action = extract_accel_redirect(
            &headers,
            &AccelRedirectPolicy::AllowPrefixes(vec!["/protected".into()]),
            true,
        )
        .expect("redirect action expected");
        match action {
            AccelRedirectAction::Redirect {
                target,
                preserved_headers,
                allowed_prefixes,
            } => {
                assert_eq!(target, "/protected/file.pdf");
                assert_eq!(allowed_prefixes, Some(vec!["/protected".into()]));
                assert_eq!(
                    preserved_headers.get(header::CONTENT_TYPE).unwrap(),
                    "application/pdf"
                );
                assert_eq!(
                    preserved_headers.get(header::CONTENT_DISPOSITION).unwrap(),
                    "attachment; filename=\"a.pdf\""
                );
                assert_eq!(
                    preserved_headers.get(X_ACCEL_BUFFERING_HEADER).unwrap(),
                    "no"
                );
                let cookies: Vec<_> = preserved_headers
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .map(|v| v.to_str().unwrap())
                    .collect();
                assert_eq!(cookies, vec!["a=1", "b=2"]);
                assert!(!preserved_headers.contains_key(&X_ACCEL_REDIRECT_HEADER));
                assert!(!preserved_headers.contains_key(header::CONTENT_LENGTH));
                assert!(!preserved_headers.contains_key(header::CONTENT_ENCODING));
                assert!(!preserved_headers.contains_key(header::ETAG));
                assert!(!preserved_headers.contains_key(header::LAST_MODIFIED));
                assert!(!preserved_headers.contains_key(header::LOCATION));
                assert!(!preserved_headers.contains_key("x-accel-expires"));
            }
            AccelRedirectAction::Forbidden { .. } => panic!("expected Redirect"),
        }
    }

    #[test]
    fn merges_preserved_headers_respecting_status_and_multipart() {
        let mut preserved = HeaderMap::new();
        preserved.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        preserved.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
        preserved.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        preserved.append(header::SET_COOKIE, HeaderValue::from_static("s=1"));

        // 200 OK gets everything and retains extensions
        let mut ok_res = empty_response(StatusCode::OK);
        ok_res.extensions_mut().insert(42u32);
        merge_preserved_headers(&mut ok_res, &preserved);
        assert_eq!(
            ok_res.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain"
        );
        assert_eq!(
            ok_res.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment"
        );
        assert_eq!(
            ok_res.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(ok_res.headers().get(header::SET_COOKIE).unwrap(), "s=1");
        assert_eq!(ok_res.extensions().get::<u32>(), Some(&42u32));

        // 304 Not Modified gets metadata + Set-Cookie only
        let mut nm_res = empty_response(StatusCode::NOT_MODIFIED);
        merge_preserved_headers(&mut nm_res, &preserved);
        assert!(!nm_res.headers().contains_key(header::CONTENT_TYPE));
        assert!(!nm_res.headers().contains_key(header::CONTENT_DISPOSITION));
        assert_eq!(
            nm_res.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(nm_res.headers().get(header::SET_COOKIE).unwrap(), "s=1");

        // 206 multipart/byteranges must not overwrite Content-Type
        let mut mp_res = empty_response(StatusCode::PARTIAL_CONTENT);
        mp_res.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("multipart/byteranges; boundary=abc"),
        );
        merge_preserved_headers(&mut mp_res, &preserved);
        assert_eq!(
            mp_res.headers().get(header::CONTENT_TYPE).unwrap(),
            "multipart/byteranges; boundary=abc"
        );
        assert_eq!(
            mp_res.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment"
        );

        // 404 Not Found ignores all preserved headers
        let mut err_res = empty_response(StatusCode::NOT_FOUND);
        merge_preserved_headers(&mut err_res, &preserved);
        assert!(err_res.headers().is_empty());
    }

    #[test]
    fn accumulates_headers_across_chained_redirects() {
        let mut acc = HeaderMap::new();
        acc.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=10"),
        );
        acc.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        acc.append(header::SET_COOKIE, HeaderValue::from_static("c1=1"));

        let mut next = HeaderMap::new();
        next.insert(header::CACHE_CONTROL, HeaderValue::from_static("private"));
        next.append(header::SET_COOKIE, HeaderValue::from_static("c2=2"));

        merge_accumulated_preserved_headers(&mut acc, next);
        assert_eq!(acc.get(header::CACHE_CONTROL).unwrap(), "private");
        assert_eq!(acc.get(header::CONTENT_TYPE).unwrap(), "text/plain");
        let cookies: Vec<_> = acc
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(cookies, vec!["c1=1", "c2=2"]);
    }
}
