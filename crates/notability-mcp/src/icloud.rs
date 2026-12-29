//! On-demand, read-only access to local Notability iCloud packages over stdio.
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Server,
    config::Config,
    library,
    pages::{Cache, PAGE_CHARS, Text},
};

#[derive(Default)]
pub struct ReadCache {
    sessions: Cache<(Text, usize, usize)>,
    page_counts: Cache<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct CloudQuery {
    /// Case-insensitive title substring. Leave empty to browse.
    #[serde(default)]
    query: String,
    #[serde(default)]
    offset: usize,
}

#[derive(Deserialize, JsonSchema)]
struct CloudText {
    /// Exact package ID returned by icloud_list_notes.
    id: String,
    /// Character offset returned by the previous call.
    #[serde(default)]
    offset: usize,
}

#[derive(Deserialize, JsonSchema)]
struct CloudPage {
    /// Exact package ID returned by icloud_list_notes.
    id: String,
    /// Zero-based index, sorted by attachment filename.
    #[serde(default)]
    file_index: usize,
    /// One-based page within the attachment.
    page: usize,
}

#[tool_router(router = icloud_router, vis = "pub(super)")]
impl Server {
    #[tool(
        description = "List up to 50 local Notability iCloud packages by title.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn icloud_list_notes(
        &self,
        Parameters(input): Parameters<CloudQuery>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run(false, move |config| list(root(config)?, input))
            .await
    }

    #[tool(
        description = "Read typed text, text boxes and LaTeX in archive order from a local iCloud note.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn icloud_read_text(
        &self,
        Parameters(input): Parameters<CloudText>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run(false, move |config| {
            config.icloud_cache.native_text(root(config)?, input)
        })
        .await
    }

    #[tool(
        description = "Read one page of text from an embedded PDF and return the page count.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn icloud_read_pdf(
        &self,
        Parameters(input): Parameters<CloudPage>,
    ) -> Result<CallToolResult, ErrorData> {
        self.run(false, move |config| {
            config.icloud_cache.pdf(root(config)?, input)
        })
        .await
    }
}

fn root(config: &Config) -> Result<&Path> {
    let root = config
        .icloud_root
        .as_deref()
        .context("iCloud access is disabled")?;
    ensure!(
        root.is_absolute() && root.canonicalize()? == root && root.is_dir(),
        "Set mcp.icloud_root to an absolute, canonical directory"
    );
    Ok(root)
}

fn list(root: &Path, input: CloudQuery) -> Result<Value> {
    let needle = input.query.trim().to_lowercase();
    let mut total = 0usize;
    let mut files = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        if let Some(title) = id.strip_suffix(".nbn")
            && !id.starts_with('.')
            && entry.file_type()?.is_dir()
        {
            total += 1;
            if needle.is_empty() || title.to_lowercase().contains(&needle) {
                files.push(id);
            }
        }
    }
    files.sort_unstable();
    let notes: Vec<_> = files
        .iter()
        .skip(input.offset)
        .take(50)
        .map(|id| json!({"id":id, "title":id.strip_suffix(".nbn")}))
        .collect();
    let end = input.offset.saturating_add(notes.len());
    Ok(json!({
        "total": total, "matched": files.len(), "notes": notes,
        "next_offset": (end < files.len()).then_some(end)
    }))
}

fn package(root: &Path, id: &str) -> Result<PathBuf> {
    ensure!(
        id.ends_with(".nbn")
            && !id.starts_with('.')
            && Path::new(id).file_name() == Some(id.as_ref()),
        "Expected a visible .nbn package name"
    );
    let path = root.join(id);
    ensure!(
        path.canonicalize()? == path && path.is_dir(),
        "Invalid iCloud package"
    );
    Ok(path)
}

impl ReadCache {
    fn native_text(&self, root: &Path, input: CloudText) -> Result<Value> {
        let base = package(root, &input.id)?;
        let path = library::resolve(&base, Path::new("Session.plist"))?;
        let session = self.sessions.get(&path, || {
            const MAX_SESSION: u64 = 64 * 1024 * 1024;
            let mut data = Vec::new();
            fs::File::open(&path)?
                .take(MAX_SESSION + 1)
                .read_to_end(&mut data)?;
            ensure!(data.len() as u64 <= MAX_SESSION, "Session exceeds 64 MiB");
            let native = notability_render::native_text(&data)?;
            Ok((Text::new(native.text), native.text_boxes, native.equations))
        })?;
        let (text, boxes, equations) = &*session;
        let (page, next_offset) = text.page(input.offset);
        Ok(json!({
            "id": input.id, "text": page, "text_boxes": boxes, "equations": equations,
            "characters": text.characters, "next_offset": next_offset
        }))
    }

    fn pdf(&self, root: &Path, input: CloudPage) -> Result<Value> {
        let base = package(root, &input.id)?;
        let folder = base.join("PDFs");
        ensure!(
            folder.canonicalize()? == folder && folder.is_dir(),
            "PDF folder unavailable"
        );
        let mut pdfs = Vec::new();
        for entry in fs::read_dir(&folder)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_file()
                && !entry.file_name().to_string_lossy().starts_with('.')
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
            {
                pdfs.push(entry.file_name());
            }
        }
        pdfs.sort_unstable();
        let name = pdfs
            .get(input.file_index)
            .context("No PDF at this attachment index")?;
        let path = library::resolve(&folder, Path::new(name))?;
        const MAX_PDF: u64 = 256 * 1024 * 1024;
        let pages = *self.page_counts.get(&path, || {
            ensure!(path.metadata()?.len() <= MAX_PDF, "PDF exceeds 256 MiB");
            library::pdf_pages(&path)
        })?;
        ensure!((1..=pages).contains(&input.page), "Page outside PDF");
        let n = input.page.to_string();
        let out = Command::new("pdftotext")
            .args(["-f", &n, "-l", &n, "-layout", "-enc", "UTF-8"])
            .arg(&path)
            .arg("-")
            .output()?;
        ensure!(out.status.success(), "Could not read PDF text");
        let mut text = String::from_utf8(out.stdout)?;
        let cut = text.char_indices().nth(PAGE_CHARS);
        if let Some((end, _)) = cut {
            text.truncate(end);
        }
        Ok(json!({
            "id":input.id, "attachments":pdfs.len(), "index":input.file_index,
            "pages":pages, "page":input.page, "text":text, "truncated":cut.is_some()
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::symlink, sync::Arc};

    use super::*;

    #[tokio::test]
    async fn registers_only_for_configured_stdio() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = tmp.path().join("config.toml");
        fs::write(&config, "")?;
        let default = Server::new(Arc::new(Config::read(&config)?), false, Arc::default());
        fs::write(
            &config,
            format!("[mcp]\nicloud_root = {:?}\n", tmp.path().canonicalize()?),
        )?;
        let config = Arc::new(Config::read(&config)?);
        let stdio = Server::new(config.clone(), false, Arc::default());
        let http = Server::new(config, true, Arc::default());
        for tool in ["icloud_list_notes", "icloud_read_text", "icloud_read_pdf"] {
            assert!(!default.tool_router.has_route(tool));
            assert!(!http.tool_router.has_route(tool));
            assert!(stdio.tool_router.has_route(tool));
        }
        Ok(())
    }

    #[test]
    fn lists_visible_packages_and_rejects_indirect_paths() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().canonicalize()?;
        fs::create_dir(dir.join(".hidden.nbn"))?;
        fs::write(dir.join("file.nbn"), [])?;
        for i in 0..51 {
            fs::create_dir(dir.join(format!("Chapter {i:02}.nbn")))?;
        }
        let id = "Chapter 00.nbn";
        let pkg = dir.join(id);
        symlink(&pkg, dir.join("alias.nbn"))?;
        let browse = |offset| {
            list(
                &dir,
                CloudQuery {
                    query: "CHAPTER".into(),
                    offset,
                },
            )
        };
        let first = browse(0)?;
        assert_eq!(first["total"], 51);
        assert_eq!(first["notes"][0]["id"], id);
        assert_eq!(first["next_offset"], 50);
        let last = browse(50)?;
        assert_eq!(last["notes"][0]["title"], "Chapter 50");
        assert!(last["next_offset"].is_null());
        for bad in [
            "../Chapter 00.nbn",
            "alias.nbn",
            ".hidden.nbn",
            "file.nbn",
            "bad/sub.nbn",
            "Chapter 00.nbn/../Chapter 00.nbn",
            "chapter 00.nbn",
        ] {
            assert!(package(&dir, bad).is_err());
        }
        symlink(dir.join("file.nbn"), pkg.join("Session.plist"))?;
        assert!(
            ReadCache::default()
                .native_text(
                    &dir,
                    CloudText {
                        id: id.into(),
                        offset: 0
                    }
                )
                .is_err()
        );
        symlink(&dir, pkg.join("PDFs"))?;
        assert!(
            ReadCache::default()
                .pdf(
                    &dir,
                    CloudPage {
                        id: id.into(),
                        file_index: 0,
                        page: 1
                    }
                )
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn reads_text_and_math_with_unicode_offsets() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().canonicalize()?;
        let id = "Algebra.nbn";
        fs::create_dir(dir.join(id))?;
        let source = dir.join(id).join("Session.plist");
        let data = format!(
            r#"<plist version="1.0"><dict>
          <key>richText</key><dict>
            <key>attributedString</key><dict><key>stringKey</key><string>{}</string></dict>
            <key>mediaObjects</key><array>
              <dict><key>textStore</key><dict><key>attributedString</key>
                <dict><key>stringKey</key><string>Ratio</string></dict>
              </dict></dict>
              <dict><key>latex</key><string>\frac{{a}}{{b}}</string></dict>
            </array>
          </dict>
        </dict></plist>"#,
            "λ".repeat(PAGE_CHARS)
        );
        fs::write(&source, &data)?;
        let cache = ReadCache::default();
        let fetch = |offset| {
            cache.native_text(
                &dir,
                CloudText {
                    id: id.into(),
                    offset,
                },
            )
        };
        let first = fetch(0)?;
        assert_eq!(first["next_offset"], PAGE_CHARS);
        assert_eq!(first["text_boxes"], 1);
        assert_eq!(first["equations"], 1);
        let next = fetch(PAGE_CHARS)?;
        assert_eq!(next["text"], "\nRatio\n$$\\frac{a}{b}$$");
        assert!(next["next_offset"].is_null());
        assert_eq!(fs::read_to_string(&source)?, data);
        fs::write(&source, data.replace("Ratio", "New value"))?;
        assert_eq!(fetch(PAGE_CHARS)?["text"], "\nNew value\n$$\\frac{a}{b}$$");
        fs::remove_file(&source)?;
        assert!(fetch(0).is_err());
        Ok(())
    }
}
