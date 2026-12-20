use std::collections::{HashMap, VecDeque};

use crate::read_kdl::read_kdl_file;

const LETS_ENCRYPT_PRODUCTION: &str = "https://acme-v02.api.letsencrypt.org/directory";
const LETS_ENCRYPT_STAGING: &str = "https://acme-staging-v02.api.letsencrypt.org/directory";

/// Migration diagnostics for Ferron 2 to Ferron 3 conversion
#[derive(Debug, Clone, Default)]
pub struct MigrationDiagnostics {
    pub warnings: Vec<String>,
    pub todos: Vec<String>,
}

impl MigrationDiagnostics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn warn(&mut self, msg: impl Into<String>) {
        self.warnings.push(msg.into());
    }

    pub fn todo(&mut self, msg: impl Into<String>) {
        self.todos.push(msg.into());
    }
}

pub fn translate(
    doc: &kdlite::dom::Document<'static>,
    snippets: &mut HashMap<String, kdlite::dom::Document<'static>>,
    diagnostics: &mut MigrationDiagnostics,
) -> Result<ferronconf::Config, anyhow::Error> {
    let mut config = ferronconf::Config {
        trailing_comments: HashMap::new(),
        blank_lines_before: HashMap::new(),
        statements: vec![],
    };

    for node in &doc.nodes {
        match node.name() {
            "include" => {
                let value = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::String(value) => Some(value),
                        _ => None,
                    })
                    .ok_or(anyhow::anyhow!("include node must have a value"))?;
                let glob_found = glob::glob(value)
                    .map_err(|e| anyhow::anyhow!("can't parse glob pattern: {}", e))?;
                for path in glob_found {
                    let kdl_document = read_kdl_file(
                        path.map_err(|e| anyhow::anyhow!("can't read file: {}", e))?
                            .as_path(),
                    )
                    .map_err(|e| anyhow::anyhow!("can't parse kdl file: {}", e))?;
                    config
                        .statements
                        .extend(translate(&kdl_document, snippets, diagnostics)?.statements);
                }
            }
            "snippet" => {
                let value = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::String(value) => Some(value),
                        _ => None,
                    })
                    .ok_or(anyhow::anyhow!("snippet node must have a value"))?;
                if let Some(kdl_document) = node.children.clone() {
                    snippets.insert(value.to_string(), kdl_document);
                }
            }
            "use" => {
                let value = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::String(value) => Some(value),
                        _ => None,
                    })
                    .ok_or(anyhow::anyhow!("snippet node must have a value"))?;
                if let Some(snippet) = snippets.get(&value.to_string()).cloned() {
                    config
                        .statements
                        .extend(translate(&snippet, snippets, diagnostics)?.statements);
                } else {
                    return Err(anyhow::anyhow!("snippet not found: {}", value));
                }
            }
            block_scope => {
                let block = process_block(
                    node.children
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("block node must have children"))?,
                    snippets,
                    diagnostics,
                )?;

                let stmt = if block_scope == "globals" {
                    ferronconf::Statement::GlobalBlock(block)
                } else {
                    ferronconf::Statement::HostBlock(ferronconf::HostBlock {
                        trailing_comment: None,
                        hosts: block_scope
                            .split(",")
                            .map(|scope| {
                                let host_port = scope.rsplit_once(':').and_then(|(host, port)| {
                                    port.parse::<u16>().ok().map(|port| (host, port))
                                });
                                ferronconf::HostPattern {
                                    labels: {
                                        let host = host_port.map(|(host, _)| host).unwrap_or(scope);
                                        if host == "*" || host.is_empty() {
                                            ferronconf::HostLabels::Wildcard
                                        } else if let Ok(ip) = host.parse::<std::net::IpAddr>() {
                                            ferronconf::HostLabels::IpAddr(ip)
                                        } else {
                                            ferronconf::HostLabels::Hostname(
                                                host.trim_matches('.')
                                                    .split('.')
                                                    .map(ToString::to_string)
                                                    .collect::<Vec<_>>(),
                                            )
                                        }
                                    },
                                    port: host_port.map(|(_, port)| port),
                                    protocol: None, // Implicit default "http"
                                    span: ferronconf::Span { line: 0, column: 0 },
                                }
                            })
                            .collect::<Vec<_>>(),
                        block,
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                };
                config.statements.push(stmt);
            }
        }
    }

    Ok(config)
}

/// Process a block and translate to Ferron 3 configuration
pub fn process_block(
    block: &kdlite::dom::Document<'static>,
    snippets: &HashMap<String, kdlite::dom::Document<'static>>,
    diagnostics: &mut MigrationDiagnostics,
) -> Result<ferronconf::Block, anyhow::Error> {
    let mut statements = Vec::new();
    let mut nested_directives: HashMap<String, ferronconf::Block> = HashMap::new();
    let mut date_format: Option<String> = None; // `log_date_format`

    // `log`
    let mut observability_log: ferronconf::Block = ferronconf::Block {
        trailing_comments: HashMap::new(),
        blank_lines_before: HashMap::new(),
        statements: vec![],
        span: ferronconf::Span { line: 0, column: 0 },
    };
    // `error_log`
    let mut observability_error_log: ferronconf::Block = ferronconf::Block {
        trailing_comments: HashMap::new(),
        blank_lines_before: HashMap::new(),
        statements: vec![],
        span: ferronconf::Span { line: 0, column: 0 },
    };
    // `otlp`
    let mut observability_otlp: ferronconf::Block = ferronconf::Block {
        trailing_comments: HashMap::new(),
        blank_lines_before: HashMap::new(),
        statements: vec![],
        span: ferronconf::Span { line: 0, column: 0 },
    };

    for node in &block.nodes {
        match node.name() {
            // Security & TLS
            "tls" => {
                let cert = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let key = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });

                let mut tls_block = ferronconf::Block {
                    trailing_comments: HashMap::new(),
                    blank_lines_before: HashMap::new(),
                    statements: vec![],
                    span: ferronconf::Span { line: 0, column: 0 },
                };
                if let (Some(cert), Some(key)) = (cert, key) {
                    tls_block.statements.push(ferronconf::Statement::Directive(
                        ferronconf::Directive {
                            trailing_comment: None,
                            name: "provider".to_string(),
                            args: vec![ferronconf::Value::String(
                                "manual".to_string(),
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        },
                    ));
                    tls_block.statements.push(ferronconf::Statement::Directive(
                        ferronconf::Directive {
                            trailing_comment: None,
                            name: "cert".to_string(),
                            args: vec![ferronconf::Value::String(
                                cert,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        },
                    ));
                    tls_block.statements.push(ferronconf::Statement::Directive(
                        ferronconf::Directive {
                            trailing_comment: None,
                            name: "key".to_string(),
                            args: vec![ferronconf::Value::String(
                                key,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        },
                    ));
                }
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "tls".to_string(),
                    args: vec![],
                    block: Some(tls_block),
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "auto_tls" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                if enabled {
                    nested_directives
                        .entry("tls".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "provider".to_string(),
                            args: vec![ferronconf::Value::String(
                                "acme".to_string(),
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "auto_tls_contact" => {
                let contact = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(contact) = contact {
                    nested_directives
                        .entry("tls".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "contact".to_string(),
                            args: vec![ferronconf::Value::String(
                                contact,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "auto_tls_cache" => {
                let cache = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(cache) = cache {
                    nested_directives
                        .entry("tls".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "cache".to_string(),
                            args: vec![ferronconf::Value::String(
                                cache,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "auto_tls_letsencrypt_production" | "auto_tls_directory" => {
                let val = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    kdlite::dom::Value::Bool(b) => Some(if *b {
                        LETS_ENCRYPT_PRODUCTION.to_string()
                    } else {
                        LETS_ENCRYPT_STAGING.to_string()
                    }),
                    _ => None,
                });
                if let Some(val) = val {
                    nested_directives
                        .entry("tls".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "directory".to_string(),
                            args: vec![ferronconf::Value::String(
                                val,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "auto_tls_challenge" => {
                let challenge = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(challenge) = challenge {
                    nested_directives
                        .entry("tls".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "challenge".to_string(),
                            args: vec![ferronconf::Value::String(
                                challenge,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "auto_tls_no_verification"
            | "auto_tls_profile"
            | "auto_tls_on_demand"
            | "auto_tls_on_demand_ask"
            | "auto_tls_on_demand_ask_no_verification" => {
                let name = match node.name() {
                    "auto_tls_no_verification" => "no_verification",
                    "auto_tls_profile" => "profile",
                    "auto_tls_on_demand" => "on_demand",
                    "auto_tls_on_demand_ask" => "on_demand_ask",
                    "auto_tls_on_demand_ask_no_verification" => "on_demand_ask_no_verification",
                    _ => unreachable!(),
                };
                let val = node.entries.first().map(|e| match &e.value {
                    kdlite::dom::Value::String(s) => ferronconf::Value::String(
                        s.to_string(),
                        ferronconf::Span { line: 0, column: 0 },
                    ),
                    kdlite::dom::Value::Bool(b) => {
                        ferronconf::Value::Boolean(*b, ferronconf::Span { line: 0, column: 0 })
                    }
                    _ => ferronconf::Value::Boolean(true, ferronconf::Span { line: 0, column: 0 }),
                });
                if let Some(val) = val {
                    nested_directives
                        .entry("tls".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: name.to_string(),
                            args: vec![val],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "auto_tls_eab" => {
                let key_id = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let hmac = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let (Some(key_id), Some(hmac)) = (key_id, hmac) {
                    nested_directives
                        .entry("tls".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "eab".to_string(),
                            args: vec![
                                ferronconf::Value::String(
                                    key_id,
                                    ferronconf::Span { line: 0, column: 0 },
                                ),
                                ferronconf::Value::String(
                                    hmac,
                                    ferronconf::Span { line: 0, column: 0 },
                                ),
                            ],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "auto_tls_save_data" => {
                let cert = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let key = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let (Some(cert), Some(key)) = (cert, key) {
                    nested_directives
                        .entry("tls".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "save".to_string(),
                            args: vec![
                                ferronconf::Value::String(
                                    cert,
                                    ferronconf::Span { line: 0, column: 0 },
                                ),
                                ferronconf::Value::String(
                                    key,
                                    ferronconf::Span { line: 0, column: 0 },
                                ),
                            ],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "auto_tls_post_obtain_command" => {
                let cmd = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(cmd) = cmd {
                    nested_directives
                        .entry("tls".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "post_obtain_command".to_string(),
                            args: vec![ferronconf::Value::String(
                                cmd,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "tls_cipher_suite" | "tls_ecdh_curve" | "tls_min_version" | "tls_max_version" => {
                let val = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(val) = val {
                    let name = node
                        .name()
                        .strip_prefix("tls_")
                        .unwrap_or(node.name())
                        .to_string();
                    nested_directives
                        .entry("tls".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name,
                            args: vec![ferronconf::Value::String(
                                val,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "tls_client_certificate" => {
                let val = node.entries.first();
                if let Some(e) = val {
                    match &e.value {
                        kdlite::dom::Value::Bool(b) => {
                            nested_directives
                                .entry("tls".to_string())
                                .or_insert_with(|| ferronconf::Block {
                                    trailing_comments: HashMap::new(),
                                    blank_lines_before: HashMap::new(),
                                    statements: vec![],
                                    span: ferronconf::Span { line: 0, column: 0 },
                                })
                                .statements
                                .push(ferronconf::Statement::Directive(ferronconf::Directive {
                                    trailing_comment: None,
                                    name: "client_auth".to_string(),
                                    args: vec![ferronconf::Value::Boolean(
                                        *b,
                                        ferronconf::Span { line: 0, column: 0 },
                                    )],
                                    block: None,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                }));
                        }
                        kdlite::dom::Value::String(s) => {
                            nested_directives
                                .entry("tls".to_string())
                                .or_insert_with(|| ferronconf::Block {
                                    trailing_comments: HashMap::new(),
                                    blank_lines_before: HashMap::new(),
                                    statements: vec![],
                                    span: ferronconf::Span { line: 0, column: 0 },
                                })
                                .statements
                                .push(ferronconf::Statement::Directive(ferronconf::Directive {
                                    trailing_comment: None,
                                    name: "client_auth_ca".to_string(),
                                    args: vec![ferronconf::Value::String(
                                        s.to_string(),
                                        ferronconf::Span { line: 0, column: 0 },
                                    )],
                                    block: None,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                }));
                        }
                        _ => {}
                    }
                }
            }
            "ocsp_stapling" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                let mut ocsp_block = ferronconf::Block {
                    trailing_comments: HashMap::new(),
                    blank_lines_before: HashMap::new(),
                    statements: vec![],
                    span: ferronconf::Span { line: 0, column: 0 },
                };
                ocsp_block.statements.push(ferronconf::Statement::Directive(
                    ferronconf::Directive {
                        trailing_comment: None,
                        name: "enabled".to_string(),
                        args: vec![ferronconf::Value::Boolean(
                            enabled,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    },
                ));
                nested_directives
                    .entry("tls".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "ocsp".to_string(),
                        args: vec![],
                        block: Some(ocsp_block),
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "session_tickets" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                if enabled {
                    nested_directives
                        .entry("tls".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "ticket_keys".to_string(),
                            args: vec![],
                            block: Some(ferronconf::Block {
                                trailing_comments: HashMap::new(),
                                blank_lines_before: HashMap::new(),
                                statements: vec![],
                                span: ferronconf::Span { line: 0, column: 0 },
                            }),
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            // Application Backends
            "cgi" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                if enabled {
                    let cgi_block = ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    };
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "cgi".to_string(),
                        args: vec![],
                        block: Some(cgi_block),
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "cgi_extension" => {
                let extensions = node
                    .entries
                    .iter()
                    .filter_map(|e| match &e.value {
                        kdlite::dom::Value::String(s) => Some(s.to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                for ext in extensions {
                    nested_directives
                        .entry("cgi".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "extension".to_string(),
                            args: vec![ferronconf::Value::String(
                                ext,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "cgi_interpreter" => {
                let args = node
                    .entries
                    .iter()
                    .map(|e| match &e.value {
                        kdlite::dom::Value::String(s) => ferronconf::Value::String(
                            s.to_string(),
                            ferronconf::Span { line: 0, column: 0 },
                        ),
                        _ => ferronconf::Value::Boolean(
                            false,
                            ferronconf::Span { line: 0, column: 0 },
                        ),
                    })
                    .collect::<Vec<_>>();
                nested_directives
                    .entry("cgi".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "interpreter".to_string(),
                        args,
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "cgi_environment" => {
                let name = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let value = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let (Some(name), Some(value)) = (name, value) {
                    nested_directives
                        .entry(
                            node.name()
                                .strip_suffix("_environment")
                                .unwrap_or(node.name())
                                .to_string(),
                        )
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "environment".to_string(),
                            args: vec![
                                ferronconf::Value::String(
                                    name,
                                    ferronconf::Span { line: 0, column: 0 },
                                ),
                                ferronconf::Value::String(
                                    value,
                                    ferronconf::Span { line: 0, column: 0 },
                                ),
                            ],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                } else {
                    diagnostics.warn(format!(
                        "Directive '{}' was ignored because it is missing a name or value.",
                        node.name()
                    ));
                }
            }
            "scgi" => {
                let to = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(to) = to {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "scgi".to_string(),
                        args: vec![ferronconf::Value::String(
                            to,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "scgi_environment" => {
                let name = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let value = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let (Some(name), Some(value)) = (name, value) {
                    nested_directives
                        .entry(
                            node.name()
                                .strip_suffix("_environment")
                                .unwrap_or(node.name())
                                .to_string(),
                        )
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "environment".to_string(),
                            args: vec![
                                ferronconf::Value::String(
                                    name,
                                    ferronconf::Span { line: 0, column: 0 },
                                ),
                                ferronconf::Value::String(
                                    value,
                                    ferronconf::Span { line: 0, column: 0 },
                                ),
                            ],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                } else {
                    diagnostics.warn(format!(
                        "Directive '{}' was ignored because it is missing a name or value.",
                        node.name()
                    ));
                }
            }
            "fcgi" => {
                let to = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let pass = node
                    .entries
                    .iter()
                    .find(|e| e.key() == Some("pass"))
                    .is_none_or(|e| match &e.value {
                        kdlite::dom::Value::Bool(b) => *b,
                        _ => true,
                    });

                let mut fcgi_block = ferronconf::Block {
                    trailing_comments: HashMap::new(),
                    blank_lines_before: HashMap::new(),
                    statements: vec![],
                    span: ferronconf::Span { line: 0, column: 0 },
                };
                if let Some(to) = to {
                    fcgi_block.statements.push(ferronconf::Statement::Directive(
                        ferronconf::Directive {
                            trailing_comment: None,
                            name: "backend".to_string(),
                            args: vec![ferronconf::Value::String(
                                to,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        },
                    ));
                }
                fcgi_block.statements.push(ferronconf::Statement::Directive(
                    ferronconf::Directive {
                        trailing_comment: None,
                        name: "pass".to_string(),
                        args: vec![ferronconf::Value::Boolean(
                            pass,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    },
                ));

                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "fcgi".to_string(),
                    args: vec![],
                    block: Some(fcgi_block),
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "fcgi_php" => {
                let to = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(to) = to {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "fcgi_php".to_string(),
                        args: vec![ferronconf::Value::String(
                            to,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "fcgi_extension" => {
                let extensions = node
                    .entries
                    .iter()
                    .filter_map(|e| match &e.value {
                        kdlite::dom::Value::String(s) => Some(s.to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                for ext in extensions {
                    nested_directives
                        .entry("fcgi".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "extension".to_string(),
                            args: vec![ferronconf::Value::String(
                                ext,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "fcgi_environment" => {
                let name = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let value = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let (Some(name), Some(value)) = (name, value) {
                    nested_directives
                        .entry(
                            node.name()
                                .strip_suffix("_environment")
                                .unwrap_or(node.name())
                                .to_string(),
                        )
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "environment".to_string(),
                            args: vec![
                                ferronconf::Value::String(
                                    name,
                                    ferronconf::Span { line: 0, column: 0 },
                                ),
                                ferronconf::Value::String(
                                    value,
                                    ferronconf::Span { line: 0, column: 0 },
                                ),
                            ],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                } else {
                    diagnostics.warn(format!(
                        "Directive '{}' was ignored because it is missing a name or value.",
                        node.name()
                    ));
                }
            }
            "trust_x_forwarded_for" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                if enabled {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "client_ip_from_header".to_string(),
                        args: vec![ferronconf::Value::String(
                            "x-forwarded-for".to_string(),
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: Some(ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![ferronconf::Statement::Directive(
                                ferronconf::Directive {
                                    trailing_comment: None,
                                    name: "trusted_proxy".to_string(),
                                    args: vec![ferronconf::Value::String(
                                        "0.0.0.0/0".to_string(),
                                        ferronconf::Span { line: 0, column: 0 },
                                    )],
                                    block: None,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                },
                            )],
                            span: ferronconf::Span { line: 0, column: 0 },
                        }),
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "status" => {
                let code = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::Integer(i) => Some(*i as i64),
                        _ => None,
                    })
                    .ok_or_else(|| anyhow::anyhow!("status code must be an integer"))?;
                if code == 401 {
                    diagnostics.todo("Manual review recommended for 'status 401' (Basic Auth). Ferron 3 uses a different approach for authentication.");
                    diagnostics.warn("Directive 'status 401' was detected but automatic conversion is incomplete. Manual configuration is required.");
                    let mut basic_auth_block = ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    };

                    for entry in &node.entries[1..] {
                        if let Some(key) = entry.key() {
                            match key {
                                "realm" => {
                                    if let kdlite::dom::Value::String(s) = &entry.value {
                                        basic_auth_block.statements.push(
                                            ferronconf::Statement::Directive(
                                                ferronconf::Directive {
                                                    trailing_comment: None,
                                                    name: "realm".to_string(),
                                                    args: vec![ferronconf::Value::String(
                                                        s.to_string(),
                                                        ferronconf::Span { line: 0, column: 0 },
                                                    )],
                                                    block: None,
                                                    span: ferronconf::Span { line: 0, column: 0 },
                                                },
                                            ),
                                        );
                                    }
                                }
                                "brute_protection" => {
                                    if let kdlite::dom::Value::Bool(s) = &entry.value {
                                        basic_auth_block.statements.push(
                                            ferronconf::Statement::Directive(
                                                ferronconf::Directive {
                                                    trailing_comment: None,
                                                    name: "brute_force_protection".to_string(),
                                                    args: vec![ferronconf::Value::Boolean(
                                                        *s,
                                                        ferronconf::Span { line: 0, column: 0 },
                                                    )],
                                                    block: None,
                                                    span: ferronconf::Span { line: 0, column: 0 },
                                                },
                                            ),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                } else {
                    let mut status_block = ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    };

                    for entry in &node.entries[1..] {
                        if let Some(key) = entry.key() {
                            match key {
                                "url" => {
                                    if let kdlite::dom::Value::String(s) = &entry.value {
                                        status_block.statements.push(
                                            ferronconf::Statement::Directive(
                                                ferronconf::Directive {
                                                    trailing_comment: None,
                                                    name: "url".to_string(),
                                                    args: vec![ferronconf::Value::String(
                                                        s.to_string(),
                                                        ferronconf::Span { line: 0, column: 0 },
                                                    )],
                                                    block: None,
                                                    span: ferronconf::Span { line: 0, column: 0 },
                                                },
                                            ),
                                        );
                                    }
                                }
                                "regex" => {
                                    if let kdlite::dom::Value::String(s) = &entry.value {
                                        if is_backtracking_regex(s) {
                                            diagnostics.todo(
                                                "Directive 'status' may not work correctly, \
                                                as it uses backtracking regex syntax."
                                                    .to_string(),
                                            );
                                        }
                                        status_block.statements.push(
                                            ferronconf::Statement::Directive(
                                                ferronconf::Directive {
                                                    trailing_comment: None,
                                                    name: "regex".to_string(),
                                                    args: vec![ferronconf::Value::String(
                                                        s.to_string(),
                                                        ferronconf::Span { line: 0, column: 0 },
                                                    )],
                                                    block: None,
                                                    span: ferronconf::Span { line: 0, column: 0 },
                                                },
                                            ),
                                        );
                                    }
                                }
                                "body" => {
                                    if let kdlite::dom::Value::String(s) = &entry.value {
                                        status_block.statements.push(
                                            ferronconf::Statement::Directive(
                                                ferronconf::Directive {
                                                    trailing_comment: None,
                                                    name: "body".to_string(),
                                                    args: vec![ferronconf::Value::String(
                                                        s.to_string(),
                                                        ferronconf::Span { line: 0, column: 0 },
                                                    )],
                                                    block: None,
                                                    span: ferronconf::Span { line: 0, column: 0 },
                                                },
                                            ),
                                        );
                                    }
                                }
                                "location" => {
                                    if let kdlite::dom::Value::String(s) = &entry.value {
                                        status_block.statements.push(
                                            ferronconf::Statement::Directive(
                                                ferronconf::Directive {
                                                    trailing_comment: None,
                                                    name: "location".to_string(),
                                                    args: vec![
                                                    convert_placeholders_into_interpolated_strings(
                                                        s,
                                                        diagnostics,
                                                    ),
                                                ],
                                                    block: None,
                                                    span: ferronconf::Span { line: 0, column: 0 },
                                                },
                                            ),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }

                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "status".to_string(),
                        args: vec![ferronconf::Value::Integer(
                            code,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: Some(status_block),
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "user" => {
                let name = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let hash = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let (Some(name), Some(hash)) = (name, hash) {
                    nested_directives
                        .entry("basic_auth".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "users".to_string(),
                            args: vec![],
                            block: Some(ferronconf::Block {
                                trailing_comments: HashMap::new(),
                                blank_lines_before: HashMap::new(),
                                statements: vec![ferronconf::Statement::Directive(
                                    ferronconf::Directive {
                                        trailing_comment: None,
                                        name,
                                        args: vec![ferronconf::Value::String(
                                            hash,
                                            ferronconf::Span { line: 0, column: 0 },
                                        )],
                                        block: None,
                                        span: ferronconf::Span { line: 0, column: 0 },
                                    },
                                )],
                                span: ferronconf::Span { line: 0, column: 0 },
                            }),
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "block" => {
                let ips = node
                    .entries
                    .iter()
                    .filter_map(|e| match &e.value {
                        kdlite::dom::Value::String(s) => Some(s.to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                for ip in ips {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "block".to_string(),
                        args: vec![ferronconf::Value::String(
                            ip,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "allow" => {
                let ips = node
                    .entries
                    .iter()
                    .filter_map(|e| match &e.value {
                        kdlite::dom::Value::String(s) => Some(s.to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                for ip in ips {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "allow".to_string(),
                        args: vec![ferronconf::Value::String(
                            ip,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "abort" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "abort".to_string(),
                    args: vec![ferronconf::Value::Boolean(
                        enabled,
                        ferronconf::Span { line: 0, column: 0 },
                    )],
                    block: None,
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "limit" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                if !enabled {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "rate_limit".to_string(),
                        args: vec![ferronconf::Value::Boolean(
                            false,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                } else {
                    let rate: Option<f64> = node
                        .entries
                        .iter()
                        .find(|e| e.key() == Some("rate"))
                        .and_then(|e| match &e.value {
                            kdlite::dom::Value::Integer(i) => Some(*i as f64),
                            kdlite::dom::Value::Float(i) => Some(*i),
                            _ => None,
                        });
                    let burst: Option<f64> = node
                        .entries
                        .iter()
                        .find(|e| e.key() == Some("burst"))
                        .and_then(|e| match &e.value {
                            kdlite::dom::Value::Integer(i) => Some(*i as f64),
                            kdlite::dom::Value::Float(i) => Some(*i),
                            _ => None,
                        });

                    let mut rl_block = ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    };
                    if let Some(rate) = rate {
                        rl_block.statements.push(ferronconf::Statement::Directive(
                            ferronconf::Directive {
                                trailing_comment: None,
                                name: "rate".to_string(),
                                args: vec![ferronconf::Value::Float(
                                    rate,
                                    ferronconf::Span { line: 0, column: 0 },
                                )],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            },
                        ));
                    }
                    if let Some(burst) = burst {
                        rl_block.statements.push(ferronconf::Statement::Directive(
                            ferronconf::Directive {
                                trailing_comment: None,
                                name: "burst".to_string(),
                                args: vec![ferronconf::Value::Float(
                                    burst,
                                    ferronconf::Span { line: 0, column: 0 },
                                )],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            },
                        ));
                    }
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "rate_limit".to_string(),
                        args: vec![],
                        block: Some(rl_block),
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "log" => {
                let path = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(path) = path {
                    let mut log_block = ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    };
                    log_block.statements.push(ferronconf::Statement::Directive(
                        ferronconf::Directive {
                            trailing_comment: None,
                            name: "access_log".to_string(),
                            args: vec![ferronconf::Value::String(
                                path,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        },
                    ));
                    let statements = &mut observability_log.statements;
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "provider".to_string(),
                        args: vec![ferronconf::Value::String(
                            "file".to_string(),
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                    statements.extend(log_block.statements);
                }
            }
            "error_log" => {
                let path = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(path) = path {
                    let statements = &mut observability_error_log.statements;
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "provider".to_string(),
                        args: vec![ferronconf::Value::String(
                            "file".to_string(),
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "error_log".to_string(),
                        args: vec![ferronconf::Value::String(
                            path,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "otlp_logs" | "otlp_metrics" | "otlp_traces" => {
                let endpoint = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(endpoint) = endpoint {
                    let mut signal_block = ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    };
                    if let Some(proto) = node
                        .entries
                        .iter()
                        .find(|e| e.key() == Some("protocol"))
                        .and_then(|e| match &e.value {
                            kdlite::dom::Value::String(s) => Some(s.to_string()),
                            _ => None,
                        })
                    {
                        signal_block
                            .statements
                            .push(ferronconf::Statement::Directive(ferronconf::Directive {
                                trailing_comment: None,
                                name: "protocol".to_string(),
                                args: vec![ferronconf::Value::String(
                                    proto,
                                    ferronconf::Span { line: 0, column: 0 },
                                )],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            }));
                    }
                    if let Some(auth) = node
                        .entries
                        .iter()
                        .find(|e| e.key() == Some("authorization"))
                        .and_then(|e| match &e.value {
                            kdlite::dom::Value::String(s) => Some(s.to_string()),
                            _ => None,
                        })
                    {
                        signal_block
                            .statements
                            .push(ferronconf::Statement::Directive(ferronconf::Directive {
                                trailing_comment: None,
                                name: "authorization".to_string(),
                                args: vec![ferronconf::Value::String(
                                    auth,
                                    ferronconf::Span { line: 0, column: 0 },
                                )],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            }));
                    }
                    if !observability_otlp.statements.iter().any(|s| match s {
                        ferronconf::Statement::Directive(d) => d.name == "provider",
                        _ => false,
                    }) {
                        observability_otlp
                            .statements
                            .push(ferronconf::Statement::Directive(ferronconf::Directive {
                                trailing_comment: None,
                                name: "provider".to_string(),
                                args: vec![ferronconf::Value::String(
                                    "otlp".to_string(),
                                    ferronconf::Span { line: 0, column: 0 },
                                )],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            }));
                    }
                    observability_otlp
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: node.name().replace("otlp_", ""),
                            args: vec![ferronconf::Value::String(
                                endpoint,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: Some(signal_block),
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "log_date_format" => {
                let val = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(val) = val {
                    observability_log.statements.iter_mut().for_each(|s| {
                        if let ferronconf::Statement::Directive(d) = s {
                            if d.name == "access_pattern" {
                                d.args.iter_mut().for_each(|a| {
                                    if let ferronconf::Value::String(s, _) = a {
                                        *s = s.replace("%t", &format!("%{{{val}}}t"));
                                    }
                                });
                            }
                        }
                    });
                    observability_otlp.statements.iter_mut().for_each(|s| {
                        if let ferronconf::Statement::Directive(d) = s {
                            if d.name == "access_pattern" {
                                d.args.iter_mut().for_each(|a| {
                                    if let ferronconf::Value::String(s, _) = a {
                                        *s = s.replace("%t", &format!("%{{{val}}}t"));
                                    }
                                });
                            }
                        }
                    });
                    date_format = Some(val);
                }
            }
            "log_format" => {
                let val = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::String(s) => Some(s.to_string()),
                        _ => None,
                    })
                    .map(|mut val| {
                        while let Some(start) = val.find('{') {
                            if let Some(end) = val[start + 1..].find('}') {
                                let converted = match &val[start + 1..end] {
                                    "path" => "%path".to_string(),
                                    "path_and_query" => "%path_and_query".to_string(),
                                    "method" => "%method".to_string(),
                                    "version" => "%version".to_string(),
                                    "scheme" => "%scheme".to_string(),
                                    "client_ip" => "%client_ip".to_string(),
                                    "client_port" => "%client_port".to_string(),
                                    "client_ip_canonical" => "%client_ip_canonical".to_string(),
                                    "server_ip" => "%server_ip".to_string(),
                                    "server_port" => "%server_port".to_string(),
                                    "server_ip_canonical" => "%server_ip_canonical".to_string(),
                                    "auth_user" => "%auth_user".to_string(),
                                    "status_code" => "%status".to_string(),
                                    "timestamp" => {
                                        if let Some(date_format) = &date_format {
                                            format!("%{{{}}}t", date_format)
                                        } else {
                                            "%t".to_string()
                                        }
                                    }
                                    "content_length" => "%content_length".to_string(),
                                    s if s.starts_with("header:") => {
                                        format!("%{{{}}}i", &s[7..])
                                    }
                                    _ => "".to_string(), // Replace with nothing
                                };
                                val.replace_range(start..=end, &converted);
                            } else {
                                break;
                            }
                        }
                        val
                    });
                if let Some(val) = val {
                    observability_log
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "format".to_string(),
                            args: vec![ferronconf::Value::String(
                                val.clone(),
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                    observability_otlp
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "format".to_string(),
                            args: vec![ferronconf::Value::String(
                                val,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "log_json" => {
                let mut log_block = ferronconf::Block {
                    trailing_comments: HashMap::new(),
                    blank_lines_before: HashMap::new(),
                    statements: vec![],
                    span: ferronconf::Span { line: 0, column: 0 },
                };
                log_block.statements.push(ferronconf::Statement::Directive(
                    ferronconf::Directive {
                        trailing_comment: None,
                        name: "format".to_string(),
                        args: vec![ferronconf::Value::String(
                            "json".to_string(),
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    },
                ));
                for entry in &node.entries {
                    if let Some(key) = entry.key() {
                        if let kdlite::dom::Value::String(s) = &entry.value {
                            log_block.statements.push(ferronconf::Statement::Directive(
                                ferronconf::Directive {
                                    trailing_comment: None,
                                    name: "field".to_string(),
                                    args: vec![
                                        ferronconf::Value::String(
                                            key.to_string(),
                                            ferronconf::Span { line: 0, column: 0 },
                                        ),
                                        ferronconf::Value::String(
                                            s.to_string(),
                                            ferronconf::Span { line: 0, column: 0 },
                                        ),
                                    ],
                                    block: None,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                },
                            ));
                        }
                    }
                }
                observability_log
                    .statements
                    .extend(log_block.statements.clone());
                observability_otlp
                    .statements
                    .extend(log_block.statements.clone());
            }
            "otlp_service_name" | "otlp_no_verification" => {
                let name = match node.name() {
                    "otlp_service_name" => "service_name",
                    "otlp_no_verification" => "no_verification",
                    _ => unreachable!(),
                };
                let val = node.entries.first().map(|e| match &e.value {
                    kdlite::dom::Value::String(s) => ferronconf::Value::String(
                        s.to_string(),
                        ferronconf::Span { line: 0, column: 0 },
                    ),
                    kdlite::dom::Value::Bool(b) => {
                        ferronconf::Value::Boolean(*b, ferronconf::Span { line: 0, column: 0 })
                    }
                    _ => ferronconf::Value::Boolean(true, ferronconf::Span { line: 0, column: 0 }),
                });
                if let Some(val) = val {
                    observability_otlp
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: name.to_string(),
                            args: vec![val],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "log_rotate_size"
            | "log_rotate_keep"
            | "error_log_rotate_size"
            | "error_log_rotate_keep" => {
                let val = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::Integer(i) => Some(*i as i64),
                    _ => None,
                });
                if let Some(val) = val {
                    let name = if let Some(n) = node.name().strip_prefix("error_log_") {
                        format!("error_log_{n}")
                    } else if let Some(n) = node.name().strip_prefix("log_") {
                        format!("access_log_{n}")
                    } else {
                        node.name().to_owned()
                    };
                    if node.name().starts_with("error_log") {
                        observability_error_log
                            .statements
                            .push(ferronconf::Statement::Directive(ferronconf::Directive {
                                trailing_comment: None,
                                name,
                                args: vec![ferronconf::Value::Integer(
                                    val,
                                    ferronconf::Span { line: 0, column: 0 },
                                )],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            }));
                    } else {
                        observability_log
                            .statements
                            .push(ferronconf::Statement::Directive(ferronconf::Directive {
                                trailing_comment: None,
                                name,
                                args: vec![ferronconf::Value::Integer(
                                    val,
                                    ferronconf::Span { line: 0, column: 0 },
                                )],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            }));
                    }
                }
            }

            // Reverse Proxying

            // Reverse Proxying
            "proxy" => {
                let to = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let proxy_block =
                    nested_directives
                        .entry("proxy".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        });
                if let Some(to) = to {
                    proxy_block
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "upstream".to_string(),
                            args: vec![ferronconf::Value::String(
                                to,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                } else {
                    diagnostics
                        .warn("Directive 'proxy' was ignored because it is missing a target.");
                }
                for entry in &node.entries[1..] {
                    if let Some(key) = entry.key() {
                        match key {
                            "unix" => {
                                if let kdlite::dom::Value::String(s) = &entry.value {
                                    proxy_block
                                        .statements
                                        .push(ferronconf::Statement::Directive(
                                            ferronconf::Directive {
                                                trailing_comment: None,
                                                name: "upstream".to_string(),
                                                args: vec![ferronconf::Value::String(
                                                    "http://backend".to_string(),
                                                    ferronconf::Span { line: 0, column: 0 },
                                                )],
                                                block: Some(ferronconf::Block {
                                                    trailing_comments: HashMap::new(),
                                                    blank_lines_before: HashMap::new(),
                                                    statements: vec![
                                                        ferronconf::Statement::Directive(
                                                            ferronconf::Directive {
                                                                trailing_comment: None,
                                                                name: "unix".to_string(),
                                                                args: vec![
                                                                    ferronconf::Value::String(
                                                                        s.to_string(),
                                                                        ferronconf::Span {
                                                                            line: 0,
                                                                            column: 0,
                                                                        },
                                                                    ),
                                                                ],
                                                                block: None,
                                                                span: ferronconf::Span {
                                                                    line: 0,
                                                                    column: 0,
                                                                },
                                                            },
                                                        ),
                                                    ],
                                                    span: ferronconf::Span { line: 0, column: 0 },
                                                }),
                                                span: ferronconf::Span { line: 0, column: 0 },
                                            },
                                        ));
                                }
                            }
                            "limit" => {
                                if let kdlite::dom::Value::Integer(i) = &entry.value {
                                    proxy_block
                                        .statements
                                        .push(ferronconf::Statement::Directive(
                                            ferronconf::Directive {
                                                trailing_comment: None,
                                                name: "limit".to_string(),
                                                args: vec![ferronconf::Value::Integer(
                                                    *i as i64,
                                                    ferronconf::Span { line: 0, column: 0 },
                                                )],
                                                block: None,
                                                span: ferronconf::Span { line: 0, column: 0 },
                                            },
                                        ));
                                }
                            }
                            "idle_timeout" => {
                                if let kdlite::dom::Value::Integer(i) = &entry.value {
                                    proxy_block
                                        .statements
                                        .push(ferronconf::Statement::Directive(
                                            ferronconf::Directive {
                                                trailing_comment: None,
                                                name: "idle_timeout".to_string(),
                                                args: vec![ferronconf::Value::String(
                                                    format!("{}ms", i),
                                                    ferronconf::Span { line: 0, column: 0 },
                                                )],
                                                block: None,
                                                span: ferronconf::Span { line: 0, column: 0 },
                                            },
                                        ));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "lb_health_check" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                nested_directives
                    .entry("proxy".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "circuit_breaker".to_string(),
                        args: vec![ferronconf::Value::Boolean(
                            enabled,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "lb_health_check_max_fails" => {
                if let Some(e) = node.entries.first() {
                    if let kdlite::dom::Value::Integer(i) = &e.value {
                        let proxy_statements = &mut nested_directives
                            .entry("proxy".to_string())
                            .or_insert_with(|| ferronconf::Block {
                                trailing_comments: HashMap::new(),
                                blank_lines_before: HashMap::new(),
                                statements: vec![],
                                span: ferronconf::Span { line: 0, column: 0 },
                            })
                            .statements;
                        let passive_check_statements = if let Some(passive_check) = proxy_statements.iter_mut().find(|s| matches!(s, ferronconf::Statement::Directive(s) if s.name == "circuit_breaker")) {
                            match passive_check {
                                ferronconf::Statement::Directive(d) => &mut d.block.get_or_insert(ferronconf::Block { trailing_comments: HashMap::new(),
                                blank_lines_before: HashMap::new(),
                                    statements: vec![],
                                    span: ferronconf::Span { line: 0, column: 0 },
                                }).statements,
                                _ => unreachable!(),
                            }
                        } else {
                            proxy_statements.push(ferronconf::Statement::Directive(ferronconf::Directive { trailing_comment: None,
                                name: "circuit_breaker".to_string(),
                                args: vec![],
                                span: ferronconf::Span { line: 0, column: 0 },
                                block: None,
                            }));
                            match proxy_statements.last_mut().expect("passive_check directive should be present") {
                                ferronconf::Statement::Directive(d) => &mut d.block.get_or_insert(ferronconf::Block { trailing_comments: HashMap::new(),
                                blank_lines_before: HashMap::new(),
                                    statements: vec![],
                                    span: ferronconf::Span { line: 0, column: 0 },
                                }).statements,
                                _ => unreachable!(),
                            }
                        };
                        passive_check_statements.push(ferronconf::Statement::Directive(
                            ferronconf::Directive {
                                trailing_comment: None,
                                name: "max_fails".to_string(),
                                args: vec![ferronconf::Value::Integer(
                                    *i as i64,
                                    ferronconf::Span { line: 0, column: 0 },
                                )],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            },
                        ));
                    }
                }
            }
            "proxy_no_verification"
            | "proxy_intercept_errors"
            | "proxy_keepalive"
            | "proxy_http2"
            | "lb_retry_connection"
            | "proxy_http2_only" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                nested_directives
                    .entry("proxy".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        // Strip "proxy_" and "lb_" prefixes from directive names
                        name: node
                            .name()
                            .to_string()
                            .strip_prefix("proxy_")
                            .unwrap_or(node.name().strip_prefix("lb_").unwrap_or(node.name()))
                            .to_string(),
                        args: vec![ferronconf::Value::Boolean(
                            enabled,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "lb_algorithm" => {
                let alg = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(alg) = alg {
                    nested_directives
                        .entry("proxy".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "algorithm".to_string(),
                            args: vec![ferronconf::Value::String(
                                alg,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "lb_health_check_window" => {
                if let Some(e) = node.entries.first() {
                    if let kdlite::dom::Value::Integer(i) = &e.value {
                        let proxy_statements = &mut nested_directives
                            .entry("proxy".to_string())
                            .or_insert_with(|| ferronconf::Block {
                                trailing_comments: HashMap::new(),
                                blank_lines_before: HashMap::new(),
                                statements: vec![],
                                span: ferronconf::Span { line: 0, column: 0 },
                            })
                            .statements;
                        let passive_check_statements = if let Some(passive_check) = proxy_statements.iter_mut().find(|s| matches!(s, ferronconf::Statement::Directive(s) if s.name == "circuit_breaker")) {
                            match passive_check {
                                ferronconf::Statement::Directive(d) => &mut d.block.get_or_insert(ferronconf::Block { trailing_comments: HashMap::new(),
                                blank_lines_before: HashMap::new(),
                                    statements: vec![],
                                    span: ferronconf::Span { line: 0, column: 0 },
                                }).statements,
                                _ => unreachable!(),
                            }
                        } else {
                            proxy_statements.push(ferronconf::Statement::Directive(ferronconf::Directive { trailing_comment: None,
                                name: "circuit_breaker".to_string(),
                                args: vec![],
                                span: ferronconf::Span { line: 0, column: 0 },
                                block: None,
                            }));
                            match proxy_statements.last_mut().expect("passive_check directive should be present") {
                                ferronconf::Statement::Directive(d) => &mut d.block.get_or_insert(ferronconf::Block { trailing_comments: HashMap::new(),
                                blank_lines_before: HashMap::new(),
                                    statements: vec![],
                                    span: ferronconf::Span { line: 0, column: 0 },
                                }).statements,
                                _ => unreachable!(),
                            }
                        };
                        passive_check_statements.push(ferronconf::Statement::Directive(
                            ferronconf::Directive {
                                trailing_comment: None,
                                name: "window".to_string(),
                                args: vec![ferronconf::Value::String(
                                    format!("{}ms", i),
                                    ferronconf::Span { line: 0, column: 0 },
                                )],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            },
                        ));
                    }
                }
            }
            "proxy_proxy_header" => {
                let ver = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(ver) = ver {
                    nested_directives
                        .entry("proxy".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "proxy_header".to_string(),
                            args: vec![ferronconf::Value::String(
                                ver,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "proxy_srv" => {
                let to = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(to) = to {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "proxy".to_string(),
                        args: vec![],
                        block: Some(ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![ferronconf::Statement::Directive(
                                ferronconf::Directive {
                                    trailing_comment: None,
                                    name: "srv".to_string(),
                                    args: vec![ferronconf::Value::String(
                                        to,
                                        ferronconf::Span { line: 0, column: 0 },
                                    )],
                                    block: None,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                },
                            )],
                            span: ferronconf::Span { line: 0, column: 0 },
                        }),
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "forward_proxy" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                let mut fp_block = ferronconf::Block {
                    trailing_comments: HashMap::new(),
                    blank_lines_before: HashMap::new(),
                    statements: vec![],
                    span: ferronconf::Span { line: 0, column: 0 },
                };
                if let Some(children) = &node.children {
                    for child in &children.nodes {
                        match child.name() {
                            "allow_domains" => {
                                let domains = child
                                    .entries
                                    .iter()
                                    .filter_map(|e| match &e.value {
                                        kdlite::dom::Value::String(s) => {
                                            Some(ferronconf::Value::String(
                                                s.to_string(),
                                                ferronconf::Span { line: 0, column: 0 },
                                            ))
                                        }
                                        _ => None,
                                    })
                                    .collect::<Vec<_>>();
                                fp_block.statements.push(ferronconf::Statement::Directive(
                                    ferronconf::Directive {
                                        trailing_comment: None,
                                        name: "allow_domains".to_string(),
                                        args: domains,
                                        block: None,
                                        span: ferronconf::Span { line: 0, column: 0 },
                                    },
                                ));
                            }
                            "allow_ports" => {
                                let ports = child
                                    .entries
                                    .iter()
                                    .filter_map(|e| match &e.value {
                                        kdlite::dom::Value::Integer(i) => {
                                            Some(ferronconf::Value::Integer(
                                                *i as i64,
                                                ferronconf::Span { line: 0, column: 0 },
                                            ))
                                        }
                                        _ => None,
                                    })
                                    .collect::<Vec<_>>();
                                fp_block.statements.push(ferronconf::Statement::Directive(
                                    ferronconf::Directive {
                                        trailing_comment: None,
                                        name: "allow_ports".to_string(),
                                        args: ports,
                                        block: None,
                                        span: ferronconf::Span { line: 0, column: 0 },
                                    },
                                ));
                            }
                            _ => {}
                        }
                    }
                }
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "forward_proxy".to_string(),
                    args: vec![],
                    block: if enabled { Some(fp_block) } else { None },
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "auth_to" => {
                let to = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(to) = to {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "auth_to".to_string(),
                        args: vec![ferronconf::Value::String(
                            to,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "auth_to_no_verification" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "auth_to".to_string(),
                    args: vec![],
                    block: Some(ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "no_verification".to_string(),
                            args: vec![ferronconf::Value::Boolean(
                                enabled,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        })],
                        span: ferronconf::Span { line: 0, column: 0 },
                    }),
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "auth_to_copy" => {
                let headers = node
                    .entries
                    .iter()
                    .filter_map(|e| match &e.value {
                        kdlite::dom::Value::String(s) => Some(ferronconf::Value::String(
                            s.to_string(),
                            ferronconf::Span { line: 0, column: 0 },
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "auth_to".to_string(),
                    args: vec![],
                    block: Some(ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "copy".to_string(),
                            args: headers,
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        })],
                        span: ferronconf::Span { line: 0, column: 0 },
                    }),
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "proxy_request_header"
            | "proxy_request_header_remove"
            | "proxy_request_header_replace" => {
                let name = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let value = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(
                        convert_placeholders_into_interpolated_strings(s, diagnostics),
                    ),
                    _ => None,
                });

                let directive = match node.name() {
                    "proxy_request_header" => {
                        if let (Some(name), Some(value)) = (name, value) {
                            ferronconf::Statement::Directive(ferronconf::Directive {
                                trailing_comment: None,
                                name: "request_header".to_string(),
                                args: vec![
                                    ferronconf::Value::String(
                                        format!("+{}", name),
                                        ferronconf::Span { line: 0, column: 0 },
                                    ),
                                    value,
                                ],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            })
                        } else {
                            continue;
                        }
                    }
                    "proxy_request_header_remove" => {
                        if let Some(name) = name {
                            ferronconf::Statement::Directive(ferronconf::Directive {
                                trailing_comment: None,
                                name: "request_header".to_string(),
                                args: vec![ferronconf::Value::String(
                                    format!("-{}", name),
                                    ferronconf::Span { line: 0, column: 0 },
                                )],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            })
                        } else {
                            continue;
                        }
                    }
                    "proxy_request_header_replace" => {
                        if let (Some(name), Some(value)) = (name, value) {
                            ferronconf::Statement::Directive(ferronconf::Directive {
                                trailing_comment: None,
                                name: "request_header".to_string(),
                                args: vec![
                                    ferronconf::Value::String(
                                        name,
                                        ferronconf::Span { line: 0, column: 0 },
                                    ),
                                    value,
                                ],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            })
                        } else {
                            continue;
                        }
                    }
                    _ => unreachable!(),
                };
                nested_directives
                    .entry("proxy".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(directive);
            }
            "proxy_concurrent_conns" | "auth_to_concurrent_conns" => {
                let val = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::Integer(i) => Some(*i as i64),
                    _ => None,
                });
                if let Some(val) = val {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: node.name().to_string(),
                        args: vec![ferronconf::Value::Integer(
                            val,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "forward_proxy_auth" => {
                let mut auth_block = ferronconf::Block {
                    trailing_comments: HashMap::new(),
                    blank_lines_before: HashMap::new(),
                    statements: vec![],
                    span: ferronconf::Span { line: 0, column: 0 },
                };
                for entry in &node.entries[1..] {
                    if let Some(key) = entry.key() {
                        if let kdlite::dom::Value::String(s) = &entry.value {
                            auth_block.statements.push(ferronconf::Statement::Directive(
                                ferronconf::Directive {
                                    trailing_comment: None,
                                    name: key.to_string(),
                                    args: vec![ferronconf::Value::String(
                                        s.to_string(),
                                        ferronconf::Span { line: 0, column: 0 },
                                    )],
                                    block: None,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                },
                            ));
                        }
                    }
                }
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "basic_auth".to_string(),
                    args: vec![],
                    block: Some(auth_block),
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }

            "root" => {
                let path = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(path) = path {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "root".to_string(),
                        args: vec![ferronconf::Value::String(
                            path,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                } else {
                    diagnostics.warn("Directive 'root' was ignored because it is missing a path.");
                }
            }
            "etag" | "compressed" | "precompressed" | "directory_listing"
            | "dynamic_compressed" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: node.name().to_string(),
                    args: vec![ferronconf::Value::Boolean(
                        enabled,
                        ferronconf::Span { line: 0, column: 0 },
                    )],
                    block: None,
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "mime_type" => {
                let ext = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let mime = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let (Some(ext), Some(mime)) = (ext, mime) {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "mime_type".to_string(),
                        args: vec![
                            ferronconf::Value::String(ext, ferronconf::Span { line: 0, column: 0 }),
                            ferronconf::Value::String(
                                mime,
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                        ],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "index" => {
                let files = node
                    .entries
                    .iter()
                    .filter_map(|e| match &e.value {
                        kdlite::dom::Value::String(s) => Some(ferronconf::Value::String(
                            s.to_string(),
                            ferronconf::Span { line: 0, column: 0 },
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "index".to_string(),
                    args: files,
                    block: None,
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "cache" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                if !enabled {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "cache".to_string(),
                        args: vec![ferronconf::Value::Boolean(
                            enabled,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                } else {
                    nested_directives
                        .entry("cache".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        });
                }
            }
            "cache_max_entries" => {
                let val = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::Integer(i) => Some(*i as i64),
                    _ => None,
                });
                if let Some(val) = val {
                    nested_directives
                        .entry("cache".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "max_entries".to_string(),
                            args: vec![ferronconf::Value::Integer(
                                val,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "cache_max_response_size" => {
                let val = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::Integer(i) => Some(*i as i64),
                    _ => None,
                });
                if let Some(val) = val {
                    nested_directives
                        .entry("cache".to_string())
                        .or_insert_with(|| ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![],
                            span: ferronconf::Span { line: 0, column: 0 },
                        })
                        .statements
                        .push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "max_response_size".to_string(),
                            args: vec![ferronconf::Value::Integer(
                                val,
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                }
            }
            "cache_vary" => {
                let headers = node
                    .entries
                    .iter()
                    .filter_map(|e| match &e.value {
                        kdlite::dom::Value::String(s) => Some(ferronconf::Value::String(
                            s.to_string(),
                            ferronconf::Span { line: 0, column: 0 },
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                nested_directives
                    .entry("cache".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "vary".to_string(),
                        args: headers,
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "cache_ignore" => {
                let headers = node
                    .entries
                    .iter()
                    .filter_map(|e| match &e.value {
                        kdlite::dom::Value::String(s) => Some(ferronconf::Value::String(
                            s.to_string(),
                            ferronconf::Span { line: 0, column: 0 },
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                nested_directives
                    .entry("cache".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "ignore".to_string(),
                        args: headers,
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "file_cache_control" => {
                let val = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(val) = val {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "file_cache_control".to_string(),
                        args: vec![ferronconf::Value::String(
                            val,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "replace" => {
                let search = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let replace = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let once = node
                    .entries
                    .iter()
                    .find(|e| e.key() == Some("once"))
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::Bool(b) => Some(*b),
                        _ => None,
                    })
                    .unwrap_or(true);

                if let (Some(search), Some(replace)) = (search, replace) {
                    let mut replace_block = ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    };
                    if !once {
                        replace_block
                            .statements
                            .push(ferronconf::Statement::Directive(ferronconf::Directive {
                                trailing_comment: None,
                                name: "once".to_string(),
                                args: vec![ferronconf::Value::Boolean(
                                    false,
                                    ferronconf::Span { line: 0, column: 0 },
                                )],
                                block: None,
                                span: ferronconf::Span { line: 0, column: 0 },
                            }));
                    }
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "replace".to_string(),
                        args: vec![
                            ferronconf::Value::String(
                                search,
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                            ferronconf::Value::String(
                                replace,
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                        ],
                        block: if !once { Some(replace_block) } else { None },
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "replace_last_modified" => {
                let val = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "replace_last_modified".to_string(),
                    args: vec![ferronconf::Value::Boolean(
                        val,
                        ferronconf::Span { line: 0, column: 0 },
                    )],
                    block: None,
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "replace_filter_types" => {
                let types = node
                    .entries
                    .iter()
                    .filter_map(|e| match &e.value {
                        kdlite::dom::Value::String(s) => Some(ferronconf::Value::String(
                            s.to_string(),
                            ferronconf::Span { line: 0, column: 0 },
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "replace_filter_types".to_string(),
                    args: types,
                    block: None,
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }

            // Conditionals
            "if" => {
                let condition_name = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::String(v) => Some(v),
                        _ => None,
                    })
                    .ok_or_else(|| anyhow::anyhow!("if condition must be a string name"))?;
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "if".to_string(),
                    args: vec![ferronconf::Value::String(
                        condition_name.to_string(),
                        ferronconf::Span { line: 0, column: 0 },
                    )],
                    block: Some(process_block(
                        node.children
                            .as_ref()
                            .ok_or_else(|| anyhow::anyhow!("if block must have children"))?,
                        snippets,
                        diagnostics,
                    )?),
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "if_not" => {
                let condition_name = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::String(v) => Some(v),
                        _ => None,
                    })
                    .ok_or_else(|| anyhow::anyhow!("if_not condition must be a string name"))?;
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "if_not".to_string(),
                    args: vec![ferronconf::Value::String(
                        condition_name.to_string(),
                        ferronconf::Span { line: 0, column: 0 },
                    )],
                    block: Some(process_block(
                        node.children
                            .as_ref()
                            .ok_or_else(|| anyhow::anyhow!("if_not block must have children"))?,
                        snippets,
                        diagnostics,
                    )?),
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "error_config" => {
                let condition_name = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::Integer(v) => Some(*v),
                    _ => None,
                });
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "handle_error".to_string(),
                    args: if let Some(condition_name) = condition_name {
                        vec![ferronconf::Value::Integer(
                            condition_name as i64,
                            ferronconf::Span { line: 0, column: 0 },
                        )]
                    } else {
                        vec![]
                    },
                    block: Some(process_block(
                        node.children.as_ref().ok_or_else(|| {
                            anyhow::anyhow!("error_config block must have children")
                        })?,
                        snippets,
                        diagnostics,
                    )?),
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "condition" => {
                let condition_name = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::String(v) => Some(v),
                        _ => None,
                    })
                    .ok_or_else(|| anyhow::anyhow!("condition must be a string name"))?;
                let mut ferron3_conditions: Vec<ferronconf::MatcherExpression> = vec![];
                if let Some(children) = &node.children {
                    let mut nodes = children.nodes.iter().cloned().collect::<VecDeque<_>>();
                    while let Some(child) = nodes.pop_front() {
                        match child.name() {
                            // Snippets
                            "use" => {
                                let snippet_name = child
                                    .entries
                                    .first()
                                    .and_then(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => Some(v),
                                        _ => None,
                                    })
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("use directive must have a snippet name")
                                    })?;
                                if let Some(snippet) =
                                    snippets.get(&snippet_name.to_string()).cloned()
                                {
                                    let mut new_nodes =
                                        snippet.nodes.iter().cloned().collect::<VecDeque<_>>();
                                    new_nodes.extend(nodes);
                                    nodes = new_nodes;
                                } else {
                                    return Err(anyhow::anyhow!(
                                        "snippet not found: {}",
                                        snippet_name
                                    ));
                                }
                            }

                            "is_remote_ip" => {
                                let ips = child
                                    .entries
                                    .iter()
                                    .filter_map(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => Some(v),
                                        _ => None,
                                    })
                                    .map(|v| regex_syntax::escape(v))
                                    .collect::<Vec<_>>()
                                    .join("|");
                                ferron3_conditions.push(ferronconf::MatcherExpression {
                                    left: ferronconf::Operand::Identifier(
                                        vec!["remote".to_string(), "ip".to_string()],
                                        ferronconf::Span { line: 0, column: 0 },
                                    ),
                                    right: ferronconf::Operand::String(
                                        format!("\\b(?:{ips})\\b"),
                                        ferronconf::Span { line: 0, column: 0 },
                                    ),
                                    op: ferronconf::Operator::Regex,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                })
                            }
                            "is_forwarded_for" => {
                                let ips = child
                                    .entries
                                    .iter()
                                    .filter_map(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => Some(v),
                                        _ => None,
                                    })
                                    .map(|v| regex_syntax::escape(v))
                                    .collect::<Vec<_>>()
                                    .join("|");
                                ferron3_conditions.push(ferronconf::MatcherExpression {
                                    left: ferronconf::Operand::Identifier(
                                        vec![
                                            "request".to_string(),
                                            "header".to_string(),
                                            "x_forwarded_for".to_string(),
                                        ],
                                        ferronconf::Span { line: 0, column: 0 },
                                    ),
                                    right: ferronconf::Operand::String(
                                        format!("\\b(?:{ips})\\b"),
                                        ferronconf::Span { line: 0, column: 0 },
                                    ),
                                    op: ferronconf::Operator::Regex,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                })
                            }
                            "is_not_remote_ip" => {
                                let ips = child
                                    .entries
                                    .iter()
                                    .filter_map(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => Some(v),
                                        _ => None,
                                    })
                                    .map(|v| regex_syntax::escape(v))
                                    .collect::<Vec<_>>()
                                    .join("|");
                                ferron3_conditions.push(ferronconf::MatcherExpression {
                                    left: ferronconf::Operand::Identifier(
                                        vec!["remote".to_string(), "ip".to_string()],
                                        ferronconf::Span { line: 0, column: 0 },
                                    ),
                                    right: ferronconf::Operand::String(
                                        format!("\\b(?:{ips})\\b"),
                                        ferronconf::Span { line: 0, column: 0 },
                                    ),
                                    op: ferronconf::Operator::NotRegex,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                })
                            }
                            "is_not_forwarded_for" => {
                                let ips = child
                                    .entries
                                    .iter()
                                    .filter_map(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => Some(v),
                                        _ => None,
                                    })
                                    .map(|v| regex_syntax::escape(v))
                                    .collect::<Vec<_>>()
                                    .join("|");
                                ferron3_conditions.push(ferronconf::MatcherExpression {
                                    left: ferronconf::Operand::Identifier(
                                        vec![
                                            "request".to_string(),
                                            "header".to_string(),
                                            "x_forwarded_for".to_string(),
                                        ],
                                        ferronconf::Span { line: 0, column: 0 },
                                    ),
                                    right: ferronconf::Operand::String(
                                        format!("\\b(?:{ips})\\b"),
                                        ferronconf::Span { line: 0, column: 0 },
                                    ),
                                    op: ferronconf::Operator::NotRegex,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                })
                            }
                            "is_equal" => {
                                let left = child
                                    .entries
                                    .first()
                                    .and_then(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => {
                                            Some(convert_placeholders_into_interpolated_strings(
                                                v,
                                                diagnostics,
                                            ))
                                        }
                                        _ => None,
                                    })
                                    .and_then(|v| match v {
                                        ferronconf::Value::String(v, s) => {
                                            Some(ferronconf::Operand::String(v, s))
                                        }
                                        ferronconf::Value::InterpolatedString(mut v, s) => {
                                            if v.len() == 1 {
                                                let popped =
                                                    v.pop().expect("should have exactly one part");
                                                match popped {
                                                    ferronconf::StringPart::Expression(e) => {
                                                        Some(ferronconf::Operand::Identifier(e, s))
                                                    }
                                                    ferronconf::StringPart::Literal(l) => {
                                                        Some(ferronconf::Operand::String(l, s))
                                                    }
                                                }
                                            } else {
                                                let r = v
                                                    .into_iter()
                                                    .map(|p| p.as_str())
                                                    .collect::<String>();
                                                Some(ferronconf::Operand::String(r, s))
                                            }
                                        }
                                        _ => None,
                                    })
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("left operand is not a string")
                                    })?;
                                let right = child
                                    .entries
                                    .get(1)
                                    .and_then(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => {
                                            Some(convert_placeholders_into_interpolated_strings(
                                                v,
                                                diagnostics,
                                            ))
                                        }
                                        _ => None,
                                    })
                                    .and_then(|v| match v {
                                        ferronconf::Value::String(v, s) => {
                                            Some(ferronconf::Operand::String(v, s))
                                        }
                                        ferronconf::Value::InterpolatedString(mut v, s) => {
                                            if v.len() == 1 {
                                                let popped =
                                                    v.pop().expect("should have exactly one part");
                                                match popped {
                                                    ferronconf::StringPart::Expression(e) => {
                                                        Some(ferronconf::Operand::Identifier(e, s))
                                                    }
                                                    ferronconf::StringPart::Literal(l) => {
                                                        Some(ferronconf::Operand::String(l, s))
                                                    }
                                                }
                                            } else {
                                                let r = v
                                                    .into_iter()
                                                    .map(|p| p.as_str())
                                                    .collect::<String>();
                                                Some(ferronconf::Operand::String(r, s))
                                            }
                                        }
                                        _ => None,
                                    })
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("right operand is not a string")
                                    })?;
                                ferron3_conditions.push(ferronconf::MatcherExpression {
                                    left,
                                    right,
                                    op: ferronconf::Operator::Eq,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                })
                            }
                            "is_not_equal" => {
                                let left = child
                                    .entries
                                    .get(1)
                                    .and_then(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => {
                                            Some(convert_placeholders_into_interpolated_strings(
                                                v,
                                                diagnostics,
                                            ))
                                        }
                                        _ => None,
                                    })
                                    .and_then(|v| match v {
                                        ferronconf::Value::String(v, s) => {
                                            Some(ferronconf::Operand::String(v, s))
                                        }
                                        ferronconf::Value::InterpolatedString(mut v, s) => {
                                            if v.len() == 1 {
                                                let popped =
                                                    v.pop().expect("should have exactly one part");
                                                match popped {
                                                    ferronconf::StringPart::Expression(e) => {
                                                        Some(ferronconf::Operand::Identifier(e, s))
                                                    }
                                                    ferronconf::StringPart::Literal(l) => {
                                                        Some(ferronconf::Operand::String(l, s))
                                                    }
                                                }
                                            } else {
                                                let r = v
                                                    .into_iter()
                                                    .map(|p| p.as_str())
                                                    .collect::<String>();
                                                Some(ferronconf::Operand::String(r, s))
                                            }
                                        }
                                        _ => None,
                                    })
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("left operand is not a string")
                                    })?;
                                let right = child
                                    .entries
                                    .get(1)
                                    .and_then(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => {
                                            Some(convert_placeholders_into_interpolated_strings(
                                                v,
                                                diagnostics,
                                            ))
                                        }
                                        _ => None,
                                    })
                                    .and_then(|v| match v {
                                        ferronconf::Value::String(v, s) => {
                                            Some(ferronconf::Operand::String(v, s))
                                        }
                                        ferronconf::Value::InterpolatedString(mut v, s) => {
                                            if v.len() == 1 {
                                                let popped =
                                                    v.pop().expect("should have exactly one part");
                                                match popped {
                                                    ferronconf::StringPart::Expression(e) => {
                                                        Some(ferronconf::Operand::Identifier(e, s))
                                                    }
                                                    ferronconf::StringPart::Literal(l) => {
                                                        Some(ferronconf::Operand::String(l, s))
                                                    }
                                                }
                                            } else {
                                                let r = v
                                                    .into_iter()
                                                    .map(|p| p.as_str())
                                                    .collect::<String>();
                                                Some(ferronconf::Operand::String(r, s))
                                            }
                                        }
                                        _ => None,
                                    })
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("right operand is not a string")
                                    })?;
                                ferron3_conditions.push(ferronconf::MatcherExpression {
                                    left,
                                    right,
                                    op: ferronconf::Operator::NotEq,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                })
                            }
                            "is_regex" => {
                                let left = child
                                    .entries
                                    .first()
                                    .and_then(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => {
                                            Some(convert_placeholders_into_interpolated_strings(
                                                v,
                                                diagnostics,
                                            ))
                                        }
                                        _ => None,
                                    })
                                    .and_then(|v| match v {
                                        ferronconf::Value::String(v, s) => {
                                            Some(ferronconf::Operand::String(v, s))
                                        }
                                        ferronconf::Value::InterpolatedString(mut v, s) => {
                                            if v.len() == 1 {
                                                let popped =
                                                    v.pop().expect("should have exactly one part");
                                                match popped {
                                                    ferronconf::StringPart::Expression(e) => {
                                                        Some(ferronconf::Operand::Identifier(e, s))
                                                    }
                                                    ferronconf::StringPart::Literal(l) => {
                                                        Some(ferronconf::Operand::String(l, s))
                                                    }
                                                }
                                            } else {
                                                let r = v
                                                    .into_iter()
                                                    .map(|p| p.as_str())
                                                    .collect::<String>();
                                                Some(ferronconf::Operand::String(r, s))
                                            }
                                        }
                                        _ => None,
                                    })
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("left operand is not a string")
                                    })?;
                                let case_insensitive = child
                                    .entries
                                    .iter()
                                    .find(|e| e.key() == Some("case_insensitive"))
                                    .and_then(|e| match &e.value {
                                        kdlite::dom::Value::Bool(v) => Some(*v),
                                        _ => None,
                                    })
                                    .unwrap_or(false);
                                let right = child
                                    .entries
                                    .get(1)
                                    .and_then(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => {
                                            Some(ferronconf::Operand::String(
                                                if case_insensitive {
                                                    format!("(?i){}", v)
                                                } else {
                                                    v.to_string()
                                                },
                                                ferronconf::Span { line: 0, column: 0 },
                                            ))
                                        }
                                        _ => None,
                                    })
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("right operand is not a string")
                                    })?;
                                if let ferronconf::Operand::String(r, _) = &right {
                                    if is_backtracking_regex(r) {
                                        diagnostics.todo(
                                            "Condition 'if_regex' may not work correctly, \
                                        as it uses backtracking regex syntax."
                                                .to_string(),
                                        );
                                    }
                                }
                                ferron3_conditions.push(ferronconf::MatcherExpression {
                                    left,
                                    right,
                                    op: ferronconf::Operator::Regex,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                })
                            }
                            "is_not_regex" => {
                                let left = child
                                    .entries
                                    .first()
                                    .and_then(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => {
                                            Some(convert_placeholders_into_interpolated_strings(
                                                v,
                                                diagnostics,
                                            ))
                                        }
                                        _ => None,
                                    })
                                    .and_then(|v| match v {
                                        ferronconf::Value::String(v, s) => {
                                            Some(ferronconf::Operand::String(v, s))
                                        }
                                        ferronconf::Value::InterpolatedString(mut v, s) => {
                                            if v.len() == 1 {
                                                let popped =
                                                    v.pop().expect("should have exactly one part");
                                                match popped {
                                                    ferronconf::StringPart::Expression(e) => {
                                                        Some(ferronconf::Operand::Identifier(e, s))
                                                    }
                                                    ferronconf::StringPart::Literal(l) => {
                                                        Some(ferronconf::Operand::String(l, s))
                                                    }
                                                }
                                            } else {
                                                let r = v
                                                    .into_iter()
                                                    .map(|p| p.as_str())
                                                    .collect::<String>();
                                                Some(ferronconf::Operand::String(r, s))
                                            }
                                        }
                                        _ => None,
                                    })
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("left operand is not a string")
                                    })?;
                                let case_insensitive = child
                                    .entries
                                    .iter()
                                    .find(|e| e.key() == Some("case_insensitive"))
                                    .and_then(|e| match &e.value {
                                        kdlite::dom::Value::Bool(v) => Some(*v),
                                        _ => None,
                                    })
                                    .unwrap_or(false);
                                let right = child
                                    .entries
                                    .get(1)
                                    .and_then(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => {
                                            Some(ferronconf::Operand::String(
                                                if case_insensitive {
                                                    format!("(?i){}", v)
                                                } else {
                                                    v.to_string()
                                                },
                                                ferronconf::Span { line: 0, column: 0 },
                                            ))
                                        }
                                        _ => None,
                                    })
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("right operand is not a string")
                                    })?;
                                if let ferronconf::Operand::String(r, _) = &right {
                                    if is_backtracking_regex(r) {
                                        diagnostics.todo(
                                            "Condition 'if_not_regex' may not work correctly, \
                                        as it uses backtracking regex syntax."
                                                .to_string(),
                                        );
                                    }
                                }
                                ferron3_conditions.push(ferronconf::MatcherExpression {
                                    left,
                                    right,
                                    op: ferronconf::Operator::NotRegex,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                })
                            }
                            "is_rego" | "set_constant" => {
                                // No-ops in Ferron 3
                                // - is_rego is deprecated in Ferron 2
                                // - set_constant would be unused aside `is_language` in Ferron 2
                                diagnostics.todo(format!(
                                    "Directive '{}' was ignored as it is a no-op in Ferron 3.",
                                    child.name()
                                ));
                            }
                            "is_language" => {
                                let language = child
                                    .entries
                                    .first()
                                    .and_then(|e| match &e.value {
                                        kdlite::dom::Value::String(v) => {
                                            Some(ferronconf::Operand::String(
                                                v.to_string(),
                                                ferronconf::Span { line: 0, column: 0 },
                                            ))
                                        }
                                        _ => None,
                                    })
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("right operand is not a string")
                                    })?;
                                ferron3_conditions.push(ferronconf::MatcherExpression {
                                    left: language,
                                    right: ferronconf::Operand::Identifier(
                                        vec![
                                            "request".to_string(),
                                            "header".to_string(),
                                            "accept_language".to_string(),
                                        ],
                                        ferronconf::Span { line: 0, column: 0 },
                                    ),
                                    op: ferronconf::Operator::In,
                                    span: ferronconf::Span { line: 0, column: 0 },
                                })
                            }
                            _ => {} // Unsupported subcondition
                        }
                    }
                }
                statements.push(ferronconf::Statement::MatchBlock(ferronconf::MatchBlock {
                    trailing_comment: None,
                    matcher: condition_name.to_string(),
                    expr: ferron3_conditions,
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "location" => {
                let location_path = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::String(v) => Some(v),
                        _ => None,
                    })
                    .ok_or_else(|| anyhow::anyhow!("location condition must be a string name"))?;
                let remove_base = node
                    .entries
                    .iter()
                    .find(|e| e.key() == Some("remove_base"))
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::Bool(v) => Some(*v),
                        _ => None,
                    })
                    .unwrap_or(false);
                if remove_base {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "location".to_string(),
                        args: vec![ferronconf::Value::String(
                            location_path.to_string(),
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: Some(process_block(
                            node.children.as_ref().ok_or_else(|| {
                                anyhow::anyhow!("location block must have children")
                            })?,
                            snippets,
                            diagnostics,
                        )?),
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                } else {
                    // Since in Ferron 3 "location" blocks always strip base paths,
                    // we have to use "if" with custom "match" block.
                    diagnostics.todo(format!("'location {location_path}' (with remove_base: false) is simulated using 'if' and 'match' blocks in Ferron 3."));
                    let match_id = rand::random::<u64>();
                    let match_id_str = format!("ferron2__location_{:x}", match_id);
                    statements.push(ferronconf::Statement::MatchBlock(ferronconf::MatchBlock {
                        trailing_comment: None,
                        matcher: match_id_str.clone(),
                        expr: vec![ferronconf::MatcherExpression {
                            left: ferronconf::Operand::Identifier(
                                vec!["request".to_string(), "uri".to_string(), "path".to_string()],
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                            right: ferronconf::Operand::String(
                                format!(
                                    "^{}(?:$|/)",
                                    regex_syntax::escape(location_path.trim_end_matches('/'))
                                ),
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                            op: ferronconf::Operator::Regex,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }],
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "if".to_string(),
                        args: vec![ferronconf::Value::String(
                            match_id_str,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: Some(process_block(
                            node.children.as_ref().ok_or_else(|| {
                                anyhow::anyhow!("location block must have children")
                            })?,
                            snippets,
                            diagnostics,
                        )?),
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }

            // Snippets
            "use" => {
                let value = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::String(value) => Some(value),
                        _ => None,
                    })
                    .ok_or(anyhow::anyhow!("snippet node must have a value"))?;
                if let Some(snippet) = snippets.get(&value.to_string()).cloned() {
                    statements.extend(process_block(&snippet, snippets, diagnostics)?.statements);
                } else {
                    return Err(anyhow::anyhow!("snippet not found: {}", value));
                }
            }

            // HTTP protocol & performance
            "default_http_port" => {
                let default_http_port = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::Integer(v) => Some(*v as i64),
                    _ => None,
                });
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "default_http_port".to_string(),
                    args: vec![if let Some(default_http_port) = default_http_port {
                        ferronconf::Value::Integer(
                            default_http_port,
                            ferronconf::Span { line: 0, column: 0 },
                        )
                    } else {
                        ferronconf::Value::Boolean(false, ferronconf::Span { line: 0, column: 0 })
                    }],
                    block: None,
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "default_https_port" => {
                let default_http_port = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::Integer(v) => Some(*v as i64),
                    _ => None,
                });
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: "default_http_port".to_string(),
                    args: vec![if let Some(default_http_port) = default_http_port {
                        ferronconf::Value::Integer(
                            default_http_port,
                            ferronconf::Span { line: 0, column: 0 },
                        )
                    } else {
                        ferronconf::Value::Boolean(false, ferronconf::Span { line: 0, column: 0 })
                    }],
                    block: None,
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "protocols" => {
                let protocols = node
                    .entries
                    .iter()
                    .filter_map(|e| match &e.value {
                        kdlite::dom::Value::String(s) => Some(s.to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                nested_directives
                    .entry("http".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "protocols".to_string(),
                        args: protocols
                            .iter()
                            .map(|p| {
                                ferronconf::Value::String(
                                    p.to_string(),
                                    ferronconf::Span { line: 0, column: 0 },
                                )
                            })
                            .collect::<Vec<_>>(),
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "timeout" => {
                let timeout = node
                    .entries
                    .first()
                    .and_then(|e| duration_kdl_to_ferron(&e.value))
                    .ok_or_else(|| {
                        anyhow::anyhow!("timeout directive must have timeout duration")
                    })?;
                nested_directives
                    .entry("http".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "timeout".to_string(),
                        args: vec![timeout],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "h2_idle_timeout" => {
                let idle_timeout = node
                    .entries
                    .first()
                    .and_then(|e| duration_kdl_to_ferron(&e.value))
                    .ok_or_else(|| {
                        anyhow::anyhow!("h2_idle_timeout directive must have timeout duration")
                    })?;
                nested_directives
                    .entry("http".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "h2_idle_timeout".to_string(),
                        args: vec![idle_timeout],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "h2_initial_window_size"
            | "h2_max_frame_size"
            | "h2_max_concurrent_streams"
            | "h2_max_header_list_size" => {
                let value = node
                    .entries
                    .first()
                    .and_then(|e| duration_kdl_to_ferron(&e.value))
                    .ok_or_else(|| {
                        anyhow::anyhow!("HTTP/2 integer directive must have integer value")
                    })?;
                nested_directives
                    .entry("http".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: node.name().to_string(),
                        args: vec![value],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "h2_enable_connect_protocol" | "protocol_proxy" => {
                let value = node.entries.first().is_some_and(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                nested_directives
                    .entry("http".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: node.name().to_string(),
                        args: vec![ferronconf::Value::Boolean(
                            value,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "buffer_request" | "buffer_response" => {
                let value = node
                    .entries
                    .first()
                    .and_then(|e| match e.value {
                        kdlite::dom::Value::Integer(i) => Some(i),
                        _ => None,
                    })
                    .ok_or_else(|| anyhow::anyhow!("Invalid value for buffer size"))?;
                nested_directives
                    .entry("http".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: node.name().to_string(),
                        args: vec![ferronconf::Value::Integer(
                            value as i64,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }

            // Networking & system
            "listen_ip" => {
                let timeout = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::String(s) => Some(s.to_string()),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("listen_ip directive must have a string value")
                    })?;
                nested_directives
                    .entry("tcp".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "listen_ip".to_string(),
                        args: vec![ferronconf::Value::String(
                            timeout,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "io_uring" => {
                let value = node.entries.first().is_some_and(|e| match e.value {
                    kdlite::dom::Value::Bool(i) => i,
                    _ => true,
                });
                nested_directives
                    .entry("runtime".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "io_uring".to_string(),
                        args: vec![ferronconf::Value::Boolean(
                            value,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "tcp_send_buffer" => {
                let default_http_port = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::Integer(v) => Some(*v as i64),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("tcp_send_buffer directive must have a buffer size")
                    })?;
                nested_directives
                    .entry("tcp".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "send_buf".to_string(),
                        args: vec![ferronconf::Value::Integer(
                            default_http_port,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }
            "tcp_recv_buffer" => {
                let default_http_port = node
                    .entries
                    .first()
                    .and_then(|e| match &e.value {
                        kdlite::dom::Value::Integer(v) => Some(*v as i64),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("tcp_recv_buffer directive must have a buffer size")
                    })?;
                nested_directives
                    .entry("tcp".to_string())
                    .or_insert_with(|| ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    })
                    .statements
                    .push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "recv_buf".to_string(),
                        args: vec![ferronconf::Value::Integer(
                            default_http_port,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
            }

            // Routing & URL processing
            "header" => {
                let name = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let value = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(
                        convert_placeholders_into_interpolated_strings(s, diagnostics),
                    ),
                    _ => None,
                });
                if let (Some(name), Some(value)) = (name, value) {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "header".to_string(),
                        args: vec![
                            ferronconf::Value::String(
                                name,
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                            value,
                        ],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                } else {
                    diagnostics.warn(format!(
                        "Directive '{}' was ignored because it is missing a name or value.",
                        node.name()
                    ));
                }
            }
            "header_remove" => {
                let name = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let Some(name) = name {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "header".to_string(),
                        args: vec![ferronconf::Value::String(
                            format!("-{}", name),
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "header_replace" => {
                let name = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let value = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(
                        convert_placeholders_into_interpolated_strings(s, diagnostics),
                    ),
                    _ => None,
                });
                if let (Some(name), Some(value)) = (name, value) {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "header".to_string(),
                        args: vec![
                            ferronconf::Value::String(
                                name,
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                            value,
                        ],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                } else {
                    diagnostics.warn(format!(
                        "Directive '{}' was ignored because it is missing a name or value.",
                        node.name()
                    ));
                }
            }
            "server_administrator_email" => {
                if let Some(e) = node.entries.first() {
                    if let kdlite::dom::Value::String(s) = &e.value {
                        statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                            trailing_comment: None,
                            name: "admin_email".to_string(),
                            args: vec![ferronconf::Value::String(
                                s.to_string(),
                                ferronconf::Span { line: 0, column: 0 },
                            )],
                            block: None,
                            span: ferronconf::Span { line: 0, column: 0 },
                        }));
                    }
                }
            }
            "error_page" => {
                let code = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::Integer(i) => Some(*i as i64),
                    _ => None,
                });
                let path = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                if let (Some(code), Some(path)) = (code, path) {
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "error_page".to_string(),
                        args: vec![
                            ferronconf::Value::Integer(
                                code,
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                            ferronconf::Value::String(
                                path,
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                        ],
                        block: None,
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "wwwredirect" => {
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                if enabled {
                    // There isn't a direct replacement for "wwwredirect",
                    // so let's simulate it using "status" and "if"
                    diagnostics.todo("'wwwredirect' is simulated using 'if' and 'status 301' blocks in Ferron 3.");
                    let match_id = rand::random::<u64>();
                    let match_id_str = format!("ferron2__wwwredirect_{:x}", match_id);

                    // match <match_id_str> {
                    //   request.host !~ "^www\\."
                    // }
                    statements.push(ferronconf::Statement::MatchBlock(ferronconf::MatchBlock {
                        trailing_comment: None,
                        matcher: match_id_str.clone(),
                        expr: vec![ferronconf::MatcherExpression {
                            left: ferronconf::Operand::Identifier(
                                vec!["request".to_string(), "host".to_string()],
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                            op: ferronconf::Operator::NotRegex,
                            right: ferronconf::Operand::String(
                                "^www\\.".to_string(),
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                            span: ferronconf::Span { line: 0, column: 0 },
                        }],
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));

                    // if <match_id_str> {
                    //   status 301 {
                    //     location "{{request.scheme}}://www.{{request.host}}{{request.uri}}"
                    //   }
                    // }
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "if".to_string(),
                        args: vec![ferronconf::Value::String(
                            match_id_str,
                            ferronconf::Span { line: 0, column: 0 },
                        )],
                        block: Some(ferronconf::Block {
                            trailing_comments: HashMap::new(),
                            blank_lines_before: HashMap::new(),
                            statements: vec![ferronconf::Statement::Directive(
                                ferronconf::Directive {
                                    trailing_comment: None,
                                    name: "status".to_string(),
                                    args: vec![ferronconf::Value::Integer(
                                        301,
                                        ferronconf::Span { line: 0, column: 0 },
                                    )],
                                    block: Some(ferronconf::Block {
                                        trailing_comments: HashMap::new(),
                                        blank_lines_before: HashMap::new(),
                                        statements: vec![ferronconf::Statement::Directive(
                                            ferronconf::Directive {
                                                trailing_comment: None,
                                                name: "location".to_string(),
                                                args: vec![ferronconf::Value::InterpolatedString(
                                                    vec![
                                                        ferronconf::StringPart::Expression(vec![
                                                            "request".to_string(),
                                                            "scheme".to_string(),
                                                        ]),
                                                        ferronconf::StringPart::Literal(
                                                            "://www.".to_string(),
                                                        ),
                                                        ferronconf::StringPart::Expression(vec![
                                                            "request".to_string(),
                                                            "host".to_string(),
                                                        ]),
                                                        ferronconf::StringPart::Expression(vec![
                                                            "request".to_string(),
                                                            "uri".to_string(),
                                                        ]),
                                                    ],
                                                    ferronconf::Span { line: 0, column: 0 },
                                                )],
                                                block: None,
                                                span: ferronconf::Span { line: 0, column: 0 },
                                            },
                                        )],
                                        span: ferronconf::Span { line: 0, column: 0 },
                                    }),
                                    span: ferronconf::Span { line: 0, column: 0 },
                                },
                            )],
                            span: ferronconf::Span { line: 0, column: 0 },
                        }),
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }
            "allow_double_slashes"
            | "no_redirect_to_https"
            | "rewrite_log"
            | "no_trailing_redirect"
            | "disable_url_sanitizer" => {
                let name = match node.name() {
                    "allow_double_slashes" => "allow_double_slashes",
                    "no_redirect_to_https" => "https_redirect",
                    "rewrite_log" => "rewrite_log",
                    "no_trailing_redirect" => "trailing_slash_redirect",
                    "disable_url_sanitizer" => "url_sanitize",
                    _ => unreachable!(),
                };
                let enabled = node.entries.first().is_none_or(|e| match e.value {
                    kdlite::dom::Value::Bool(b) => b,
                    _ => true,
                });
                let val = if node.name() == "no_redirect_to_https"
                    || node.name() == "no_trailing_redirect"
                    || node.name() == "disable_url_sanitizer"
                {
                    !enabled
                } else {
                    enabled
                };
                statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                    trailing_comment: None,
                    name: name.to_string(),
                    args: vec![ferronconf::Value::Boolean(
                        val,
                        ferronconf::Span { line: 0, column: 0 },
                    )],
                    block: None,
                    span: ferronconf::Span { line: 0, column: 0 },
                }));
            }
            "rewrite" => {
                let regex = node.entries.first().and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });
                let replacement = node.entries.get(1).and_then(|e| match &e.value {
                    kdlite::dom::Value::String(s) => Some(s.to_string()),
                    _ => None,
                });

                if let (Some(regex), Some(replacement)) = (regex, replacement) {
                    if is_backtracking_regex(&regex) {
                        diagnostics.todo(
                            "Directive 'rewrite' may not work correctly, \
                            as it uses backtracking regex syntax."
                                .to_string(),
                        );
                    }
                    let mut block = ferronconf::Block {
                        trailing_comments: HashMap::new(),
                        blank_lines_before: HashMap::new(),
                        statements: vec![],
                        span: ferronconf::Span { line: 0, column: 0 },
                    };
                    for entry in &node.entries[2..] {
                        if let Some(key) = entry.key() {
                            if let kdlite::dom::Value::Bool(b) = &entry.value {
                                block.statements.push(ferronconf::Statement::Directive(
                                    ferronconf::Directive {
                                        trailing_comment: None,
                                        name: key.to_string(),
                                        args: vec![ferronconf::Value::Boolean(
                                            *b,
                                            ferronconf::Span { line: 0, column: 0 },
                                        )],
                                        block: None,
                                        span: ferronconf::Span { line: 0, column: 0 },
                                    },
                                ));
                            }
                        }
                    }
                    statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
                        trailing_comment: None,
                        name: "rewrite".to_string(),
                        args: vec![
                            ferronconf::Value::String(
                                regex,
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                            ferronconf::Value::String(
                                replacement,
                                ferronconf::Span { line: 0, column: 0 },
                            ),
                        ],
                        block: if block.statements.is_empty() {
                            None
                        } else {
                            Some(block)
                        },
                        span: ferronconf::Span { line: 0, column: 0 },
                    }));
                }
            }

            // Unsupported
            unsupported => {
                diagnostics.todo(format!("Unsupported directive: {unsupported}"));
                diagnostics.warn(format!(
                    "Directive '{unsupported}' is not supported and was ignored."
                ));
            }
        }
    }

    for (key, block) in nested_directives {
        statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
            trailing_comment: None,
            name: key,
            args: vec![],
            block: Some(block),
            span: ferronconf::Span { line: 0, column: 0 },
        }));
    }

    if observability_log.statements.iter().any(|s| match s {
        ferronconf::Statement::Directive(d) => d.name == "provider",
        _ => false,
    }) {
        statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
            trailing_comment: None,
            name: "observability".to_string(),
            args: vec![],
            block: Some(observability_log),
            span: ferronconf::Span { line: 0, column: 0 },
        }));
    }
    if observability_error_log.statements.iter().any(|s| match s {
        ferronconf::Statement::Directive(d) => d.name == "provider",
        _ => false,
    }) {
        statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
            trailing_comment: None,
            name: "observability".to_string(),
            args: vec![],
            block: Some(observability_error_log),
            span: ferronconf::Span { line: 0, column: 0 },
        }));
    }
    if observability_otlp.statements.iter().any(|s| match s {
        ferronconf::Statement::Directive(d) => d.name == "provider",
        _ => false,
    }) {
        statements.push(ferronconf::Statement::Directive(ferronconf::Directive {
            trailing_comment: None,
            name: "observability".to_string(),
            args: vec![],
            block: Some(observability_otlp),
            span: ferronconf::Span { line: 0, column: 0 },
        }));
    }

    Ok(ferronconf::Block {
        trailing_comments: HashMap::new(),
        blank_lines_before: HashMap::new(),
        statements,
        span: ferronconf::Span { line: 0, column: 0 },
    })
}

fn is_backtracking_regex(regex_str: &str) -> bool {
    regex_str.contains("(?=")
        || regex_str.contains("(?<")
        || regex_str.contains("(?!")
        || regex_str
            .chars()
            .zip(regex_str.chars().skip(1))
            .any(|(ch1, ch2)| ch1 == '\\' && ch2.is_ascii_digit())
}

fn duration_kdl_to_ferron(duration: &kdlite::dom::Value) -> Option<ferronconf::Value> {
    match duration {
        kdlite::dom::Value::Integer(i) => Some(ferronconf::Value::String(
            {
                // Ferron 3 support "h" (hours), "m" (minutes), "s" (seconds) and "d" (days) suffixes
                // Ferron 2 durations are in milliseconds
                format!("{}s", i / 1000)
            },
            ferronconf::Span { line: 0, column: 0 },
        )),
        kdlite::dom::Value::String(s) => Some(ferronconf::Value::String(
            s.to_string(),
            ferronconf::Span { line: 0, column: 0 },
        )),
        _ => None,
    }
}

fn convert_placeholders_into_interpolated_strings(
    templated: &str,
    diagnostics: &mut MigrationDiagnostics,
) -> ferronconf::Value {
    let mut parts: Vec<ferronconf::StringPart> = Vec::new();
    let mut remaining = templated.to_string();
    while let Some(start) = remaining.find('{') {
        if let Some(end) = remaining[start + 1..].find('}') {
            let placeholder = &remaining[start + 1..start + end + 1];
            if start > 0 {
                parts.push(ferronconf::StringPart::Literal(
                    remaining[..start].to_string(),
                ));
            }
            let resolved: Option<String> = match placeholder {
                "path" => Some("request.uri.path".to_string()),
                "path_and_query" => Some("request.uri".to_string()),
                "method" => Some("request.method".to_string()),
                "version" => Some("request.version".to_string()),
                "scheme" => Some("request.scheme".to_string()),
                "client_ip" => Some("remote.ip".to_string()),
                "client_port" => Some("remote.port".to_string()),
                "client_ip_canonical" => Some("remote.ip".to_string()), // Automatically canonicalized
                "server_ip" => Some("server.ip".to_string()),
                "server_port" => Some("server.port".to_string()),
                "server_ip_canonical" => Some("server.ip".to_string()), // Automatically canonicalized
                s if s.starts_with("header:") => Some(format!(
                    "request.header.{}",
                    s[7..].to_lowercase().replace("-", "_")
                )),
                _ => None,
            };
            if let Some(resolved) = resolved {
                parts.push(ferronconf::StringPart::Expression(
                    resolved.split('.').map(String::from).collect::<Vec<_>>(),
                ));
            } else {
                diagnostics.todo(format!("Unknown placeholder {{{placeholder}}} was ignored or kept as-is. Please verify manual conversion."));
                parts.push(ferronconf::StringPart::Literal(format!(
                    "{{{placeholder}}}",
                )));
            }
            remaining = remaining.split_off(start + end + 2);
        } else {
            break;
        }
    }
    if !remaining.is_empty() {
        parts.push(ferronconf::StringPart::Literal(remaining));
    }
    if parts.is_empty() {
        return ferronconf::Value::String("".to_string(), ferronconf::Span { line: 0, column: 0 });
    } else if parts.len() == 1 {
        if let ferronconf::StringPart::Literal(literal) = &parts[0] {
            return ferronconf::Value::String(
                literal.to_string(),
                ferronconf::Span { line: 0, column: 0 },
            );
        }
    }

    ferronconf::Value::InterpolatedString(parts, ferronconf::Span { line: 0, column: 0 })
}
