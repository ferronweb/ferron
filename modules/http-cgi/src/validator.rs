use ferron_core::config::validator::{entry_span, ConfigurationValidationError};
use ferron_core::config::ServerConfigurationValue;

pub struct CgiConfigurationValidator;

impl ferron_core::config::validator::ConfigurationValidator for CgiConfigurationValidator {
    fn validate_block(
        &self,
        config: &ferron_core::config::ServerConfigurationBlock,
        ctx: &mut ferron_core::config::validator::ConfigurationValidatorContext,
    ) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
        let used_directives = &mut ctx.used_directives;
        ferron_core::validate_directive!(config, used_directives, cgi, optional args(1) => [ServerConfigurationValue::Boolean(_, _)], {
            let mut sub = std::collections::HashSet::new();
            ferron_core::validate_nested!(cgi, used(sub), extension, args(*) => [ServerConfigurationValue::String(_, _)]);

            // Manual validation of `interpreter` subdirective...
            if let Some(directives) = cgi.directives.get(stringify!(interpreter)) {
                sub.insert(stringify!(interpreter).to_string());
                for directive in directives {
                    if directive.args.len() < 2 {
                        return Err(ConfigurationValidationError::from(format!(
                            "Invalid directive '{}': 'interpreter' subdirective requires at least two arguments",
                            stringify!(cgi)
                        )).with_span(entry_span(directive)));
                    }

                    let mut strings_only = true;
                    for arg in directive.args.iter() {
                        if !matches!(arg, ServerConfigurationValue::String(_, _)) {
                            strings_only = false;
                            break;
                        }
                    }
                    if !strings_only {
                        if !matches!(directive.args[0], ServerConfigurationValue::String(_, _))
                        {
                            return Err(ConfigurationValidationError::from(format!(
                                "Invalid directive '{}': invalid type for '{}' subdirective at position {}",
                                stringify!(cgi),
                                stringify!(interpreter),
                                0
                            )).with_span(entry_span(directive)));
                        }
                        if !matches!(
                            directive.args[1],
                            ServerConfigurationValue::Boolean(false, _)
                        )
                        {
                            return Err(ConfigurationValidationError::from(format!(
                                "Invalid directive '{}': invalid type for '{}' subdirective at position {}",
                                stringify!(cgi),
                                stringify!(interpreter),
                                1
                            )).with_span(entry_span(directive)));
                        };
                    }
                }
            };

            ferron_core::validate_nested!(cgi, used(sub), environment, args(2) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _), ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)]);
            ferron_http::accel_redirect::validate_x_accel_redirect_directive(cgi, &mut sub)?;
            ferron_core::check_unused_subdirectives!(cgi, sub, &mut ctx.diagnostics, ctx.scope.clone());
        });

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;

    use ferron_core::config::validator::{ConfigurationValidator, ConfigurationValidatorContext};
    use ferron_core::config::{ServerConfigurationBlock, ServerConfigurationDirectiveEntry};
    use rustc_hash::FxHashMap;

    use super::*;

    #[allow(clippy::arc_with_non_send_sync)]
    fn validate_cgi_x_accel_redirect(
        args: Vec<ServerConfigurationValue>,
    ) -> Result<ConfigurationValidatorContext, ConfigurationValidationError> {
        let mut child_directives = FxHashMap::default();
        child_directives.insert(
            "x_accel_redirect".to_string(),
            vec![ServerConfigurationDirectiveEntry {
                args,
                children: None,
                span: None,
            }],
        );
        let children = ServerConfigurationBlock {
            directives: Arc::new(child_directives),
            matchers: FxHashMap::default(),
            span: None,
        };
        let mut directives = FxHashMap::default();
        directives.insert(
            "cgi".to_string(),
            vec![ServerConfigurationDirectiveEntry {
                args: vec![],
                children: Some(children),
                span: None,
            }],
        );
        let block = ServerConfigurationBlock {
            directives: Arc::new(directives),
            matchers: FxHashMap::default(),
            span: None,
        };
        let mut ctx = ConfigurationValidatorContext {
            used_directives: HashSet::new(),
            is_global: false,
            scoped_validators: Arc::new(HashMap::new()),
            diagnostics: Vec::new(),
            scope: None,
        };
        CgiConfigurationValidator.validate_block(&block, &mut ctx)?;
        Ok(ctx)
    }

    #[test]
    fn accepts_valid_x_accel_redirect_forms() {
        let valid_cases = vec![
            vec![],
            vec![ServerConfigurationValue::Boolean(true, None)],
            vec![ServerConfigurationValue::Boolean(false, None)],
            vec![ServerConfigurationValue::String(
                "/protected".to_string(),
                None,
            )],
            vec![
                ServerConfigurationValue::String("/protected/files".to_string(), None),
                ServerConfigurationValue::String("@downloads".to_string(), None),
            ],
        ];
        for args in valid_cases {
            let ctx = validate_cgi_x_accel_redirect(args)
                .expect("expected valid x_accel_redirect directive");
            assert!(ctx.diagnostics.is_empty());
        }
    }

    #[test]
    fn rejects_invalid_x_accel_redirect_prefixes() {
        let invalid_cases = vec![
            vec![ServerConfigurationValue::String(
                "relative".to_string(),
                None,
            )],
            vec![ServerConfigurationValue::String(
                "/protected?a=1".to_string(),
                None,
            )],
            vec![ServerConfigurationValue::String("@".to_string(), None)],
            vec![ServerConfigurationValue::String(
                "@bad/name".to_string(),
                None,
            )],
            vec![ServerConfigurationValue::String(
                " /protected".to_string(),
                None,
            )],
            vec![
                ServerConfigurationValue::Boolean(true, None),
                ServerConfigurationValue::String("/protected".to_string(), None),
            ],
        ];
        for args in invalid_cases {
            assert!(validate_cgi_x_accel_redirect(args).is_err());
        }
    }
}
