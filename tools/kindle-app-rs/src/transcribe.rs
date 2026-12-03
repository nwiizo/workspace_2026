use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use clap::Args;
use tempfile::NamedTempFile;

use crate::atomic_file;
use crate::image_ops::{CropBox, list_page_images, parse_crop_box};

#[derive(Debug, Args)]
pub struct TranscribeOptions {
    #[arg(long)]
    input: PathBuf,
    /// Markdown file with one section per captured screen.
    #[arg(long)]
    pub output: PathBuf,
    /// Body region in screenshot pixels: left,top,right,bottom.
    #[arg(long, value_parser = parse_crop_box)]
    crop: Option<CropBox>,
    /// Tesseract language model (vertical Japanese by default).
    #[arg(long, default_value = "jpn_vert")]
    lang: String,
    /// Tesseract page segmentation mode (5 for a single vertical text block).
    #[arg(long, default_value_t = 5)]
    psm: u8,
    #[arg(long)]
    tessdata_dir: Option<PathBuf>,
    #[arg(long)]
    overwrite: bool,
}

impl TranscribeOptions {
    pub fn write_transcript(&self) -> Result<usize> {
        ensure!(
            self.overwrite || !self.output.exists(),
            "output already exists; pass --overwrite to replace it: {}",
            self.output.display()
        );
        let pages = list_page_images(&self.input)?;
        ensure!(
            !pages.is_empty(),
            "no page_*.png images found in {}",
            self.input.display()
        );
        if let Some(parent) = self.output.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        atomic_file::write(&self.output, self.overwrite, |file| {
            let mut writer = BufWriter::new(file);
            for page in &pages {
                let text = self
                    .recognize(page)
                    .with_context(|| format!("OCR failed for {}", page.display()))?;
                let name = page
                    .file_name()
                    .context("missing page file name")?
                    .to_string_lossy();
                writeln!(writer, "## {name}\n")?;
                if text.trim().is_empty() {
                    writeln!(writer, "（OCRで文字を検出できませんでした）\n")?;
                } else {
                    writeln!(writer, "{}\n", text.trim_end())?;
                }
            }
            writer.flush()?;
            Ok(())
        })?;
        Ok(pages.len())
    }

    fn recognize(&self, page: &Path) -> Result<String> {
        let cropped;
        let input = if let Some(crop) = self.crop {
            let image = image::open(page)?;
            crop.validate(image.width(), image.height(), page)?;
            cropped = NamedTempFile::new()?;
            crop.apply(&image)
                .save_with_format(cropped.path(), image::ImageFormat::Png)?;
            cropped.path()
        } else {
            page
        };
        let mut command = Command::new("tesseract");
        command.arg(std::path::absolute(input)?).arg("stdout");
        if let Some(dir) = &self.tessdata_dir {
            command.arg("--tessdata-dir").arg(dir);
        }
        let result = command
            .arg("-l")
            .arg(&self.lang)
            .arg("--psm")
            .arg(self.psm.to_string())
            .output()
            .context("failed to run tesseract; install the Tesseract CLI and its language model")?;
        ensure!(
            result.status.success(),
            "tesseract {}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr).trim()
        );
        String::from_utf8(result.stdout).context("Tesseract returned invalid UTF-8")
    }
}
