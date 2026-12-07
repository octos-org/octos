use std::{path::PathBuf, sync::Arc, time::Duration};

use futures::TryStreamExt;
use octos_agent::tools::{
    TOOL_APPROVAL_CTX, Tool, ToolApprovalDecision, ToolApprovalRequest, ToolContext, ToolRegistry,
    ToolResult,
};
use octos_bus::CronService;
use serde::Deserialize;

use super::folder_jobs::{self, Mailbox};

const POLL_SECONDS: u64 = 60;
const UID_WINDOW: u32 = 100;
const MAX_MESSAGES: usize = 5;

#[derive(Deserialize)]
struct Account {
    host: String,
    port: Option<u16>,
    username: String,
    password: String,
}

pub(super) enum Poll {
    Unavailable,
    Ready {
        validity: u32,
        high: u32,
        messages: Vec<(u32, String, String)>,
    },
}

pub(super) fn valid_folder(folder: &str) -> bool {
    !folder.is_empty()
        && folder.len() <= 128
        && folder.is_ascii()
        && !folder.bytes().any(|byte| byte.is_ascii_control())
}

async fn poll(profile: &str, mailbox: &Mailbox) -> eyre::Result<Poll> {
    let namespace = profile.to_ascii_uppercase().replace('-', "_");
    let account: Account = serde_json::from_str(&std::env::var(format!(
        "OCTOS_IMAP_ACCOUNT_{namespace}__{}",
        mailbox.alias
    ))?)?;
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let host = rustls::pki_types::ServerName::try_from(account.host.clone())?;
    let tcp = tokio::net::TcpStream::connect((&*account.host, account.port.unwrap_or(993))).await?;
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(host, tcp)
        .await?;
    let mut client = async_imap::Client::new(tls);
    client
        .read_response()
        .await?
        .ok_or_else(|| eyre::eyre!("IMAP greeting missing"))?;
    let mut session = client
        .login(account.username, account.password)
        .await
        .map_err(|(error, _)| error)?;
    let info = session.examine(&mailbox.folder).await?;
    let validity = info
        .uid_validity
        .filter(|uid| *uid > 0)
        .ok_or_else(|| eyre::eyre!("IMAP UIDVALIDITY missing"))?;
    let latest = info
        .uid_next
        .filter(|uid| *uid > 0)
        .ok_or_else(|| eyre::eyre!("IMAP UIDNEXT missing"))?
        - 1;
    let Some((_, low)) = mailbox.cursor.filter(|(previous, _)| *previous == validity) else {
        return Ok(Poll::Ready {
            validity,
            high: latest,
            messages: Vec::new(),
        });
    };
    if low >= latest {
        return Ok(Poll::Ready {
            validity,
            high: low,
            messages: Vec::new(),
        });
    }
    let mut high = latest.min(low.saturating_add(UID_WINDOW));
    let first = low + 1;
    let uids = session.uid_search(format!("UID {first}:{high}")).await?;
    let mut uids: Vec<_> = uids
        .into_iter()
        .filter(|uid| (first..=high).contains(uid))
        .collect();
    uids.sort_unstable();
    if uids.len() > MAX_MESSAGES {
        high = uids[MAX_MESSAGES - 1];
        uids.truncate(MAX_MESSAGES);
    }
    let mut messages = Vec::new();
    if !uids.is_empty() {
        let sequence = uids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let mut fetched = session
            .uid_fetch(
                sequence,
                "(UID BODY.PEEK[HEADER]<0.2048> BODY.PEEK[TEXT]<0.8192>)",
            )
            .await?;
        while let Some(message) = fetched.try_next().await? {
            if let Some(uid) = message.uid.filter(|uid| uids.contains(uid)) {
                let header = message.header().unwrap_or_default();
                let body = message.text().unwrap_or_default();
                messages.push((
                    uid,
                    String::from_utf8_lossy(&header[..header.len().min(2048)]).into_owned(),
                    String::from_utf8_lossy(&body[..body.len().min(8192)]).into_owned(),
                ));
            }
        }
    }
    messages.sort_by_key(|(uid, _, _)| *uid);
    Ok(Poll::Ready {
        validity,
        high,
        messages,
    })
}

pub(crate) fn start(
    data: PathBuf,
    profile: String,
    service: Arc<CronService>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(POLL_SECONDS)).await;
            if !service.is_running() {
                break;
            }
            if !data.join("mailbox-jobs.json").is_file() {
                continue;
            }
            let jobs =
                folder_jobs::mailboxes(data.clone(), |store| Ok(store.active_mailboxes())).await;
            let Ok(jobs) = jobs else {
                continue;
            };
            for (id, mailbox) in jobs {
                let result =
                    tokio::time::timeout(Duration::from_secs(15), poll(&profile, &mailbox)).await;
                let result = result
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(Poll::Unavailable);
                let (profile, service) = (profile.clone(), service.clone());
                if let Err(error) = folder_jobs::mailboxes(data.clone(), move |store| {
                    store.advance_mailbox(&id, &profile, &mailbox, result, &service)
                })
                .await
                {
                    tracing::warn!(
                        reason = error.reason(),
                        "mailbox trigger state could not be saved"
                    );
                }
            }
        }
    })
}

pub(super) fn restrict_tools(registry: &mut ToolRegistry) {
    let sender = registry.get("send_email").cloned();
    registry
        .retain_builtin(|name| matches!(name, "read_file" | "list_directory" | "glob" | "grep"));
    if let Some(sender) = sender {
        registry.register(ApprovedEmail(sender));
    }
}

struct ApprovedEmail(Arc<dyn Tool>);

#[async_trait::async_trait]
impl Tool for ApprovedEmail {
    fn name(&self) -> &str {
        self.0.name()
    }
    fn description(&self) -> &str {
        self.0.description()
    }
    fn input_schema(&self) -> serde_json::Value {
        self.0.input_schema()
    }

    async fn execute(&self, args: &serde_json::Value) -> eyre::Result<ToolResult> {
        self.execute_with_context(&ToolContext::zero(), args).await
    }

    async fn execute_with_context(
        &self,
        context: &ToolContext,
        args: &serde_json::Value,
    ) -> eyre::Result<ToolResult> {
        let body = serde_json::to_string_pretty(args)?;
        eyre::ensure!(body.len() <= 8192, "Email draft is too large for approval");
        let requester = TOOL_APPROVAL_CTX
            .try_with(Arc::clone)
            .map_err(|_| eyre::eyre!("Email requires an attached approver"))?;
        let decision = requester
            .request_approval(ToolApprovalRequest {
                tool_id: context.tool_id.clone(),
                tool_name: self.name().to_owned(),
                title: "Approve this email".into(),
                body,
                command: None,
                cwd: None,
                once_only: true,
                host_tool: None,
            })
            .await;
        eyre::ensure!(
            decision == ToolApprovalDecision::Approve,
            "Email approval was denied"
        );
        self.0.execute_with_context(context, args).await
    }
}
