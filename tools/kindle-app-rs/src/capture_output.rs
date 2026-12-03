use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use chrono::Local;

use crate::image_ops::list_page_images;

pub(crate) fn prepare(output: &Path, overwrite: bool) -> Result<()> {
    fs::create_dir_all(output)
        .with_context(|| format!("failed to create capture output: {}", output.display()))?;
    let mut files = list_page_images(output)?;
    for entry in fs::read_dir(output)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "metadata.json" || name.to_str().is_some_and(is_pending_page) {
            ensure!(
                entry.file_type()?.is_file(),
                "expected a capture file at {}",
                entry.path().display()
            );
            files.push(entry.path());
        }
    }
    if files.is_empty() {
        return Ok(());
    }
    ensure!(
        overwrite,
        "capture output already contains pages; pass --overwrite to archive and replace them: {}",
        output.display()
    );

    let backup_root = output.join(".capture-backup");
    fs::create_dir_all(&backup_root)?;
    let backup = backup_root.join(Local::now().format("%Y%m%dT%H%M%S%.3f").to_string());
    fs::create_dir(&backup)
        .with_context(|| format!("failed to create capture backup: {}", backup.display()))?;
    for path in files {
        let destination = backup.join(path.file_name().context("capture file has no name")?);
        fs::rename(&path, &destination).with_context(|| {
            format!(
                "failed to archive {} to {}",
                path.display(),
                destination.display()
            )
        })?;
    }
    eprintln!("previous capture archived at {}", backup.display());
    Ok(())
}

pub(crate) fn pending_page_name(page: usize) -> String {
    format!(".{page:04}.pending.png")
}

fn is_pending_page(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|name| name.strip_suffix(".pending.png"))
        .and_then(|number| number.parse::<usize>().ok())
        .is_some_and(|page| page > 0 && pending_page_name(page) == name)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::prepare;

    #[test]
    fn unrelated_pending_names_stay_in_the_output_directory() {
        let directory = tempdir().unwrap();
        let output = directory.path();
        let notes = output.join("notes.pending.txt");
        let drafts = output.join("drafts.pending");
        fs::write(&notes, b"keep").unwrap();
        fs::create_dir(&drafts).unwrap();

        prepare(output, false).unwrap();
        let pending = output.join(".10000.pending.png");
        fs::write(&pending, b"unfinished capture").unwrap();
        assert!(prepare(output, false).is_err());
        prepare(output, true).unwrap();

        assert!(!pending.exists());
        assert_eq!(fs::read(notes).unwrap(), b"keep");
        assert!(drafts.is_dir());
    }

    #[test]
    fn archive_refuses_directories_named_like_capture_files_before_moving_pages() {
        for name in ["metadata.json", ".0002.pending.png"] {
            let directory = tempdir().unwrap();
            let output = directory.path();
            fs::create_dir(output.join(name)).unwrap();
            fs::write(output.join("page_0001.png"), b"old page").unwrap();

            assert!(prepare(output, true).is_err());
            assert!(output.join(name).is_dir());
            assert!(output.join("page_0001.png").is_file());
        }
    }

    #[test]
    fn overwrite_archives_existing_capture_instead_of_deleting_it() {
        let directory = tempdir().unwrap();
        fs::write(directory.path().join("page_0001.png"), b"old page").unwrap();
        fs::write(directory.path().join("metadata.json"), b"old metadata").unwrap();
        fs::write(directory.path().join(".0002.pending.png"), b"pending 2").unwrap();
        fs::write(directory.path().join(".0003.pending.png"), b"pending 3").unwrap();

        assert!(prepare(directory.path(), false).is_err());
        prepare(directory.path(), true).unwrap();

        let backup_root = directory.path().join(".capture-backup");
        let backup = fs::read_dir(backup_root)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(fs::read(backup.join("page_0001.png")).unwrap(), b"old page");
        assert_eq!(
            fs::read(backup.join("metadata.json")).unwrap(),
            b"old metadata"
        );
        assert_eq!(
            fs::read(backup.join(".0002.pending.png")).unwrap(),
            b"pending 2"
        );
        assert_eq!(
            fs::read(backup.join(".0003.pending.png")).unwrap(),
            b"pending 3"
        );
    }
}
