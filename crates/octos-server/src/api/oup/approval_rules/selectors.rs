use super::*;
use std::path::Component;

fn invalid() -> RpcError {
    reason("invalid_selector", "Use a bounded workspace path")
}
pub(super) fn normalize(input: wire::Draft) -> Result<ResourceRule> {
    let wire::Draft {
        operation,
        selector,
        decision,
    } = input;
    let selector = match selector {
        wire::Selector::Path { value, scope } if operation != Operation::Execute => {
            if value.is_empty()
                || value.len() > 1024
                || value
                    .chars()
                    .any(|c| c.is_control() || "\\:*?[]%".contains(c))
                || value
                    .split('/')
                    .any(|part| part.is_empty() || part == "." || part == "..")
                || !Path::new(&value)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
            {
                return Err(invalid());
            }
            Selector::Path {
                relative: value.into(),
                subtree: scope == wire::PathScope::Subtree,
            }
        }
        _ => return Err(invalid()),
    };
    Ok(ResourceRule {
        operation,
        decision,
        selector,
    })
}

pub(super) fn display_selector(s: &Selector) -> wire::Selector {
    match s {
        Selector::Path { relative, subtree } => wire::Selector::Path {
            value: relative.display().to_string(),
            scope: if *subtree {
                wire::PathScope::Subtree
            } else {
                wire::PathScope::Exact
            },
        },
        Selector::Domain {
            host,
            port,
            direct_subdomains,
        } => wire::Selector::Domain {
            value: if *port == 443 {
                host.clone()
            } else {
                format!("{host}:{port}")
            },
            scope: if *direct_subdomains {
                wire::DomainScope::Subdomains
            } else {
                wire::DomainScope::Exact
            },
        },
        Selector::Command {
            program,
            argv_prefix,
        } => wire::Selector::Command {
            value: program.display().to_string(),
            argv: argv_prefix.clone(),
            scope: wire::CommandScope::ArgvPrefix,
        },
    }
}

pub(super) fn summary(r: &ResourceRule) -> String {
    let resource = match &r.selector {
        Selector::Path { relative, subtree } => format!(
            "{}{}",
            relative.display(),
            if *subtree { "/**" } else { "" }
        ),
        Selector::Domain {
            host,
            port,
            direct_subdomains,
        } => format!(
            "{}{}:{port}",
            if *direct_subdomains { "*." } else { "" },
            host
        ),
        Selector::Command {
            program,
            argv_prefix,
        } => format!("{} {:?}", program.display(), argv_prefix),
    };
    format!("{:?} {:?} {resource}", r.decision, r.operation)
}
