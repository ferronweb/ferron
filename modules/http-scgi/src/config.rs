use std::collections::HashMap;

use ferron_http::accel_redirect::{parse_accel_redirect_policy, AccelRedirectPolicy};
use ferron_http::HttpContext;

/*
  scgi {
    backend "tcp://127.0.0.1:4000/"
    environment "A" "B"
    x_accel_redirect "/protected" "@fallback"
  }
*/

pub struct ScgiConfiguration {
    pub backend_server: String,
    pub environment: HashMap<String, String>,
    pub x_accel_redirect: AccelRedirectPolicy,
}

impl ScgiConfiguration {
    pub fn from_http_ctx(ctx: &HttpContext) -> Option<Self> {
        let cgi_config = ctx.configuration.get_entry("scgi", false)?;
        let mut backend_server = cgi_config
            .get_value()
            .and_then(|v| v.as_string_with_interpolations(ctx));
        if backend_server.is_none() && !cgi_config.get_flag() {
            return None;
        }
        let Some(cgi_children) = cgi_config.children.as_ref() else {
            return Some(ScgiConfiguration {
                backend_server: backend_server?,
                environment: HashMap::new(),
                x_accel_redirect: AccelRedirectPolicy::AnyConfigured,
            });
        };

        if backend_server.is_none() {
            backend_server = cgi_children
                .get_value("backend")
                .and_then(|v| v.as_string_with_interpolations(ctx));
        }

        let mut environment = HashMap::new();
        if let Some(entries) = cgi_children.directives.get("environment") {
            for entry in entries {
                let mut args_iter = entry.args.iter();
                if let Some(name) = args_iter.next().and_then(|v| v.as_str()) {
                    if let Some(value) = args_iter
                        .next()
                        .and_then(|v| v.as_string_with_interpolations(ctx))
                    {
                        environment.insert(name.to_string(), value);
                    }
                }
            }
        }

        let x_accel_redirect = parse_accel_redirect_policy(cgi_children);

        Some(ScgiConfiguration {
            backend_server: backend_server?,
            environment,
            x_accel_redirect,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ferron_core::config::{
        ServerConfigurationBlock, ServerConfigurationDirectiveEntry, ServerConfigurationValue,
    };

    use super::*;

    fn make_ctx(block: ServerConfigurationBlock) -> HttpContext {
        let mut ctx = HttpContext::default();
        ctx.configuration.add_layer(Arc::new(block));
        ctx
    }

    fn make_scgi_block_with_x_accel_redirect(
        x_accel_entries: Vec<ServerConfigurationDirectiveEntry>,
    ) -> ServerConfigurationBlock {
        let mut children = ServerConfigurationBlock::default();
        let child_directives = Arc::make_mut(&mut children.directives);
        child_directives.insert(
            "backend".to_string(),
            vec![ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::String(
                    "tcp://127.0.0.1:4000/".to_string(),
                    None,
                )],
                children: None,
                span: None,
            }],
        );
        if !x_accel_entries.is_empty() {
            child_directives.insert("x_accel_redirect".to_string(), x_accel_entries);
        }

        let mut block = ServerConfigurationBlock::default();
        Arc::make_mut(&mut block.directives).insert(
            "scgi".to_string(),
            vec![ServerConfigurationDirectiveEntry {
                args: vec![],
                children: Some(children),
                span: None,
            }],
        );
        block
    }

    #[test]
    fn defaults_x_accel_redirect_to_any_configured_without_block() {
        let mut block = ServerConfigurationBlock::default();
        Arc::make_mut(&mut block.directives).insert(
            "scgi".to_string(),
            vec![ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::String(
                    "tcp://127.0.0.1:4000/".to_string(),
                    None,
                )],
                children: None,
                span: None,
            }],
        );

        let config = ScgiConfiguration::from_http_ctx(&make_ctx(block))
            .expect("expected SCGI configuration");
        assert_eq!(config.backend_server, "tcp://127.0.0.1:4000/");
        assert!(config.environment.is_empty());
        assert_eq!(config.x_accel_redirect, AccelRedirectPolicy::AnyConfigured);
    }

    #[test]
    fn parses_x_accel_redirect_policies_from_block() {
        let omitted = make_scgi_block_with_x_accel_redirect(vec![]);
        assert_eq!(
            ScgiConfiguration::from_http_ctx(&make_ctx(omitted))
                .expect("expected SCGI configuration")
                .x_accel_redirect,
            AccelRedirectPolicy::AnyConfigured
        );

        let flag = make_scgi_block_with_x_accel_redirect(vec![ServerConfigurationDirectiveEntry {
            args: vec![],
            children: None,
            span: None,
        }]);
        assert_eq!(
            ScgiConfiguration::from_http_ctx(&make_ctx(flag))
                .expect("expected SCGI configuration")
                .x_accel_redirect,
            AccelRedirectPolicy::AnyConfigured
        );

        let enabled =
            make_scgi_block_with_x_accel_redirect(vec![ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::Boolean(true, None)],
                children: None,
                span: None,
            }]);
        assert_eq!(
            ScgiConfiguration::from_http_ctx(&make_ctx(enabled))
                .expect("expected SCGI configuration")
                .x_accel_redirect,
            AccelRedirectPolicy::AnyConfigured
        );

        let disabled =
            make_scgi_block_with_x_accel_redirect(vec![ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::Boolean(false, None)],
                children: None,
                span: None,
            }]);
        assert_eq!(
            ScgiConfiguration::from_http_ctx(&make_ctx(disabled))
                .expect("expected SCGI configuration")
                .x_accel_redirect,
            AccelRedirectPolicy::Disabled
        );

        let prefixes =
            make_scgi_block_with_x_accel_redirect(vec![ServerConfigurationDirectiveEntry {
                args: vec![
                    ServerConfigurationValue::String("/protected".to_string(), None),
                    ServerConfigurationValue::String("@fallback".to_string(), None),
                ],
                children: None,
                span: None,
            }]);
        assert_eq!(
            ScgiConfiguration::from_http_ctx(&make_ctx(prefixes))
                .expect("expected SCGI configuration")
                .x_accel_redirect,
            AccelRedirectPolicy::AllowPrefixes(vec![
                "/protected".to_string(),
                "@fallback".to_string(),
            ])
        );
    }
}
