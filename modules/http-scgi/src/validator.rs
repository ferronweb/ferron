use ferron_core::config::ServerConfigurationValue;

pub struct ScgiConfigurationValidator;

impl ferron_core::config::validator::ConfigurationValidator for ScgiConfigurationValidator {
    fn validate_block(
        &self,
        config: &ferron_core::config::ServerConfigurationBlock,
        ctx: &mut ferron_core::config::validator::ConfigurationValidatorContext,
    ) -> Result<(), ferron_core::config::validator::ConfigurationValidationError> {
        let used_directives = &mut ctx.used_directives;
        ferron_core::validate_directive!(config, used_directives, scgi, optional args(1) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::Boolean(_, _)], {
            let mut sub = std::collections::HashSet::new();
            ferron_core::validate_nested!(scgi, used(sub), backend, args(1) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)]);
            ferron_core::validate_nested!(scgi, used(sub), environment, args(2) => [ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _), ServerConfigurationValue::String(_, _) | ServerConfigurationValue::InterpolatedString(_, _)]);
            ferron_http::accel_redirect::validate_x_accel_redirect_directive(scgi, &mut sub)?;
            ferron_core::check_unused_subdirectives!(scgi, sub, &mut ctx.diagnostics, ctx.scope.clone());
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

    use super::*;

    fn make_scgi_config(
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

    #[test]
    fn accepts_valid_x_accel_redirect_forms() {
        let valid_cases = vec![
            vec![],
            vec![ServerConfigurationDirectiveEntry {
                args: vec![],
                children: None,
                span: None,
            }],
            vec![ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::Boolean(false, None)],
                children: None,
                span: None,
            }],
            vec![ServerConfigurationDirectiveEntry {
                args: vec![ServerConfigurationValue::Boolean(true, None)],
                children: None,
                span: None,
            }],
            vec![ServerConfigurationDirectiveEntry {
                args: vec![
                    ServerConfigurationValue::String("/protected".to_string(), None),
                    ServerConfigurationValue::String("@fallback".to_string(), None),
                ],
                children: None,
                span: None,
            }],
        ];

        for entries in valid_cases {
            let config = make_scgi_config(entries);
            let mut ctx = make_validator_ctx();
            assert!(ScgiConfigurationValidator
                .validate_block(&config, &mut ctx)
                .is_ok());
            assert!(ctx.diagnostics.is_empty());
        }
    }

    #[test]
    fn rejects_invalid_x_accel_redirect_prefixes() {
        let invalid_cases = vec![
            vec![ServerConfigurationValue::String(
                "protected".to_string(),
                None,
            )],
            vec![ServerConfigurationValue::String(
                "/protected?a=1".to_string(),
                None,
            )],
            vec![ServerConfigurationValue::String("@".to_string(), None)],
            vec![
                ServerConfigurationValue::Boolean(true, None),
                ServerConfigurationValue::String("/protected".to_string(), None),
            ],
        ];

        for args in invalid_cases {
            let config = make_scgi_config(vec![ServerConfigurationDirectiveEntry {
                args,
                children: None,
                span: None,
            }]);
            let mut ctx = make_validator_ctx();
            assert!(ScgiConfigurationValidator
                .validate_block(&config, &mut ctx)
                .is_err());
        }
    }
}
