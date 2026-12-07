//! Workspace approval policy. Selectors here describe normalized resources;
//! the executor binds each concrete effect before consulting the policy.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Ask,
    Deny,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Read,
    Write,
    Delete,
    Execute,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Selector {
    Path {
        relative: PathBuf,
        subtree: bool,
    },
    Command {
        program: PathBuf,
        argv_prefix: Vec<String>,
    },
    Domain {
        host: String,
        port: u16,
        direct_subdomains: bool,
    },
}

impl Selector {
    /// The entire other selector must be within this one. In particular,
    /// a direct-subdomain rule covers neither its apex nor a deeper wildcard.
    pub fn contains(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Path { relative, subtree },
                Self::Path {
                    relative: candidate,
                    subtree: children,
                },
            ) => {
                (*subtree && candidate.starts_with(relative))
                    || (!children && candidate == relative)
            }
            (
                Self::Command {
                    program,
                    argv_prefix,
                },
                Self::Command {
                    program: candidate,
                    argv_prefix: args,
                },
            ) => program == candidate && args.starts_with(argv_prefix),
            (
                Self::Domain {
                    host,
                    port,
                    direct_subdomains,
                },
                Self::Domain {
                    host: candidate,
                    port: target_port,
                    direct_subdomains: wildcard,
                },
            ) if port == target_port => {
                if direct_subdomains == wildcard {
                    candidate == host
                } else {
                    *direct_subdomains
                        && candidate
                            .split_once('.')
                            .is_some_and(|(_, parent)| parent == host)
                }
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ResourceRule {
    pub operation: Operation,
    pub selector: Selector,
    pub decision: Decision,
}

impl ResourceRule {
    pub fn overlaps(&self, other: &Self) -> bool {
        self.operation == other.operation
            && (self.selector.contains(&other.selector) || other.selector.contains(&self.selector))
    }
}
