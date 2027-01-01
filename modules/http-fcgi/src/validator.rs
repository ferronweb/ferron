use ferron_core::config::validator::{entry_span, ConfigurationValidationError};
use ferron_core::config::ServerConfigurationValue;

pub struct FcgiConfigurationValidator;

impl ferron_core::config::validator::ConfigurationValidator for FcgiConfigurationValidator {
    fn validate_block(
        &self,
        config: &ferron_core::config::ServerConfigurationBlock,
        ctx: &mut ferron_core::config::validator::ConfigurationValidatorContext,
    ) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
        let is_global = ctx.is_global;
        let used_directives = &mut ctx.used_directives;
        if is_global {
            if let Some(directives) = config.directives.get(stringify!(fcgi_concurrent_conns)) {
                used_directives.insert(stringify!(fcgi_concurrent_conns).to_string());
                for directive in directives {
                    if directive.args.len() != 1 {
                        return Err(ConfigurationValidationError::from(format!(
                            "Invalid directive '{}': expected {} argument(s), got {}",
                            stringify!(fcgi_concurrent_conns),
                            1,
                            directive.args.len()
                        ))
                        .with_span(entry_span(directive)));
                    }
                    if !matches!(directive.args[0], ServerConfigurationValue::Number(n,_) if n > 0)
                        && !matches!(
                            directive.args[0],
                            ServerConfigurationValue::Boolean(false, _)
                        )
                    {
                        return Err(ConfigurationValidationError::from(format!(
                            "Invalid directive '{}': invalid type",
                            stringify!(fcgi_concurrent_conns)
                        ))
                        .with_span(entry_span(directive)));
                    }
                }
            };
        }

        ferron_core::validate_directive!(config, used_directives, fcgi, optional args(1) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::Boolean(_, _)], {
            let mut sub = std::collections::HashSet::new();
            ferron_core::validate_nested!(fcgi, used(sub), backend, args(1) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)]);
            ferron_core::validate_nested!(fcgi, used(sub), extension, args(*) => [ServerConfigurationValue::String(_, _)]);
            ferron_core::validate_nested!(fcgi, used(sub), environment, args(2) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _), ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)]);
            ferron_core::validate_nested!(fcgi, used(sub), pass, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
            ferron_core::validate_nested!(fcgi, used(sub), keepalive, optional args(1) => [ServerConfigurationValue::Boolean(_, _)] | args(0) => [ServerConfigurationValue::Boolean(_, _)]);
            ferron_http::accel_redirect::validate_x_accel_redirect_directive(fcgi, &mut sub)?;
            ferron_core::check_unused_subdirectives!(fcgi, sub, &mut ctx.diagnostics, ctx.scope.clone());
        });

        ferron_core::validate_directive!(config, used_directives, fcgi_php, args(1) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::Boolean(false, _)], {});

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;

    use ferron_core::config::validator::{ConfigurationValidator, ConfigurationValidatorContext};
    use ferron_core::config::{
        ServerConfigurationBlock, ServerConfigurationDirectiveEntry, ServerConfigurationValue,
    };
    use rustc_hash::FxHashMap;

    use super::FcgiConfigurationValidator;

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

    fn make_fcgi_block(x_accel_args: Vec<ServerConfigurationValue>) -> ServerConfigurationBlock {
        let mut sub = FxHashMap::default();
        sub.insert(
            "backend".to_string(),
            vec![ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::String(
                    "tcp://127.0.0.1:9000".to_string(),
                    None,
                )],
                children: None,
                span: None,
            }],
        );
        sub.insert(
            "x_accel_redirect".to_string(),
            vec![ServerConfigurationDirectiveEntry {
                args: x_accel_args,
                children: None,
                span: None,
            }],
        );
        let mut directives = FxHashMap::default();
        directives.insert(
            "fcgi".to_string(),
            vec![ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::Boolean(true, None)],
                children: Some(ServerConfigurationBlock {
                    directives: Arc::new(sub),
                    matchers: FxHashMap::default(),
                    span: None,
                }),
                span: None,
            }],
        );
        ServerConfigurationBlock {
            directives: Arc::new(directives),
            matchers: FxHashMap::default(),
            span: None,
        }
    }

    #[test]
    fn validator_accepts_valid_x_accel_redirect_forms() {
        let validator = FcgiConfigurationValidator;
        let cases = vec![
            vec![],
            vec![ServerConfigurationValue::Boolean(true, None)],
            vec![ServerConfigurationValue::Boolean(false, None)],
            vec![ServerConfigurationValue::String(
                "/protected".to_string(),
                None,
            )],
            vec![
                ServerConfigurationValue::String("/protected".to_string(), None),
                ServerConfigurationValue::String("@downloads".to_string(), None),
            ],
        ];

        for args in cases {
            let block = make_fcgi_block(args);
            let mut ctx = make_validator_ctx();
            assert!(validator.validate_block(&block, &mut ctx).is_ok());
            assert!(ctx.diagnostics.is_empty());
        }
    }

    #[test]
    fn validator_rejects_invalid_x_accel_redirect_prefixes() {
        let validator = FcgiConfigurationValidator;
        let cases = vec![
            vec![ServerConfigurationValue::String(
                "relative/path".to_string(),
                None,
            )],
            vec![ServerConfigurationValue::String(
                "/protected?query=1".to_string(),
                None,
            )],
            vec![ServerConfigurationValue::String("@".to_string(), None)],
            vec![ServerConfigurationValue::String(
                "@bad/name".to_string(),
                None,
            )],
            vec![ServerConfigurationValue::Number(123, None)],
        ];

        for args in cases {
            let block = make_fcgi_block(args);
            let mut ctx = make_validator_ctx();
            assert!(validator.validate_block(&block, &mut ctx).is_err());
        }
    }
}
