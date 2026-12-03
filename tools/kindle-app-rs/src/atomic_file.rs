use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result};
use tempfile::Builder;

pub(crate) fn write(
    path: &Path,
    overwrite: bool,
    write_contents: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    let parent = path.parent().context("output must have a file name")?;
    let mut builder = Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut temporary = builder
        .tempfile_in(parent)
        .with_context(|| format!("failed to create a temporary file for {}", path.display()))?;
    write_contents(temporary.as_file_mut())
        .with_context(|| format!("failed to write {}", path.display()))?;
    if overwrite {
        temporary.persist(path)
    } else {
        temporary.persist_noclobber(path)
    }
    .map_err(|error| error.error)
    .with_context(|| format!("failed to finalize {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write};

    #[test]
    fn another_writer_can_win_before_the_file_is_published() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("book.pdf");
        let result = super::write(&output, false, |file| {
            file.write_all(b"second")?;
            fs::write(&output, b"first")?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(output).unwrap(), b"first");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
