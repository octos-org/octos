//! Immutable, page-owned JSON inputs. Media stays in place and is bound by hash.
use crate::{Context, fs, spec::Spec};
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn relative_asset(ctx: &Context, asset: &mut Value, prefix: &Path) -> Result<()> {
    let bound = ctx.verify(asset)?;
    let rel = bound.strip_prefix(&ctx.root)?;
    asset["path"] = json!(prefix.join(rel));
    if prefix.as_os_str().is_empty() {
        asset["path_base"] = json!("workspace");
    }
    Ok(())
}

fn write_same(ctx: &Context, path: PathBuf, bytes: &[u8]) -> Result<Value> {
    if !path.exists()
        && let Err(error) = ctx.write_new(&path, bytes)
        && !path.exists()
    {
        return Err(error);
    }
    let binding = ctx.binding(&path)?;
    ensure!(
        binding["sha256"] == fs::digest(bytes),
        "frozen page input changed: {}",
        path.display()
    );
    Ok(binding)
}

pub(crate) fn portable_page(ctx: &Context, page: &mut Value, prefix: &Path) -> Result<()> {
    visit_assets(page, |asset| relative_asset(ctx, asset, prefix))
}

pub(crate) fn verify_archived_page<'a>(
    ctx: &Context,
    page: &mut Value,
    dependencies: impl Iterator<Item = &'a Value> + Clone,
) -> Result<()> {
    visit_assets(page, |asset| {
        let path = Path::new(crate::string(asset, "path")?);
        if path.is_absolute() && !path.starts_with(&ctx.root) {
            // Older resolved specs stored machine paths. Only use a separately
            // signed, unambiguous workspace binding for the exact asset.
            let mut matches = dependencies.clone().filter(|dep| {
                dep["sha256"] == asset["sha256"]
                    && dep["path"].as_str().is_some_and(|s| {
                        let relative = Path::new(s);
                        !s.is_empty()
                            && relative
                                .components()
                                .all(|c| matches!(c, std::path::Component::Normal(_)))
                            && path.ends_with(relative)
                    })
            });
            let binding = matches
                .next()
                .context("missing workspace binding for legacy asset")?;
            ensure!(
                matches.all(|dep| dep == binding),
                "ambiguous legacy asset binding"
            );
            *asset = binding.clone();
        }
        relative_asset(ctx, asset, Path::new(""))
    })
}

fn visit_assets(page: &mut Value, mut visit: impl FnMut(&mut Value) -> Result<()>) -> Result<()> {
    visit(&mut page["background"])?;
    if !page["design"].is_null() {
        visit(&mut page["design"])?;
    }
    if !page["source_ocr"].is_null() {
        visit(&mut page["source_ocr"])?;
    }
    if let Some(layers) = page.get_mut("artwork_layers").and_then(Value::as_array_mut) {
        for layer in layers {
            visit(&mut layer["image"])?;
        }
    }
    Ok(())
}

pub fn freeze(ctx: &Context, spec: &Spec) -> Result<Vec<Value>> {
    ensure!(
        spec.pages.len() == 1,
        "freezing requires exactly one selected page"
    );
    let mut page = serde_json::to_value(&spec.pages[0])?;
    // Frozen source is loaded relative to .octos/page-sources/<digest>.
    portable_page(ctx, &mut page, Path::new("../../.."))?;
    let root = json!({"schema_version":spec.schema_version,"canvas":spec.canvas,
        "styles":spec.styles,"pages":[{"path":"page.json"}]});
    let fingerprint = fs::digest(&serde_json::to_vec(&[&root, &page])?);
    let dir = ctx.path(".octos/page-sources")?.join(fingerprint);
    let page_binding = write_same(
        ctx,
        dir.join("page.json"),
        &serde_json::to_vec_pretty(&page)?,
    )?;
    let root_binding = write_same(
        ctx,
        dir.join("root.json"),
        &serde_json::to_vec_pretty(&root)?,
    )?;
    // The frozen inputs must be independently rebuildable with the normal resolver.
    let rebuilt = crate::spec::load(ctx, &ctx.verify(&root_binding)?, Some(&spec.pages[0].id))
        .context("cannot read frozen build inputs")?;
    ensure!(
        serde_json::to_value(rebuilt)? == serde_json::to_value(spec)?,
        "frozen inputs differ from resolved page"
    );
    Ok(vec![root_binding, page_binding])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_machine_paths_recover_only_from_an_unambiguous_verified_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Context::new(tmp.path()).unwrap();
        ctx.write_new("assets/plate.png", b"plate").unwrap();
        ctx.write_new("plate.png", b"plate").unwrap();
        let bound = ctx.binding("assets/plate.png").unwrap();
        let short = ctx.binding("plate.png").unwrap();
        let mut old = bound.clone();
        old["path"] = json!(
            tmp.path()
                .parent()
                .unwrap()
                .join("old-job/assets/plate.png")
        );
        let page = json!({"background":old});
        let mut recovered = page.clone();
        verify_archived_page(&ctx, &mut recovered, [&bound].into_iter()).unwrap();
        assert_eq!(recovered["background"]["path"], bound["path"]);
        assert!(verify_archived_page(&ctx, &mut page.clone(), [].into_iter()).is_err());
        assert!(
            verify_archived_page(&ctx, &mut page.clone(), [&bound, &short].into_iter()).is_err()
        );
        ctx.replace_bytes("assets/plate.png", b"changed").unwrap();
        assert!(verify_archived_page(&ctx, &mut page.clone(), [&bound].into_iter()).is_err());
    }
}
