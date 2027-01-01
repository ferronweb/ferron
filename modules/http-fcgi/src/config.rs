use std::collections::{HashMap, HashSet};

use ferron_core::config::ServerConfigurationDirectiveEntry;
use ferron_http::accel_redirect::{parse_accel_redirect_policy, AccelRedirectPolicy};
use ferron_http::HttpContext;

/*
  fcgi {
    backend "tcp://127.0.0.1:4000/"
    environment "A" "B"
    pass true
    keepalive false
  }
*/

pub struct FcgiConfiguration {
    pub extensions: HashSet<String>,
    pub backend_server: String,
    pub environment: HashMap<String, String>,
    pub pass: bool,
    pub keepalive: bool,
    pub local_limit: Option<usize>,
    pub x_accel_redirect: AccelRedirectPolicy,
}

impl FcgiConfiguration {
    fn from_config_entry(
        cgi_config: &ServerConfigurationDirectiveEntry,
        is_fcgi_php: bool,
        ctx: &HttpContext,
    ) -> Option<Self> {
        let mut backend_server = cgi_config
            .get_value()
            .and_then(|v| v.as_string_with_interpolations(ctx));
        if backend_server.is_none() && !cgi_config.get_flag() {
            return None;
        }
        let Some(cgi_children) = cgi_config.children.as_ref() else {
            return Some(FcgiConfiguration {
                extensions: if is_fcgi_php {
                    HashSet::from([".php".into()])
                } else {
                    HashSet::new()
                },
                backend_server: backend_server?,
                environment: HashMap::new(),
                local_limit: None,
                pass: !is_fcgi_php,
                keepalive: false,
                x_accel_redirect: AccelRedirectPolicy::AnyConfigured,
            });
        };

        if backend_server.is_none() {
            backend_server = cgi_children
                .get_value("backend")
                .and_then(|v| v.as_string_with_interpolations(ctx));
        }

        let mut local_limit = None;
        if let Some(limit_entries) = cgi_children.directives.get("limit") {
            if let Some(entry) = limit_entries.first() {
                if entry.args.len() == 1 {
                    if let Some(limit) = entry.args[0].as_number() {
                        local_limit = Some(limit as usize);
                    }
                }
            }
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

        let mut extensions = HashSet::new();
        if is_fcgi_php {
            extensions.insert(".php".into());
        } else if let Some(entries) = cgi_children.directives.get("extension") {
            for entry in entries {
                for arg in &entry.args {
                    if let Some(extension) = arg.as_str() {
                        extensions.insert(extension.to_lowercase());
                    }
                }
            }
        }

        let pass = if is_fcgi_php {
            false
        } else {
            cgi_children
                .directives
                .get("pass")
                .and_then(|e| e.first())
                .is_none_or(|e| e.get_flag())
        };
        let keepalive = cgi_children.get_flag("keepalive");
        let x_accel_redirect = parse_accel_redirect_policy(cgi_children);

        Some(FcgiConfiguration {
            extensions,
            backend_server: backend_server?,
            environment,
            local_limit,
            pass,
            keepalive,
            x_accel_redirect,
        })
    }

    pub fn from_http_ctx(ctx: &HttpContext) -> Vec<Self> {
        let mut result = Vec::new();
        for entry in ctx.configuration.get_entries("fcgi_php", false) {
            if let Some(config) = Self::from_config_entry(entry, true, ctx) {
                result.push(config);
            }
        }
        for entry in ctx.configuration.get_entries("fcgi", false) {
            if let Some(config) = Self::from_config_entry(entry, false, ctx) {
                result.push(config);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ferron_core::config::{
        ServerConfigurationBlock, ServerConfigurationDirectiveEntry, ServerConfigurationValue,
    };
    use rustc_hash::FxHashMap;

    use super::*;

    fn make_entry(
        args: Vec<ServerConfigurationValue>,
        children: Option<ServerConfigurationBlock>,
    ) -> ServerConfigurationDirectiveEntry {
        ServerConfigurationDirectiveEntry {
            args,
            children,
            span: None,
        }
    }

    fn make_block(
        directives: FxHashMap<String, Vec<ServerConfigurationDirectiveEntry>>,
    ) -> ServerConfigurationBlock {
        ServerConfigurationBlock {
            directives: Arc::new(directives),
            matchers: FxHashMap::default(),
            span: None,
        }
    }

    fn parse_first_fcgi(entry: ServerConfigurationDirectiveEntry) -> FcgiConfiguration {
        let mut directives = FxHashMap::default();
        directives.insert("fcgi".to_string(), vec![entry]);
        let mut ctx = HttpContext::default();
        ctx.configuration
            .add_layer(Arc::new(make_block(directives)));
        let mut configs = FcgiConfiguration::from_http_ctx(&ctx);
        assert_eq!(configs.len(), 1);
        configs.remove(0)
    }

    #[test]
    fn parses_x_accel_redirect_defaults_without_children() {
        let config = parse_first_fcgi(make_entry(
            vec![ServerConfigurationValue::String(
                "tcp://127.0.0.1:9000".to_string(),
                None,
            )],
            None,
        ));
        assert_eq!(config.x_accel_redirect, AccelRedirectPolicy::AnyConfigured);
    }

    #[test]
    fn parses_x_accel_redirect_defaults_when_omitted_in_block() {
        let mut sub = FxHashMap::default();
        sub.insert(
            "backend".to_string(),
            vec![make_entry(
                vec![ServerConfigurationValue::String(
                    "tcp://127.0.0.1:9000".to_string(),
                    None,
                )],
                None,
            )],
        );
        let config = parse_first_fcgi(make_entry(
            vec![ServerConfigurationValue::Boolean(true, None)],
            Some(make_block(sub)),
        ));
        assert_eq!(config.x_accel_redirect, AccelRedirectPolicy::AnyConfigured);
    }

    #[test]
    fn parses_x_accel_redirect_disabled() {
        let mut sub = FxHashMap::default();
        sub.insert(
            "backend".to_string(),
            vec![make_entry(
                vec![ServerConfigurationValue::String(
                    "tcp://127.0.0.1:9000".to_string(),
                    None,
                )],
                None,
            )],
        );
        sub.insert(
            "x_accel_redirect".to_string(),
            vec![make_entry(
                vec![ServerConfigurationValue::Boolean(false, None)],
                None,
            )],
        );
        let config = parse_first_fcgi(make_entry(
            vec![ServerConfigurationValue::Boolean(true, None)],
            Some(make_block(sub)),
        ));
        assert_eq!(config.x_accel_redirect, AccelRedirectPolicy::Disabled);
    }

    #[test]
    fn parses_x_accel_redirect_allow_prefixes() {
        let mut sub = FxHashMap::default();
        sub.insert(
            "backend".to_string(),
            vec![make_entry(
                vec![ServerConfigurationValue::String(
                    "tcp://127.0.0.1:9000".to_string(),
                    None,
                )],
                None,
            )],
        );
        sub.insert(
            "x_accel_redirect".to_string(),
            vec![make_entry(
                vec![
                    ServerConfigurationValue::String("/protected".to_string(), None),
                    ServerConfigurationValue::String("@downloads".to_string(), None),
                ],
                None,
            )],
        );
        let config = parse_first_fcgi(make_entry(
            vec![ServerConfigurationValue::Boolean(true, None)],
            Some(make_block(sub)),
        ));
        assert_eq!(
            config.x_accel_redirect,
            AccelRedirectPolicy::AllowPrefixes(vec![
                "/protected".to_string(),
                "@downloads".to_string(),
            ])
        );
    }
}
