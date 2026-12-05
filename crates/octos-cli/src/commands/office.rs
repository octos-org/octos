//! Office file manipulation CLI subcommand wrapper (DOCX/PPTX/XLSX).
//!
//! Delegates all OOXML manipulation operations to `office::cli_ops` in
//! `crates/app-skills/office`.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use eyre::Result;
use office::cli_ops::{
    cmd_accept_changes, cmd_add_slide, cmd_clean, cmd_comment, cmd_extract, cmd_make_slide,
    cmd_overlay_text, cmd_pack, cmd_recalc, cmd_soffice, cmd_thumbnail, cmd_unpack, cmd_validate,
};

use super::Executable;

/// Office file manipulation tools.
#[derive(Debug, Args)]
pub struct OfficeCommand {
    #[command(subcommand)]
    pub action: OfficeAction,
}

#[derive(Debug, Subcommand)]
pub enum OfficeAction {
    /// Extract text from Office files as Markdown.
    Extract {
        /// Path to Office file (.pptx, .docx, .xlsx)
        file: PathBuf,
    },
    /// Unpack Office file into directory with pretty-printed XML.
    Unpack {
        /// Office file to unpack
        file: PathBuf,
        /// Output directory
        output: PathBuf,
    },
    /// Pack directory into Office file.
    Pack {
        /// Unpacked directory
        input: PathBuf,
        /// Output Office file (.pptx, .docx, .xlsx)
        output: PathBuf,
    },
    /// Remove orphaned files from unpacked PPTX.
    Clean {
        /// Unpacked PPTX directory
        dir: PathBuf,
    },
    /// Add slide by duplicating existing or creating from layout.
    AddSlide {
        /// Unpacked PPTX directory
        dir: PathBuf,
        /// Source: slideN.xml (duplicate) or slideLayoutN.xml (from layout)
        source: String,
    },
    /// Validate Office document XML (basic checks).
    Validate {
        /// Path to Office file or unpacked directory
        path: PathBuf,
        /// Automatically repair common issues
        #[arg(long)]
        auto_repair: bool,
    },
    /// Create slide thumbnail grid from PPTX (requires soffice + pdftoppm).
    Thumbnail {
        /// PPTX file
        file: PathBuf,
        /// Output filename prefix (default: thumbnails)
        #[arg(default_value = "thumbnails")]
        output_prefix: String,
        /// Number of columns in the grid (max 6)
        #[arg(long, default_value = "3")]
        cols: u32,
    },
    /// Add comment to unpacked DOCX document.
    Comment {
        /// Unpacked DOCX directory
        dir: PathBuf,
        /// Comment ID (unique integer)
        id: u32,
        /// Comment text (pre-escaped XML)
        text: String,
        /// Author name
        #[arg(long, default_value = "Claude")]
        author: String,
        /// Author initials
        #[arg(long, default_value = "C")]
        initials: String,
        /// Parent comment ID for replies
        #[arg(long)]
        parent: Option<u32>,
    },
    /// Accept all tracked changes in a DOCX (requires soffice).
    AcceptChanges {
        /// Input DOCX with tracked changes
        input: PathBuf,
        /// Output DOCX (clean)
        output: PathBuf,
    },
    /// Recalculate Excel formulas and check for errors (requires soffice).
    Recalc {
        /// Excel file (.xlsx)
        file: PathBuf,
        /// Timeout in seconds for LibreOffice
        #[arg(long, default_value = "30")]
        timeout: u32,
    },
    /// Run LibreOffice with sandbox-safe environment.
    Soffice {
        /// Arguments to pass to soffice
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Overlay text on an image file (PNG/JPEG) as burned pixels.
    OverlayText {
        /// Input image file
        image: PathBuf,
        /// Text to overlay
        text: String,
        /// X position (pixels from left)
        #[arg(long, default_value = "40")]
        x: u32,
        /// Y position (pixels from top)
        #[arg(long, default_value = "40")]
        y: u32,
        /// Scale factor (1=5x7 base, 8=40x56 per char)
        #[arg(long, default_value = "8")]
        scale: u32,
        /// Text color as R,G,B (0-255)
        #[arg(long, default_value = "255,255,255")]
        color: String,
        /// Shadow color as R,G,B (omit for no shadow)
        #[arg(long)]
        shadow: Option<String>,
        /// Output file (default: overwrites input)
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
    /// Create PPTX with image background + editable text overlays.
    ///
    /// Text spec is JSON: [{"text":"Hello","x":0.5,"y":0.5,"w":6,"h":1,
    /// "fontSize":36,"color":"FFFFFF","bold":true}]
    /// Coordinates are in inches (13.333 x 7.5 widescreen).
    MakeSlide {
        /// Background image (PNG/JPEG)
        image: PathBuf,
        /// Output PPTX file
        #[arg(long, short)]
        output: PathBuf,
        /// Text overlays as JSON array
        #[arg(long)]
        texts: Option<String>,
        /// Slide width in inches (default: 13.3333333333 for 16:9)
        #[arg(long, default_value = "13.3333333333")]
        width: f64,
        /// Slide height in inches (default: 7.5 for 16:9)
        #[arg(long, default_value = "7.5")]
        height: f64,
    },
}

impl Executable for OfficeCommand {
    fn execute(self) -> Result<()> {
        match self.action {
            OfficeAction::Extract { file } => cmd_extract(&file),
            OfficeAction::Unpack { file, output } => cmd_unpack(&file, &output),
            OfficeAction::Pack { input, output } => cmd_pack(&input, &output),
            OfficeAction::Clean { dir } => cmd_clean(&dir),
            OfficeAction::AddSlide { dir, source } => cmd_add_slide(&dir, &source),
            OfficeAction::Validate { path, auto_repair } => cmd_validate(&path, auto_repair),
            OfficeAction::Thumbnail {
                file,
                output_prefix,
                cols,
            } => cmd_thumbnail(&file, &output_prefix, cols),
            OfficeAction::Comment {
                dir,
                id,
                text,
                author,
                initials,
                parent,
            } => cmd_comment(&dir, id, &text, &author, &initials, parent),
            OfficeAction::AcceptChanges { input, output } => cmd_accept_changes(&input, &output),
            OfficeAction::Recalc { file, timeout } => cmd_recalc(&file, timeout),
            OfficeAction::Soffice { args } => cmd_soffice(&args),
            OfficeAction::OverlayText {
                image,
                text,
                x,
                y,
                scale,
                color,
                shadow,
                output,
            } => cmd_overlay_text(
                &image,
                &text,
                x,
                y,
                scale,
                &color,
                shadow.as_deref(),
                output.as_deref(),
            ),
            OfficeAction::MakeSlide {
                image,
                output,
                texts,
                width,
                height,
            } => cmd_make_slide(&image, &output, texts.as_deref(), width, height),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn accept_changes_rejects_non_utf8_input_with_context() {
        use std::os::unix::ffi::OsStringExt;

        let dir = tempfile::tempdir().unwrap();
        let input = dir
            .path()
            .join(std::ffi::OsString::from_vec(b"input.doc\xff".to_vec()));
        // APFS rejects non-UTF-8 paths (EILSEQ). Exercise the absent path:
        // UTF-8 validation precedes the existence check.
        if let Err(error) = fs::write(&input, b"docx") {
            if error.raw_os_error() == Some(92) {
                writeln!(std::io::stderr(), "APFS: calling cmd_accept_changes").unwrap();
            } else {
                panic!("unexpected fixture creation error: {error}");
            }
        }
        let output = dir.path().join("output.docx");

        let error = cmd_accept_changes(&input, &output).unwrap_err();

        assert!(error.to_string().contains("Office path"));
        assert!(error.to_string().contains("UTF-8"));
        assert!(!output.exists(), "output must not be copied on error");
    }
}
