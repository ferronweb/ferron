//! Dynamic content compression stage

use std::collections::BTreeSet;
use std::sync::LazyLock;

use async_compression::brotli::EncoderParams;
use async_compression::tokio::bufread::{BrotliEncoder, DeflateEncoder, GzipEncoder, ZstdEncoder};
use async_compression::zstd::CParameter;
use async_compression::Level;
use bytes::Bytes;
use ferron_core::pipeline::{PipelineError, Stage};
use ferron_core::registry::StageConstraint as CoreStageConstraint;
use ferron_http::access_log::{custom_access_log_fields, CustomAccessLogField};
use ferron_http::span::HttpContextSpanExt;
use ferron_http::util::parse_q_value_header_grouped::parse_q_value_header_grouped;
use ferron_http::{HttpContext, HttpResponse};
use ferron_observability::TraceAttributeValue;
use futures_util::{StreamExt, TryStreamExt};
use http::header;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, BodyStream, StreamBody};
use tokio_util::io::{ReaderStream, StreamReader};

const COMPRESSED_STREAM_READER_BUFFER_SIZE: usize = 16384;

/// MIME types that should not be compressed (already compressed formats).
static NON_COMPRESSIBLE_MIME_TYPES: LazyLock<BTreeSet<&'static str>> = LazyLock::new(|| {
    BTreeSet::from_iter(vec![
        "application/bdoc",
        "application/brotli",
        "application/epub+zip",
        "application/gzip",
        "application/java-archive",
        "application/java-serialized-object",
        "application/msword",
        "application/ogg",
        "application/pdf",
        "application/pgp-encrypted",
        "application/ubjson",
        "application/vnd.adobe.air-application-installer-package+zip",
        "application/vnd.adobe.flash.movie",
        "application/vnd.android.package-archive",
        "application/vnd.apple.pkpass",
        "application/vnd.google-apps.document",
        "application/vnd.google-apps.presentation",
        "application/vnd.google-apps.spreadsheet",
        "application/vnd.google-earth.kmz",
        "application/vnd.ms-excel",
        "application/vnd.ms-outlook",
        "application/vnd.ms-powerpoint",
        "application/vnd.ms-xpsdocument",
        "application/vnd.oasis.opendocument.graphics",
        "application/vnd.oasis.opendocument.presentation",
        "application/vnd.oasis.opendocument.spreadsheet",
        "application/vnd.oasis.opendocument.text",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "application/x-7z-compressed",
        "application/x-arj",
        "application/x-bzip",
        "application/x-bzip2",
        "application/x-dvi",
        "application/x-java",
        "application/x-java-jnlp-file",
        "application/x-latex",
        "application/x-pkcs12",
        "application/x-stuffit",
        "application/x-virtualbox-vbox-extpack",
        "application/x-xpinstall",
        "application/zip",
        "application/zstd",
        "audio/basic",
        "audio/mp4",
        "audio/mpeg",
        "audio/ogg",
        "audio/wav",
        "audio/webm",
        "audio/x-caf",
        "image/apng",
        "image/avif",
        "image/gif",
        "image/jp2",
        "image/jpeg",
        "image/jpm",
        "image/jpx",
        "image/png",
        "image/tiff",
        "model/iges",
        "model/mesh",
        "model/vnd.usdz+zip",
        "model/vrml",
        "model/x3d+binary",
        "model/x3d+vrml",
        "video/jpm",
        "video/mp4",
        "video/mpeg",
        "video/ogg",
        "video/quicktime",
        "video/webm",
        "video/x-flv",
        "video/x-matroska",
        "video/x-ms-wmv",
    ])
});

/// Preferred content encoding order.
static PREFERRED_CONTENT_ENCODING: &[&str] = &["zstd", "br", "gzip", "deflate", "identity"];

/// Compression algorithm selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compression {
    Gzip,
    Brotli,
    Deflate,
    Zstd,
    Identity,
}

impl Compression {
    #[inline]
    fn header_value(self) -> Option<&'static str> {
        match self {
            Compression::Gzip => Some("gzip"),
            Compression::Brotli => Some("br"),
            Compression::Deflate => Some("deflate"),
            Compression::Zstd => Some("zstd"),
            Compression::Identity => None,
        }
    }

    #[inline]
    fn etag_suffix(self) -> Option<&'static str> {
        match self {
            Compression::Gzip => Some("-dynamic-gzip"),
            Compression::Brotli => Some("-dynamic-br"),
            Compression::Deflate => Some("-dynamic-deflate"),
            Compression::Zstd => Some("-dynamic-zstd"),
            Compression::Identity => None,
        }
    }

    #[inline]
    fn from_header_value(value: &str) -> Option<Self> {
        match value {
            "br" => Some(Compression::Brotli),
            "zstd" => Some(Compression::Zstd),
            "gzip" => Some(Compression::Gzip),
            "deflate" => Some(Compression::Deflate),
            "identity" => Some(Compression::Identity),
            _ => None,
        }
    }
}

/// State captured during `run()` and used in `run_inverse()`.
pub(crate) struct CapturedState {
    pub(crate) accept_encoding: Option<String>,
    pub(crate) user_agent: Option<String>,
}

struct CapturedStateKey;
impl typemap_rev::TypeMapKey for CapturedStateKey {
    type Value = CapturedState;
}

/// Pipeline stage for dynamic response body compression.
///
/// This stage compresses response bodies on-the-fly based on the client's
/// `Accept-Encoding` header. It runs after response-generating stages
/// (static_file, reverse_proxy) and before header application stages.
#[derive(Default)]
pub struct DynamicCompressionStage {
    _private: (),
}

impl DynamicCompressionStage {
    pub fn new() -> Self {
        Self { _private: () }
    }
}

#[async_trait::async_trait(?Send)]
impl Stage<HttpContext> for DynamicCompressionStage {
    fn name(&self) -> &str {
        "dynamic_compression"
    }

    fn constraints(&self) -> Vec<CoreStageConstraint> {
        vec![
            CoreStageConstraint::Before("reverse_proxy".to_string()),
            CoreStageConstraint::After("headers".to_string()),
            CoreStageConstraint::After("acme_http01".to_string()),
            CoreStageConstraint::After("rewrite".to_string()),
        ]
    }

    fn is_applicable(
        &self,
        config: Option<&ferron_core::config::ServerConfigurationBlock>,
    ) -> bool {
        config.is_some_and(|c| c.has_directive("dynamic_compressed"))
    }

    #[inline]
    async fn run(&self, ctx: &mut HttpContext) -> Result<bool, PipelineError> {
        let accept_encoding = ctx
            .req
            .as_ref()
            .and_then(|r| r.headers().get(header::ACCEPT_ENCODING))
            .and_then(|v| v.to_str().ok())
            .map(String::from);

        let user_agent = ctx
            .req
            .as_ref()
            .and_then(|r| r.headers().get(header::USER_AGENT))
            .and_then(|v| v.to_str().ok())
            .map(String::from);

        let compression_enabled = ctx.configuration.get_flag("dynamic_compressed", true);

        if compression_enabled {
            ctx.extensions.insert::<CapturedStateKey>(CapturedState {
                accept_encoding,
                user_agent,
            });
        }

        Ok(true)
    }

    #[inline]
    async fn run_inverse(&self, ctx: &mut HttpContext) -> Result<(), PipelineError> {
        let state = match ctx.extensions.remove::<CapturedStateKey>() {
            Some(s) => s,
            None => return Ok(()),
        };

        let response = match ctx.res {
            Some(HttpResponse::Custom(_)) => {
                // Take the response out temporarily
                let response = ctx.res.take();
                match response {
                    Some(HttpResponse::Custom(resp)) => resp,
                    _ => unreachable!(),
                }
            }
            _ => return Ok(()),
        };

        // Check if response is already encoded
        if response.headers().contains_key(header::CONTENT_ENCODING) {
            ctx.res = Some(HttpResponse::Custom(response));
            return Ok(());
        }

        // 101 Switching Protocols mean HTTP upgrade
        // (for example, WebSocket) and should not be compressed
        if response.status() == http::StatusCode::SWITCHING_PROTOCOLS {
            ctx.res = Some(HttpResponse::Custom(response));
            return Ok(());
        }

        // 304 means HTTP response is cached, and should not be compressed either
        if response.status() == http::StatusCode::NOT_MODIFIED {
            ctx.res = Some(HttpResponse::Custom(response));
            return Ok(());
        }

        // 206 means partial content, and compressing it would invalidate
        // the Content-Range header relative to the compressed body
        if response.status() == http::StatusCode::PARTIAL_CONTENT {
            ctx.res = Some(HttpResponse::Custom(response));
            return Ok(());
        }

        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split_once(';').map_or(v, |s| s.0).trim());

        let is_compressible = content_type.is_none_or(|t| !NON_COMPRESSIBLE_MIME_TYPES.contains(t));

        if !is_compressible {
            ctx.res = Some(HttpResponse::Custom(response));
            return Ok(());
        }

        let user_agent = state.user_agent.as_deref().unwrap_or("");
        if has_broken_compression(user_agent, content_type) {
            ctx.res = Some(HttpResponse::Custom(response));
            return Ok(());
        }

        let compression = determine_compression(state.accept_encoding.as_deref());

        if compression == Compression::Identity {
            ctx.res = Some(HttpResponse::Custom(response));
            ctx.get_span_attributes().insert(
                "ferron.compression.algorithm",
                TraceAttributeValue::String("identity".to_string()),
            );
            ctx.get_span_attributes().insert(
                "ferron.compression.precompressed",
                TraceAttributeValue::Bool(false),
            );
            custom_access_log_fields(ctx).insert(
                "ferron.compression.algorithm".into(),
                CustomAccessLogField::String("identity".into()),
            );
            return Ok(());
        }

        let (mut parts, body) = response.into_parts();

        // Prevent zerocopy from interfering with the module
        parts.extensions.clear();

        update_vary_header(&mut parts.headers);

        // Remove Content-Length (compressed size differs from original)
        parts.headers.remove(header::CONTENT_LENGTH);

        if let Some(etag_suffix) = compression.etag_suffix() {
            if let Some(etag) = parts.headers.get_mut(header::ETAG) {
                if let Ok(etag_str) = etag.to_str() {
                    let new_etag = format!("{etag_str}{etag_suffix}");
                    if let Ok(val) = http::HeaderValue::from_str(&new_etag) {
                        *etag = val;
                    }
                }
            }
        }

        if let Some(algo) = compression.header_value() {
            if let Ok(val) = http::HeaderValue::from_str(algo) {
                parts.headers.insert(header::CONTENT_ENCODING, val);
            }
        }

        let compressed_body = compress_body(body, compression);
        let new_response = http::Response::from_parts(parts, compressed_body);

        ctx.res = Some(HttpResponse::Custom(new_response));

        let algorithm = compression.header_value().unwrap_or("identity");
        ctx.get_span_attributes().insert(
            "ferron.compression.algorithm",
            TraceAttributeValue::String(algorithm.to_string()),
        );
        ctx.get_span_attributes().insert(
            "ferron.compression.precompressed",
            TraceAttributeValue::Bool(false),
        );
        custom_access_log_fields(ctx).insert(
            "ferron.compression.algorithm".into(),
            CustomAccessLogField::String(algorithm.to_string()),
        );

        Ok(())
    }
}

/// Check if the client has known broken HTTP compression handling.
fn has_broken_compression(user_agent: &str, content_type: Option<&str>) -> bool {
    // Netscape 4.x (non-IE) has broken compression for certain content types
    if let Some(stripped) = user_agent.strip_prefix("Mozilla/4.") {
        // Internet Explorer masquerading as Netscape 4.x is fine
        if user_agent.contains(" MSIE ") {
            return false;
        }
        let first_char = stripped.chars().next();
        if matches!(first_char, Some('0')) {
            let second_char = stripped.chars().nth(1);
            let is_broken = matches!(second_char, Some('6') | Some('7') | Some('8'));
            if is_broken {
                return true;
            }
        }
        // HTML compression is broken for all Netscape 4.x
        if content_type == Some("text/html") {
            return true;
        }
    }

    // w3m browser has broken HTML compression
    user_agent.starts_with("w3m/") && content_type == Some("text/html")
}

/// Determine the best compression algorithm based on Accept-Encoding header.
fn determine_compression(accept_encoding: Option<&str>) -> Compression {
    let Some(accept_encoding) = accept_encoding else {
        return Compression::Identity;
    };

    if accept_encoding == "*" {
        for penc in PREFERRED_CONTENT_ENCODING {
            if let Some(compression) = Compression::from_header_value(penc) {
                return compression;
            }
        }
    }

    for enc in parse_q_value_header_grouped(accept_encoding) {
        for penc in PREFERRED_CONTENT_ENCODING {
            if enc.contains(*penc) {
                if let Some(compression) = Compression::from_header_value(penc) {
                    return compression;
                }
            }
        }
    }

    Compression::Identity
}

/// Add Accept-Encoding to the Vary header if not already present.
fn update_vary_header(headers: &mut http::HeaderMap) {
    if let Some(vary) = headers.get_mut(header::VARY) {
        if let Ok(vary_str) = vary.to_str() {
            let has_accept_encoding = vary_str
                .split(',')
                .any(|v| v.trim().eq_ignore_ascii_case("accept-encoding"));
            if !has_accept_encoding {
                let new_vary = format!("{vary_str}, Accept-Encoding");
                if let Ok(val) = http::HeaderValue::from_str(&new_vary) {
                    *vary = val;
                }
            }
        }
    } else {
        headers.insert(
            header::VARY,
            http::HeaderValue::from_static("Accept-Encoding"),
        );
    }
}

/// Compress a response body using the specified algorithm.
fn compress_body(
    body: UnsyncBoxBody<Bytes, std::io::Error>,
    compression: Compression,
) -> UnsyncBoxBody<Bytes, std::io::Error> {
    match compression {
        Compression::Brotli => compress_brotli(body),
        Compression::Zstd => compress_zstd(body),
        Compression::Deflate => compress_deflate(body),
        Compression::Gzip => compress_gzip(body),
        Compression::Identity => body,
    }
}

macro_rules! compress {
    ($fn_name:ident, $compression:expr) => {
        pub fn $fn_name(
            body: UnsyncBoxBody<Bytes, std::io::Error>,
        ) -> UnsyncBoxBody<Bytes, std::io::Error> {
            let stream = BodyStream::new(body);
            let data_stream =
                TryStreamExt::try_filter_map(stream, |frame: http_body::Frame<Bytes>| async {
                    Ok(frame.into_data().ok())
                });
            let reader = StreamReader::new(data_stream);
            let encoder = ($compression)(reader);
            let reader_stream =
                ReaderStream::with_capacity(encoder, COMPRESSED_STREAM_READER_BUFFER_SIZE);
            StreamBody::new(reader_stream.map(|result| result.map(http_body::Frame::data)))
                .boxed_unsync()
        }
    };
}

compress!(compress_gzip, |reader| {
    GzipEncoder::with_quality(reader, Level::Precise(4))
});
compress!(compress_deflate, |reader| {
    DeflateEncoder::with_quality(reader, Level::Precise(4))
});
compress!(compress_brotli, |reader| {
    BrotliEncoder::with_params(
        reader,
        EncoderParams::default()
            .quality(Level::Precise(4))
            .window_size(17)
            .block_size(18),
    )
});
compress!(compress_zstd, |reader| {
    ZstdEncoder::with_quality_and_params(
        reader,
        Level::Precise(4),
        &[CParameter::window_log(17), CParameter::hash_log(10)],
    )
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_has_broken_compression_netscape4_html() {
        assert!(has_broken_compression("Mozilla/4.08", Some("text/html")));
    }

    #[test]
    fn test_has_broken_compression_ie_masquerading() {
        assert!(!has_broken_compression(
            "Mozilla/4.0 (compatible; MSIE 6.0)",
            Some("text/html")
        ));
    }

    #[test]
    fn test_has_broken_compression_w3m_html() {
        assert!(has_broken_compression("w3m/0.5.3", Some("text/html")));
    }

    #[test]
    fn test_has_broken_compression_modern_browser() {
        assert!(!has_broken_compression(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
            Some("text/html")
        ));
    }

    #[test]
    fn test_partial_content_response_is_not_compressed() {
        use http_body_util::Full;
        use std::future::Future as _;

        let response = http::Response::builder()
            .status(http::StatusCode::PARTIAL_CONTENT)
            .header(http::header::CONTENT_RANGE, "bytes 0-3/16")
            .body(
                Full::new(Bytes::from_static(b"data"))
                    .map_err(|e: std::convert::Infallible| match e {})
                    .boxed_unsync(),
            )
            .unwrap();

        let mut ctx = HttpContext::default();
        ctx.events = ferron_observability::CompositeEventSink::new(Vec::new());
        ctx.res = Some(HttpResponse::Custom(response));
        ctx.extensions.insert::<CapturedStateKey>(CapturedState {
            accept_encoding: Some("gzip".to_string()),
            user_agent: None,
        });

        let stage = DynamicCompressionStage::new();
        struct NoopWaker;
        impl std::task::Wake for NoopWaker {
            fn wake(self: std::sync::Arc<Self>) {}
        }
        let waker = std::task::Waker::from(std::sync::Arc::new(NoopWaker));
        let mut cx = std::task::Context::from_waker(&waker);
        let mut fut = Box::pin(stage.run_inverse(&mut ctx));
        loop {
            match fut.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(result) => {
                    result.expect("run_inverse should succeed");
                    break;
                }
                std::task::Poll::Pending => {
                    panic!("run_inverse should not pend on the skipped path");
                }
            }
        }
        drop(fut);

        let Some(HttpResponse::Custom(response)) = ctx.res else {
            panic!("expected a custom response");
        };
        assert_eq!(response.status(), http::StatusCode::PARTIAL_CONTENT);
        assert!(!response.headers().contains_key(http::header::CONTENT_ENCODING));
        assert_eq!(
            response
                .headers()
                .get(http::header::CONTENT_RANGE)
                .unwrap()
                .to_str()
                .unwrap(),
            "bytes 0-3/16"
        );
    }
}
