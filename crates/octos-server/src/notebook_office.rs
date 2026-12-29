//! Pure-Rust, unsafe-free Office XML (`.docx`, `.pptx`, `.xlsx`), CSV/TSV Markdown
//! table formatter, and binary sniffer for Notebook source ingestion (`notebook.v1`).

use octos_ui_protocol::{NotebookPageInput, RpcError};

use crate::notebook_zip::read_zip_entries;

const MAX_XLSX_COLS: usize = 256;

/// Extracted Office document text (either page/slide-indexed or linear Markdown).
pub enum OfficeExtracted {
    Markdown(String),
    Pages(Vec<NotebookPageInput>),
}

/// Detect unknown binary payloads (NUL bytes or excessive non-whitespace control bytes)
/// so uploads/URLs like images, archives, or executables are rejected instead of corrupting FTS5.
pub fn looks_like_binary(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(8_192)];
    if sample.is_empty() {
        return false;
    }
    if sample.contains(&0) {
        return true;
    }
    let ctrl = sample
        .iter()
        .filter(|&&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0C))
        .count();
    ctrl * 100 > sample.len() * 15
}

/// Extract readable text/Markdown from `.docx`, `.pptx`, or `.xlsx` archives.
pub fn extract_office_document(ext: &str, raw: &[u8]) -> Result<OfficeExtracted, RpcError> {
    let entries = read_zip_entries(raw)?;
    match ext {
        "docx" => {
            let xml = entries.get("word/document.xml").ok_or_else(|| {
                RpcError::invalid_params("invalid .docx: missing word/document.xml")
            })?;
            let text = parse_docx_xml(&String::from_utf8_lossy(xml));
            if text.trim().is_empty() {
                return Err(RpcError::invalid_params("no readable text found in .docx"));
            }
            Ok(OfficeExtracted::Markdown(text))
        }
        "pptx" => {
            let mut slides: Vec<(u32, String)> = entries
                .iter()
                .filter_map(|(name, data)| {
                    let num = name
                        .strip_prefix("ppt/slides/slide")?
                        .strip_suffix(".xml")?
                        .parse::<u32>()
                        .ok()?;
                    let mut text = extract_xml_text_paragraphs(data, b"a:p", b"a:t");
                    let notes_key = format!("ppt/notesSlides/notesSlide{num}.xml");
                    if let Some(notes_xml) = entries.get(&notes_key) {
                        let notes_text = extract_xml_text_paragraphs(notes_xml, b"a:p", b"a:t");
                        if !notes_text.is_empty() {
                            if !text.is_empty() {
                                text.push_str("\n\nSpeaker notes:\n");
                            }
                            text.push_str(&notes_text);
                        }
                    }
                    Some((num, text))
                })
                .collect();
            slides.sort_by_key(|(n, _)| *n);
            let pages: Vec<NotebookPageInput> = slides
                .into_iter()
                .filter(|(_, text)| !text.trim().is_empty())
                .map(|(page, text)| NotebookPageInput { page, text })
                .collect();
            if pages.is_empty() {
                return Err(RpcError::invalid_params("no readable text found in .pptx"));
            }
            Ok(OfficeExtracted::Pages(pages))
        }
        "xlsx" => {
            let shared = entries
                .get("xl/sharedStrings.xml")
                .map(|b| parse_xlsx_shared_strings(&String::from_utf8_lossy(b)))
                .unwrap_or_default();
            let sheet_names = entries
                .get("xl/workbook.xml")
                .map(|b| parse_xlsx_sheet_names(&String::from_utf8_lossy(b)))
                .unwrap_or_default();
            let mut sheets: Vec<(u32, &[u8])> = entries
                .iter()
                .filter_map(|(name, data)| {
                    let num = name
                        .strip_prefix("xl/worksheets/sheet")?
                        .strip_suffix(".xml")?
                        .parse::<u32>()
                        .ok()?;
                    Some((num, data.as_slice()))
                })
                .collect();
            sheets.sort_by_key(|(n, _)| *n);
            let mut out = String::new();
            for (idx, (num, xml)) in sheets.into_iter().enumerate() {
                let rows = parse_xlsx_sheet_rows(&String::from_utf8_lossy(xml), &shared);
                if rows.is_empty() {
                    continue;
                }
                let heading = sheet_names
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| format!("Sheet {num}"));
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(&format!("## {heading}\n"));
                out.push_str(&rows_to_markdown_table(&rows));
            }
            if out.trim().is_empty() {
                return Err(RpcError::invalid_params("no readable cells found in .xlsx"));
            }
            Ok(OfficeExtracted::Markdown(out))
        }
        _ => Err(RpcError::invalid_params(format!(
            "unsupported office format `.{ext}`"
        ))),
    }
}

/// Convert CSV or TSV text into a clean Markdown pipe table preserving headers.
pub fn format_delimited_as_markdown_table(text: &str, delimiter: char) -> String {
    let rows = parse_delimited_rows(text, delimiter);
    if rows.is_empty() {
        return text.to_string();
    }
    rows_to_markdown_table(&rows)
}

fn parse_delimited_rows(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
        } else if ch == '"' && field.is_empty() {
            in_quotes = true;
        } else if ch == delimiter {
            row.push(field.trim().to_string());
            field.clear();
        } else if ch == '\n' || ch == '\r' {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            row.push(field.trim().to_string());
            field.clear();
            if row.iter().any(|c| !c.is_empty()) {
                rows.push(std::mem::take(&mut row));
            } else {
                row.clear();
            }
        } else {
            field.push(ch);
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field.trim().to_string());
        if row.iter().any(|c| !c.is_empty()) {
            rows.push(row);
        }
    }
    rows
}

fn rows_to_markdown_table(rows: &[Vec<String>]) -> String {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return String::new();
    }
    let esc = |s: &str| s.replace('|', "\\|").replace(['\r', '\n'], " ");
    let mut out = String::new();
    for (r_idx, row) in rows.iter().enumerate() {
        out.push('|');
        for c in 0..cols {
            let cell = row.get(c).map(String::as_str).unwrap_or("");
            out.push(' ');
            out.push_str(&esc(cell));
            out.push_str(" |");
        }
        out.push('\n');
        if r_idx == 0 {
            out.push('|');
            for _ in 0..cols {
                out.push_str(" --- |");
            }
            out.push('\n');
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Minimal XML extractors for DOCX / PPTX / XLSX
// ---------------------------------------------------------------------------

fn parse_docx_xml(xml: &str) -> String {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < xml.len() {
        let next_tbl = xml[pos..].find("<w:tbl");
        let next_p = xml[pos..].find("<w:p");
        match (next_tbl, next_p) {
            (Some(t), p) if p.is_none_or(|pi| t < pi) => {
                let start = pos + t;
                if let Some(end_rel) = xml[start..].find("</w:tbl>") {
                    let block = &xml[start..start + end_rel + 8];
                    let table_md = parse_docx_table(block);
                    if !table_md.is_empty() {
                        out.push(table_md);
                    }
                    pos = start + end_rel + 8;
                } else {
                    break;
                }
            }
            (_, Some(p)) => {
                let start = pos + p;
                let after_tag = xml.as_bytes().get(start + 4).copied();
                if !matches!(after_tag, Some(b'>' | b' ' | b'/')) {
                    pos = start + 4;
                    continue;
                }
                if let Some(end_rel) = xml[start..].find("</w:p>") {
                    let block = &xml[start..start + end_rel + 6];
                    let text = extract_tag_texts(block, "w:t");
                    if !text.is_empty() {
                        let prefix = docx_heading_prefix(block);
                        out.push(format!("{prefix}{text}"));
                    }
                    pos = start + end_rel + 6;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    out.join("\n\n")
}

fn docx_heading_prefix(p_xml: &str) -> &'static str {
    let Some(idx) = p_xml.find("w:pStyle") else {
        return "";
    };
    let end = p_xml.floor_char_boundary((idx + 96).min(p_xml.len()));
    let tail = &p_xml[idx..end];
    if tail.contains("Heading1") || tail.contains("Title") {
        "# "
    } else if tail.contains("Heading2") {
        "## "
    } else if tail.contains("Heading3") {
        "### "
    } else if tail.contains("Heading4") {
        "#### "
    } else {
        ""
    }
}

fn parse_docx_table(tbl_xml: &str) -> String {
    let mut rows = Vec::new();
    let mut pos = 0usize;
    while let Some(r_rel) = tbl_xml[pos..].find("<w:tr") {
        let r_start = pos + r_rel;
        let Some(r_end) = tbl_xml[r_start..].find("</w:tr>") else {
            break;
        };
        let row_block = &tbl_xml[r_start..r_start + r_end];
        let mut cells = Vec::new();
        let mut cpos = 0usize;
        while let Some(c_rel) = row_block[cpos..].find("<w:tc") {
            let c_start = cpos + c_rel;
            let Some(c_end) = row_block[c_start..].find("</w:tc>") else {
                break;
            };
            cells.push(extract_tag_texts(
                &row_block[c_start..c_start + c_end],
                "w:t",
            ));
            cpos = c_start + c_end + 7;
        }
        if !cells.is_empty() {
            rows.push(cells);
        }
        pos = r_start + r_end + 7;
    }
    rows_to_markdown_table(&rows)
}

fn extract_xml_text_paragraphs(xml_bytes: &[u8], para_tag: &[u8], text_tag: &[u8]) -> String {
    let xml = String::from_utf8_lossy(xml_bytes);
    let p_open = format!("<{}", String::from_utf8_lossy(para_tag));
    let p_close = format!("</{}>", String::from_utf8_lossy(para_tag));
    let t_name = String::from_utf8_lossy(text_tag);
    let mut paras = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = xml[pos..].find(&p_open) {
        let start = pos + rel;
        let Some(end_rel) = xml[start..].find(&p_close) else {
            break;
        };
        let text = extract_tag_texts(&xml[start..start + end_rel], &t_name);
        if !text.is_empty() {
            paras.push(text);
        }
        pos = start + end_rel + p_close.len();
    }
    paras.join("\n")
}

fn extract_tag_texts(xml: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = String::new();
    let mut pos = 0usize;
    while let Some(rel) = xml[pos..].find(&open) {
        let start = pos + rel;
        let after = xml.as_bytes().get(start + open.len()).copied();
        if !matches!(after, Some(b'>' | b' ')) {
            pos = start + open.len();
            continue;
        }
        let Some(gt) = xml[start..].find('>') else {
            break;
        };
        let content_start = start + gt + 1;
        let Some(end_rel) = xml[content_start..].find(&close) else {
            break;
        };
        out.push_str(&decode_xml_entities(
            &xml[content_start..content_start + end_rel],
        ));
        pos = content_start + end_rel + close.len();
    }
    out.trim().to_string()
}

fn parse_xlsx_shared_strings(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = xml[pos..].find("<si") {
        let start = pos + rel;
        let Some(end_rel) = xml[start..].find("</si>") else {
            break;
        };
        out.push(extract_tag_texts(&xml[start..start + end_rel], "t"));
        pos = start + end_rel + 5;
    }
    out
}

fn parse_xlsx_sheet_names(xml: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = xml[pos..].find("<sheet ") {
        let start = pos + rel;
        let Some(gt) = xml[start..].find('>') else {
            break;
        };
        let tag = &xml[start..start + gt];
        if let Some(name) = extract_attr(tag, "name") {
            names.push(decode_xml_entities(&name));
        }
        pos = start + gt + 1;
    }
    names
}

fn parse_xlsx_sheet_rows(xml: &str, shared: &[String]) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut pos = 0usize;
    while let Some(r_rel) = xml[pos..].find("<row") {
        let r_start = pos + r_rel;
        let Some(r_end) = xml[r_start..].find("</row>") else {
            break;
        };
        let row_block = &xml[r_start..r_start + r_end];
        let mut cells = Vec::new();
        let mut cpos = 0usize;
        while let Some(c_rel) = row_block[cpos..].find("<c") {
            let c_start = cpos + c_rel;
            let after = row_block.as_bytes().get(c_start + 2).copied();
            if !matches!(after, Some(b'>' | b' ')) {
                cpos = c_start + 2;
                continue;
            }
            let Some(gt) = row_block[c_start..].find('>') else {
                break;
            };
            let head = &row_block[c_start..c_start + gt];
            let self_closing = head.ends_with('/');
            let (cell_block, next_pos) = if self_closing {
                ("", c_start + gt + 1)
            } else if let Some(c_end) = row_block[c_start + gt + 1..].find("</c>") {
                (
                    &row_block[c_start + gt + 1..c_start + gt + 1 + c_end],
                    c_start + gt + 1 + c_end + 4,
                )
            } else {
                break;
            };
            let cell_type = extract_attr(head, "t");
            let val = match cell_type.as_deref() {
                Some("s") => extract_tag_texts(cell_block, "v")
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| shared.get(i))
                    .cloned()
                    .unwrap_or_default(),
                Some("inlineStr") => extract_tag_texts(cell_block, "t"),
                _ => extract_tag_texts(cell_block, "v"),
            };
            if let Some(col_idx) = extract_attr(head, "r")
                .as_deref()
                .and_then(parse_xlsx_col_index)
                && col_idx < MAX_XLSX_COLS
            {
                if cells.len() <= col_idx {
                    cells.resize(col_idx + 1, String::new());
                }
                cells[col_idx] = val;
            } else {
                cells.push(val);
            }
            cpos = next_pos;
        }
        if cells.iter().any(|c| !c.is_empty()) {
            rows.push(cells);
        }
        pos = r_start + r_end + 6;
    }
    rows
}

fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')? + start;
    Some(tag[start..end].to_string())
}

fn parse_xlsx_col_index(cell_ref: &str) -> Option<usize> {
    let mut col = 0usize;
    let mut saw_letter = false;
    for b in cell_ref.bytes() {
        if b.is_ascii_alphabetic() {
            saw_letter = true;
            col = col
                .checked_mul(26)?
                .checked_add(usize::from(b.to_ascii_uppercase() - b'A') + 1)?;
        } else {
            break;
        }
    }
    saw_letter.then(|| col.saturating_sub(1))
}

fn decode_xml_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notebook_zip::build_test_zip;

    #[test]
    fn docx_handles_cjk_heading_near_byte_boundary_and_tables() {
        let cjk_pad = "企业私有化部署规范".repeat(6);
        let xml = format!(
            r#"<w:document><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>{cjk_pad}</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Metric</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Q3</w:t></w:r></w:p></w:tc></w:tr><w:tr><w:tc><w:p><w:r><w:t>ARR</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>$48.5M</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#
        );
        let zip = build_test_zip(&[("word/document.xml", 0, xml.as_bytes(), xml.len())]);
        let OfficeExtracted::Markdown(md) = extract_office_document("docx", &zip).unwrap() else {
            panic!("expected markdown for docx");
        };
        assert!(md.starts_with("# 企业私有化部署规范"));
        assert!(md.contains("| Metric | Q3 |"));
        assert!(md.contains("| ARR | $48.5M |"));
    }

    #[test]
    fn pptx_extracts_slides_and_speaker_notes() {
        let slide1 = b"<p:sld><a:p><a:t>Q3 Board Review</a:t></a:p></p:sld>";
        let notes1 = b"<p:notes><a:p><a:t>Highlight 91% OASP KV hit rate.</a:t></a:p></p:notes>";
        let zip = build_test_zip(&[
            ("ppt/slides/slide1.xml", 0, slide1, slide1.len()),
            ("ppt/notesSlides/notesSlide1.xml", 0, notes1, notes1.len()),
        ]);
        let OfficeExtracted::Pages(pages) = extract_office_document("pptx", &zip).unwrap() else {
            panic!("expected pages for pptx");
        };
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].page, 1);
        assert!(pages[0].text.contains("Q3 Board Review"));
        assert!(
            pages[0]
                .text
                .contains("Speaker notes:\nHighlight 91% OASP KV hit rate.")
        );
    }

    #[test]
    fn xlsx_preserves_shared_strings_inline_str_and_sparse_columns() {
        let wb = b"<workbook><sheets><sheet name=\"Financials\"/></sheets></workbook>";
        let sst = b"<sst><si><t>Region</t></si><si><t>ARR</t></si></sst>";
        let sheet = b"<worksheet><sheetData><row><c r=\"A1\" t=\"s\"><v>0</v></c><c r=\"C1\" t=\"s\"><v>1</v></c></row><row><c r=\"A2\" t=\"inlineStr\"><is><t>APAC</t></is></c><c r=\"C2\"><v>18.5</v></c></row></sheetData></worksheet>";
        let zip = build_test_zip(&[
            ("xl/workbook.xml", 0, wb, wb.len()),
            ("xl/sharedStrings.xml", 0, sst, sst.len()),
            ("xl/worksheets/sheet1.xml", 0, sheet, sheet.len()),
        ]);
        let OfficeExtracted::Markdown(md) = extract_office_document("xlsx", &zip).unwrap() else {
            panic!("expected markdown for xlsx");
        };
        assert!(md.contains("## Financials"));
        assert!(md.contains("| Region |  | ARR |"));
        assert!(md.contains("| APAC |  | 18.5 |"));
    }
}
