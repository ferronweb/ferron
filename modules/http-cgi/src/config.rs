use std::collections::{HashMap, HashSet};

use ferron_http::accel_redirect::{parse_accel_redirect_policy, AccelRedirectPolicy};
use ferron_http::HttpContext;

/*
  cgi {
    extension ".php"
    interpreter ".php" php-cgi ...
    # or interprerter ".php" false
    environment "A" "B"
    x_accel_redirect "/protected"
  }
*/

pub struct CgiConfiguration {
    pub additional_extensions: HashSet<String>,
    pub interpreters: HashMap<String, Option<Vec<String>>>,
    pub environment: HashMap<String, String>,
    pub x_accel_redirect: AccelRedirectPolicy,
}

impl CgiConfiguration {
    pub fn from_http_ctx(ctx: &HttpContext) -> Option<Self> {
        let cgi_config = ctx.configuration.get_entry("cgi", false)?;
        if !cgi_config.get_flag() {
            return None;
        }
        let Some(cgi_children) = cgi_config.children.as_ref() else {
            return Some(CgiConfiguration {
                additional_extensions: HashSet::new(),
                interpreters: HashMap::new(),
                environment: HashMap::new(),
                x_accel_redirect: AccelRedirectPolicy::AnyConfigured,
            });
        };

        let mut additional_extensions = HashSet::new();
        if let Some(entries) = cgi_children.directives.get("extension") {
            for entry in entries {
                for arg in &entry.args {
                    if let Some(extension) = arg.as_str() {
                        additional_extensions.insert(extension.to_lowercase());
                    }
                }
            }
        }

        let mut interpreters = HashMap::new();
        if let Some(entries) = cgi_children.directives.get("interpreter") {
            for entry in entries {
                let mut args_iter = entry.args.iter();
                if let Some(extension) = args_iter.next().and_then(|v| v.as_str()) {
                    let mut interpeter_args = Vec::new();
                    for arg in args_iter {
                        if arg.as_boolean() == Some(false) {
                            interpeter_args.clear();
                            break;
                        } else if let Some(arg) = arg.as_str() {
                            interpeter_args.push(arg.to_string());
                        }
                    }

                    interpreters.insert(
                        extension.to_string(),
                        if !interpeter_args.is_empty() {
                            Some(interpeter_args)
                        } else {
                            None
                        },
                    );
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

        let x_accel_redirect = parse_accel_redirect_policy(cgi_children);

        Some(CgiConfiguration {
            additional_extensions,
            interpreters,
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
    use rustc_hash::FxHashMap;

    use super::*;

    fn ctx_with_cgi_entry(entry: ServerConfigurationDirectiveEntry) -> HttpContext {
        let mut directives = FxHashMap::default();
        directives.insert("cgi".to_string(), vec![entry]);
        let block = ServerConfigurationBlock {
            directives: Arc::new(directives),
            matchers: FxHashMap::default(),
            span: None,
        };
        let mut ctx = HttpContext::default();
        ctx.configuration.add_layer(Arc::new(block));
        ctx
    }

    fn ctx_with_x_accel_redirect_entries(
        entries: Vec<ServerConfigurationDirectiveEntry>,
    ) -> HttpContext {
        let mut child_directives = FxHashMap::default();
        child_directives.insert("x_accel_redirect".to_string(), entries);
        let children = ServerConfigurationBlock {
            directives: Arc::new(child_directives),
            matchers: FxHashMap::default(),
            span: None,
        };
        ctx_with_cgi_entry(ServerConfigurationDirectiveEntry {
            args: vec![],
            children: Some(children),
            span: None,
        })
    }

    #[test]
    fn defaults_x_accel_redirect_to_any_configured() {
        let no_block_ctx = ctx_with_cgi_entry(ServerConfigurationDirectiveEntry {
            args: vec![ServerConfigurationValue::Boolean(true, None)],
            children: None,
            span: None,
        });
        let config = CgiConfiguration::from_http_ctx(&no_block_ctx).expect("cgi config expected");
        assert_eq!(config.x_accel_redirect, AccelRedirectPolicy::AnyConfigured);

        let empty_block = ServerConfigurationBlock {
            directives: Arc::new(FxHashMap::default()),
            matchers: FxHashMap::default(),
            span: None,
        };
        let empty_block_ctx = ctx_with_cgi_entry(ServerConfigurationDirectiveEntry {
            args: vec![],
            children: Some(empty_block),
            span: None,
        });
        let config =
            CgiConfiguration::from_http_ctx(&empty_block_ctx).expect("cgi config expected");
        assert_eq!(config.x_accel_redirect, AccelRedirectPolicy::AnyConfigured);
    }

    #[test]
    fn parses_x_accel_redirect_policy_variants() {
        let disabled_ctx =
            ctx_with_x_accel_redirect_entries(vec![ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::Boolean(false, None)],
                children: None,
                span: None,
            }]);
        let config = CgiConfiguration::from_http_ctx(&disabled_ctx).expect("cgi config expected");
        assert_eq!(config.x_accel_redirect, AccelRedirectPolicy::Disabled);

        let enabled_ctx =
            ctx_with_x_accel_redirect_entries(vec![ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::Boolean(true, None)],
                children: None,
                span: None,
            }]);
        let config = CgiConfiguration::from_http_ctx(&enabled_ctx).expect("cgi config expected");
        assert_eq!(config.x_accel_redirect, AccelRedirectPolicy::AnyConfigured);

        let prefixes_ctx = ctx_with_x_accel_redirect_entries(vec![
            ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::String(
                    "/protected".to_string(),
                    None,
                )],
                children: None,
                span: None,
            },
            ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::String(
                    "@downloads".to_string(),
                    None,
                )],
                children: None,
                span: None,
            },
        ]);
        let config = CgiConfiguration::from_http_ctx(&prefixes_ctx).expect("cgi config expected");
        assert_eq!(
            config.x_accel_redirect,
            AccelRedirectPolicy::AllowPrefixes(vec![
                "/protected".to_string(),
                "@downloads".to_string(),
            ])
        );
    }
}
