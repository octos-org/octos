//! Render the bundled Office format in-process, without admitting plugin executables to Chat.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use eyre::{Result, ensure, eyre};
use octos_agent::tools::{
    ConcurrencyClass, Tool, ToolContext, ToolResult, resolve_path_for_session_scope_write,
};
use serde_json::Value;

pub(super) struct ChatOffice(pub(super) PathBuf);

#[async_trait]
impl Tool for ChatOffice {
    fn name(&self) -> &str {
        "create_office_file"
    }

    fn description(&self) -> &str {
        "Create a downloadable Excel XLSX workbook, Word DOCX document or PowerPoint PPTX presentation in this chat. Use a new filename. Text, tables, spreadsheet formulas and bullet slides are supported. For a requested attachment, pass the created filename to send_file."
    }

    fn input_schema(&self) -> Value {
        let manifest: Value =
            serde_json::from_str(include_str!("../../../app-skills/office/manifest.json"))
                .expect("bundled office manifest");
        let mut schema = manifest["tools"][0]["input_schema"].clone();
        let props = &mut schema["properties"];
        props.as_object_mut().unwrap().remove("images");
        props["slides"]["items"]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("image");
        props["output"]["description"] = "A new filename in this chat, e.g. expenses.xlsx".into();
        props["sheets"]["items"]["properties"]["rows"]["description"] = "Rows of string, number or boolean cells, or objects such as {\"formula\":\"SUM(B2:B4)\"}.".into();
        schema
    }

    fn concurrency_class(&self) -> ConcurrencyClass {
        ConcurrencyClass::Exclusive
    }

    async fn execute(&self, _args: &Value) -> Result<ToolResult> {
        eyre::bail!("Office generation requires a writable Chat session")
    }

    async fn execute_with_context(&self, ctx: &ToolContext, args: &Value) -> Result<ToolResult> {
        let scope = ctx
            .session_scope
            .clone()
            .ok_or_else(|| eyre!("missing Chat workspace"))?;
        ensure!(
            scope.workspace() == self.0,
            "Chat workspace binding changed"
        );
        let input: office::OfficeInput = serde_json::from_value(args.clone())?;
        let before_attaching = if matches!(&input, office::OfficeInput::Docx(_)) {
            "For a brief comparing sources, check the draft before attaching it. Reuse each source's \
             exact counting phrase. If the material only shows different wording, revise any claim \
             that the counting rules, dates or populations differ. If no source gives a cause, say \
             it is unknown. Attach the corrected version. "
        } else {
            ""
        };
        let output = match &input {
            office::OfficeInput::Docx(doc) => {
                ensure!(
                    doc.images.is_empty(),
                    "Chat Office documents support text and tables"
                );
                &doc.output
            }
            office::OfficeInput::Xlsx(book) => &book.output,
            office::OfficeInput::Pptx(deck) => {
                ensure!(
                    deck.slides.iter().all(|s| s.image.is_none()),
                    "Chat slides support titles and bullet text"
                );
                &deck.output
            }
        };
        ensure!(
            Path::new(output).file_name().and_then(|s| s.to_str()) == Some(output)
                && !output.starts_with('.')
                && !output.contains(['/', '\\', ':'])
                && !output.chars().any(char::is_control),
            "Choose a plain filename in this chat"
        );
        let name = output.clone();
        let path = octos_agent::tools::spawn_file_write(move || -> Result<PathBuf> {
            let root = scope.workspace();
            let target =
                resolve_path_for_session_scope_write(&scope, &name).map_err(|s| eyre!(s))?;
            ensure!(
                target == root.join(&name),
                "Output must be a new file directly in this chat"
            );
            // The server owns the records directory next to the chat. Stage on its
            // filesystem, outside model-accessible directories; expose only a finished package.
            let staging =
                tempfile::tempdir_in(root.parent().ok_or_else(|| eyre!("missing chat parent"))?)?;
            let generated = office::generate(input, staging.path())?;
            publish(&generated, root, &name)?;
            Ok(target)
        })
        .await??;
        Ok(ToolResult {
            output: format!(
                "Created {}. {before_attaching}Use send_file to attach it to this chat.",
                path.file_name().unwrap().to_string_lossy()
            ),
            file_modified: Some(path),
            success: true,
            ..Default::default()
        })
    }
}

// Pin the directory through publication. Link a completed, server-owned file
// to a fresh leaf, so a collision never replaces another artifact.
#[cfg(unix)]
fn publish(source: &Path, root: &Path, name: &str) -> Result<()> {
    use rustix::fs::{AtFlags, CWD, Mode, OFlags, linkat, open, openat};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    ensure!(root.is_absolute(), "missing absolute chat root");
    let mut parent = open("/", flags, Mode::empty())?;
    for part in root.components().skip(1) {
        let std::path::Component::Normal(dir) = part else {
            eyre::bail!("invalid chat root")
        };
        parent = openat(&parent, dir, flags, Mode::empty())?;
    }
    linkat(CWD, source, &parent, name, AtFlags::empty())?;
    Ok(())
}

#[cfg(windows)]
fn publish(source: &Path, root: &Path, name: &str) -> Result<()> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    // Hold ancestor directories without FILE_SHARE_DELETE until hard_link returns.
    // OPEN_REPARSE_POINT lets us reject a junction using the opened handle.
    let mut pinned = Vec::new();
    for ancestor in root.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .custom_flags(0x02000000 | 0x00200000)
            .open(ancestor)?;
        ensure!(
            dir.metadata()?.file_attributes() & 0x400 == 0,
            "redirected chat directory"
        );
        pinned.push(dir);
    }
    std::fs::hard_link(source, root.join(name))?;
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn publish(_: &Path, _: &Path, _: &str) -> Result<()> {
    eyre::bail!("Office delivery is unavailable on this platform")
}
