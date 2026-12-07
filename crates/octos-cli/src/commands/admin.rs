//! Admin commands for tenant, tunnel, and operator management.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Subcommand};
use colored::Colorize;
use eyre::{Result, bail};
use uuid::Uuid;

use super::Executable;
use crate::admin_token_store::AdminTokenStore;
use crate::smtp_secret_store::SmtpSecretStore;
use crate::tenant::{TenantConfig, TenantStatus, TenantStore, render_frpc_config};

const DEFAULT_ADMIN_BASE_URL: &str = "http://127.0.0.1:50080";

/// Admin commands for tenant and tunnel management.
#[derive(Debug, Args)]
pub struct AdminCommand {
    #[command(subcommand)]
    pub action: AdminAction,
}

#[derive(Debug, Subcommand)]
pub enum AdminAction {
    /// Create a new tunnel tenant (assigns subdomain, auth token, and SSH port).
    CreateTenant {
        /// Tenant name (used as subdomain and ID).
        #[arg(long)]
        name: String,
        /// Base domain for the tunnel (default: octos-cloud.org).
        #[arg(long, default_value = "octos-cloud.org")]
        domain: String,
        /// frps relay server address (IP or hostname). Required: there is
        /// no built-in default relay.
        #[arg(long)]
        server: String,
        /// frps control port.
        #[arg(long, default_value = "7000")]
        port: u16,
        /// Local octos serve port on the tenant machine. Matches the
        /// `octos serve` default (see serve.rs / issue #417).
        #[arg(long, default_value = "50080")]
        local_port: u16,
        /// Dashboard auth token (auto-generated if not provided).
        #[arg(long)]
        auth_token: Option<String>,
        /// Data directory override.
        #[arg(long)]
        data_dir: Option<std::path::PathBuf>,
    },
    /// List all registered tunnel tenants.
    ListTenants {
        /// Data directory override.
        #[arg(long)]
        data_dir: Option<std::path::PathBuf>,
    },
    /// Delete a tunnel tenant.
    DeleteTenant {
        /// Tenant ID to delete.
        name: String,
        /// Data directory override.
        #[arg(long)]
        data_dir: Option<std::path::PathBuf>,
    },
    /// Show the frpc config for a tenant.
    ShowTenantConfig {
        /// Tenant ID.
        name: String,
        /// Base domain for the tunnel.
        #[arg(long, default_value = "octos-cloud.org")]
        domain: String,
        /// frps relay server address. Required: there is no built-in
        /// default relay.
        #[arg(long)]
        server: String,
        /// frps control port.
        #[arg(long, default_value = "7000")]
        port: u16,
        /// Shared FRPS auth token for the central host.
        #[arg(long)]
        frps_token: Option<String>,
        /// Data directory override.
        #[arg(long)]
        data_dir: Option<std::path::PathBuf>,
    },
    /// Reset the admin token, restoring bootstrap-token auth on the next request.
    ResetToken {
        /// Data directory. Defaults to the value used by `octos serve`.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Write the SMTP password to `{data_dir}/smtp_secret.json` (0600).
    /// Replaces the `SMTP_PASSWORD` environment variable for OTP email delivery.
    SetSmtpPassword {
        /// Data directory. Defaults to the value used by `octos serve`.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Show a condensed operator view of runtime observability counters.
    OperatorSummary {
        /// Base URL of the running octos API.
        #[arg(long)]
        base_url: Option<String>,
        /// Admin or user bearer token for the API.
        #[arg(long)]
        auth_token: Option<String>,
        /// Emit raw JSON instead of a human summary.
        #[arg(long)]
        json: bool,
    },
}

fn open_tenant_store(data_dir: Option<PathBuf>) -> Result<TenantStore> {
    TenantStore::open(&super::resolve_data_dir(data_dir)?)
}

fn confirm_action(prompt: &str) -> Result<bool> {
    print!("{prompt}");
    std::io::stdout().flush().ok();
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    let answer = input.trim();
    if !answer.eq_ignore_ascii_case("y") && !answer.eq_ignore_ascii_case("yes") {
        println!("Cancelled.");
        return Ok(false);
    }
    Ok(true)
}

impl Executable for AdminCommand {
    fn execute(self) -> Result<()> {
        match self.action {
            AdminAction::CreateTenant {
                name,
                domain,
                server: _,
                port: _,
                local_port,
                auth_token: auth_token_arg,
                data_dir,
            } => {
                let store = open_tenant_store(data_dir)?;

                // Check for duplicate
                if store.get(&name)?.is_some() {
                    bail!("tenant '{name}' already exists");
                }

                let ssh_port = store.next_ssh_port()?;
                let auth_token = auth_token_arg.unwrap_or_else(|| {
                    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
                });
                let now = chrono::Utc::now();

                let tenant = TenantConfig {
                    id: name.clone(),
                    name: name.clone(),
                    subdomain: name.clone(),
                    tunnel_token: String::new(),
                    ssh_port,
                    local_port,
                    auth_token: auth_token.clone(),
                    owner: String::new(),
                    status: TenantStatus::Pending,
                    created_at: now,
                    updated_at: now,
                };

                store.save(&tenant)?;

                println!("Tenant created:");
                println!("  ID:         {}", tenant.id);
                println!("  Subdomain:  {}.{}", tenant.subdomain, domain);
                println!("  SSH port:   {}", tenant.ssh_port);
                println!("  Auth token: {auth_token}");
                println!();
                println!("Bootstrap the Mac Mini:");
                println!(
                    "  ./scripts/frp/bootstrap-tenant.sh {} <user@host> --password <pw>",
                    tenant.id
                );
                println!();
                println!("Dashboard will be at:");
                println!("  http://{}.{}", tenant.subdomain, domain);
                println!("  Auth token: {auth_token}");

                Ok(())
            }
            AdminAction::ListTenants { data_dir } => {
                let tenants = open_tenant_store(data_dir)?.list()?;

                if tenants.is_empty() {
                    println!("No tenants registered.");
                    return Ok(());
                }

                println!(
                    "{:<16} {:<24} {:<8} {:<10} {:<10}",
                    "ID", "SUBDOMAIN", "SSH", "STATUS", "CREATED"
                );
                for t in &tenants {
                    println!(
                        "{:<16} {:<24} {:<8} {:<10} {:<10}",
                        t.id,
                        t.subdomain,
                        t.ssh_port,
                        t.status,
                        t.created_at.format("%Y-%m-%d"),
                    );
                }
                println!("\n{} tenant(s)", tenants.len());

                Ok(())
            }
            AdminAction::DeleteTenant { name, data_dir } => {
                if open_tenant_store(data_dir)?.delete(&name)? {
                    println!("Tenant '{name}' deleted.");
                } else {
                    println!("Tenant '{name}' not found.");
                }

                Ok(())
            }
            AdminAction::ShowTenantConfig {
                name,
                domain,
                server,
                port,
                frps_token,
                data_dir,
            } => {
                let tenant = open_tenant_store(data_dir)?
                    .get(&name)?
                    .ok_or_else(|| eyre::eyre!("tenant '{name}' not found"))?;

                let frps_token = frps_token
                    .or_else(|| std::env::var("FRPS_TOKEN").ok())
                    .ok_or_else(|| {
                        eyre::eyre!(
                            "shared FRPS token is required; pass --frps-token or set FRPS_TOKEN"
                        )
                    })?;

                println!(
                    "{}",
                    render_frpc_config(&tenant, &server, port, &domain, &frps_token)
                );

                Ok(())
            }
            AdminAction::ResetToken { data_dir, yes } => {
                let data_dir = super::resolve_data_dir(data_dir)?;
                let store = AdminTokenStore::new(&data_dir);
                if !yes
                    && !confirm_action(&format!(
                        "Reset admin token at {}? [y/N]: ",
                        store.path().display()
                    ))?
                {
                    return Ok(());
                }
                run_reset_token(&data_dir)?;
                println!(
                    "Admin token reset. The next request will accept the bootstrap token from config/env."
                );
                Ok(())
            }
            AdminAction::SetSmtpPassword { data_dir, yes } => {
                let data_dir = super::resolve_data_dir(data_dir)?;
                let store = SmtpSecretStore::new(&data_dir);
                if !yes
                    && !confirm_action(&format!(
                        "Set SMTP password in {}? [y/N]: ",
                        store.path().display()
                    ))?
                {
                    return Ok(());
                }
                use std::io::IsTerminal as _;
                if std::io::stdin().is_terminal() {
                    // rpassword isn't in the workspace yet. Warn the operator
                    // that the password will be echoed, and read a plain line.
                    eprintln!(
                        "Warning: input will be echoed to the terminal. Paste a throwaway \
                         password, then rotate it with your SMTP provider afterwards if needed."
                    );
                    print!("SMTP password: ");
                    std::io::stdout().flush().ok();
                }
                let mut pw = String::new();
                std::io::stdin().read_line(&mut pw)?;
                let password = pw.trim_end_matches(['\r', '\n']);
                if password.is_empty() {
                    bail!("empty password; aborting");
                }
                run_set_smtp_password(&data_dir, password)?;
                println!("SMTP password saved at {}", store.path().display());
                Ok(())
            }
            AdminAction::OperatorSummary {
                base_url,
                auth_token,
                json,
            } => {
                let base_url = resolve_base_url(base_url);
                let auth_token = resolve_auth_token(auth_token);
                let summary = fetch_operator_summary(&base_url, auth_token.as_deref())?;

                if json {
                    println!("{}", serde_json::to_string_pretty(&summary)?);
                } else {
                    print_operator_summary(&base_url, &summary);
                }

                Ok(())
            }
        }
    }
}

/// Delete the admin token file under `data_dir`, returning Ok if the file is
/// absent. Factored out of the `ResetToken` handler for testability.
pub(crate) fn run_reset_token(data_dir: &Path) -> Result<()> {
    AdminTokenStore::new(data_dir).clear()
}

/// Persist `password` to `{data_dir}/smtp_secret.json`. Factored out of the
/// `SetSmtpPassword` handler for testability.
pub(crate) fn run_set_smtp_password(data_dir: &Path, password: &str) -> Result<()> {
    SmtpSecretStore::new(data_dir).save(password)
}

fn resolve_base_url(cli_value: Option<String>) -> String {
    cli_value
        .or_else(|| std::env::var("OCTOS_BASE_URL").ok())
        .or_else(|| std::env::var("OCTOS_TEST_URL").ok())
        .unwrap_or_else(|| DEFAULT_ADMIN_BASE_URL.to_string())
}

fn resolve_auth_token(cli_value: Option<String>) -> Option<String> {
    cli_value
        .or_else(|| std::env::var("OCTOS_AUTH_TOKEN").ok())
        .filter(|value| !value.trim().is_empty())
}

fn fetch_operator_summary(base_url: &str, auth_token: Option<&str>) -> Result<serde_json::Value> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let url = format!(
        "{}/api/admin/operator/summary",
        base_url.trim_end_matches('/')
    );
    let mut request = client.get(url);
    if let Some(token) = auth_token {
        request = request.bearer_auth(token);
    }

    let response = request.send()?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().unwrap_or_default();
        bail!(
            "operator summary request failed: {status} {}",
            body.lines().next().unwrap_or_default()
        );
    }

    Ok(response.json()?)
}

fn print_operator_summary(base_url: &str, summary: &serde_json::Value) {
    print!("{}", render_operator_summary(base_url, summary));
}

fn render_section_header(output: &mut String, title: &str) {
    output.push('\n');
    writeln!(output, "{}", title.cyan().bold()).unwrap();
    writeln!(output, "{}", "─".repeat(60).dimmed()).unwrap();
}

fn json_u64(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> u64 {
    map.get(key)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

fn json_str<'a>(map: &'a serde_json::Map<String, serde_json::Value>, key: &str) -> Option<&'a str> {
    map.get(key).and_then(serde_json::Value::as_str)
}

fn render_operator_summary(base_url: &str, summary: &serde_json::Value) -> String {
    const BREAKDOWNS: &[(&str, &str)] = &[
        ("retry_reasons", "Retry Reasons"),
        ("timeout_reasons", "Timeout Reasons"),
        ("duplicate_suppressions", "Duplicate Suppressions"),
        ("child_session_orphans", "Child Session Orphans"),
        ("workflow_phase_transitions", "Workflow Phase Transitions"),
        ("result_delivery", "Result Delivery"),
        ("session_replay", "Session Replay"),
    ];
    let mut output = String::new();
    writeln!(&mut output, "{}", "octos Operator Summary".cyan().bold()).unwrap();
    writeln!(&mut output, "{}", "═".repeat(60)).unwrap();
    writeln!(&mut output, "{}: {}", "Base URL".green(), base_url).unwrap();
    writeln!(
        &mut output,
        "{}: {}",
        "Metrics".green(),
        if summary
            .get("available")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            "available".green().to_string()
        } else {
            "no samples yet".yellow().to_string()
        }
    )
    .unwrap();

    render_collection_section(&mut output, summary);
    render_source_activity_section(&mut output, summary);
    render_totals_section(&mut output, summary);
    for (key, title) in BREAKDOWNS {
        render_breakdown_section(&mut output, summary, key, title);
    }
    output
}

fn render_collection_section(output: &mut String, summary: &serde_json::Value) {
    let Some(collection) = summary
        .get("collection")
        .and_then(serde_json::Value::as_object)
    else {
        return;
    };

    render_section_header(output, "Coverage");
    for (label, key) in [
        ("running-gateways", "running_gateways"),
        (
            "configuration-error-gateways",
            "configuration_error_gateways",
        ),
        ("gateways-with-api-port", "gateways_with_api_port"),
        ("gateways-missing-api-port", "gateways_missing_api_port"),
        ("scrape-failures", "scrape_failures"),
        ("sources-observed", "sources_observed"),
        ("sources-with-metrics", "sources_with_metrics"),
        ("sources-without-metrics", "sources_without_metrics"),
    ] {
        writeln!(output, "  {label:<28} {}", json_u64(collection, key)).unwrap();
    }

    let partial = collection
        .get("partial")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    writeln!(
        output,
        "  {:<28} {}",
        "collection",
        if partial {
            "partial".yellow().to_string()
        } else {
            "complete".green().to_string()
        }
    )
    .unwrap();
}

fn render_source_activity_section(output: &mut String, summary: &serde_json::Value) {
    let Some(rows) = summary
        .get("sources")
        .and_then(serde_json::Value::as_array)
        .filter(|r| !r.is_empty())
    else {
        return;
    };

    render_section_header(output, "Runtime Sources");

    for object in rows.iter().filter_map(serde_json::Value::as_object) {
        let scope = json_str(object, "scope").unwrap_or("unknown");
        let label = match json_str(object, "profile_id") {
            Some(profile_id) => format!("{scope}:{profile_id}"),
            None => scope.to_string(),
        };
        let scrape_status = json_str(object, "scrape_status").unwrap_or("unknown");
        let sample_count = json_u64(object, "sample_count");
        let opt_u64 = |k| {
            object
                .get(k)
                .and_then(serde_json::Value::as_u64)
                .map_or_else(|| "-".to_string(), |v| v.to_string())
        };
        let (pid, api_port) = (opt_u64("pid"), opt_u64("api_port"));
        let uptime = object
            .get("uptime_secs")
            .and_then(serde_json::Value::as_i64)
            .map_or_else(|| "-".to_string(), format_uptime);
        let totals = object
            .get("totals")
            .and_then(serde_json::Value::as_object)
            .map(render_source_totals)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "no operator counters".to_string());

        writeln!(
            output,
            "  {label:<24} pid={pid} api={api_port} scrape={scrape_status} samples={sample_count} uptime={uptime} {totals}"
        )
        .unwrap();

        if let Some(error) = json_str(object, "scrape_error").filter(|e| !e.is_empty()) {
            writeln!(output, "  {:<24} error={}", "", error).unwrap();
        }
    }
}

fn render_totals_section(output: &mut String, summary: &serde_json::Value) {
    render_section_header(output, "Totals");
    if let Some(totals) = summary.get("totals").and_then(serde_json::Value::as_object) {
        for (key, value) in totals {
            let count = value.as_u64().unwrap_or(0);
            writeln!(output, "  {:<28} {}", key.replace('_', "-"), count).unwrap();
        }
    }
}

fn render_breakdown_section(
    output: &mut String,
    summary: &serde_json::Value,
    key: &str,
    title: &str,
) {
    let Some(rows) = summary
        .get("breakdowns")
        .and_then(|value| value.get(key))
        .and_then(serde_json::Value::as_array)
        .filter(|r| !r.is_empty())
    else {
        return;
    };

    render_section_header(output, title);

    for object in rows.iter().filter_map(serde_json::Value::as_object) {
        let count = json_u64(object, "count");
        let dims = object
            .iter()
            .filter(|(name, _)| *name != "count")
            .map(|(name, value)| format!("{name}={}", value.as_str().unwrap_or("unknown")))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(output, "  {dims:<48} {count}").unwrap();
    }
}

fn render_source_totals(totals: &serde_json::Map<String, serde_json::Value>) -> String {
    let mut active = totals
        .iter()
        .filter_map(|(name, value)| {
            let count = value.as_u64().unwrap_or(0);
            (count > 0).then(|| format!("{}={count}", name.replace('_', "-")))
        })
        .collect::<Vec<_>>();
    active.sort();
    active.join(", ")
}

fn format_uptime(uptime_secs: i64) -> String {
    if uptime_secs < 60 {
        return format!("{uptime_secs}s");
    }
    let minutes = uptime_secs / 60;
    let seconds = uptime_secs % 60;
    if minutes < 60 {
        return format!("{minutes}m{seconds:02}s");
    }
    let hours = minutes / 60;
    let rem_minutes = minutes % 60;
    format!("{hours}h{rem_minutes:02}m")
}
