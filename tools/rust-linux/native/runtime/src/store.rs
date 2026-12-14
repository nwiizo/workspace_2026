//! Local images. The filename is a hash so a reference is never a host path.
use crate::{Error, Image, Result};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::PathBuf,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedImage {
    pub reference: String,
    /// Digest of the saved Rust image, independent of registry compression.
    pub id: String,
    pub bytes: u64,
}

#[derive(Clone, Debug)]
pub struct ImageStore {
    dir: PathBuf,
}

fn header(file: &mut File) -> Result<String> {
    let mut n = [0; 2];
    file.read_exact(&mut n)?;
    let mut name = vec![0; u16::from_le_bytes(n) as usize];
    file.read_exact(&mut name)?;
    String::from_utf8(name).map_err(|_| Error::Protocol)
}

impl ImageStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }
    fn path(&self, name: &str) -> PathBuf {
        self.dir
            .join(format!("{:x}.rli", Sha256::digest(name.as_bytes())))
    }
    pub fn put(&self, name: &str, image: &Image) -> Result<()> {
        let len = u16::try_from(name.len()).map_err(|_| Error::InvalidArgument)?;
        if len == 0 || name.chars().any(char::is_control) {
            return Err(Error::InvalidArgument);
        }
        fs::create_dir_all(&self.dir)?;
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        file.write_all(&len.to_le_bytes())?;
        file.write_all(name.as_bytes())?;
        image.write_to(&mut file)?;
        file.persist(self.path(name)).map_err(|e| e.error)?;
        Ok(())
    }
    pub fn pull(&self, name: &str) -> Result<Image> {
        let image = Image::pull(name)?;
        self.put(name, &image)?;
        Ok(image)
    }
    pub fn list(&self) -> Result<Vec<CachedImage>> {
        let mut images = Vec::new();
        let dir = match fs::read_dir(&self.dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(images),
            result => result?,
        };
        for entry in dir {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file() || !path.extension().is_some_and(|ext| ext == "rli") {
                continue;
            }
            let mut file = File::open(&path)?;
            let reference = header(&mut file)?;
            if path != self.path(&reference) {
                return Err(Error::Protocol);
            }
            let bytes = file
                .metadata()?
                .len()
                .checked_sub(file.stream_position()?)
                .ok_or(Error::Protocol)?;
            if bytes < 32 {
                return Err(Error::Protocol);
            }
            file.seek(SeekFrom::End(-32))?;
            let mut digest = [0; 32];
            file.read_exact(&mut digest)?;
            let id = digest.iter().map(|b| format!("{b:02x}")).collect();
            images.push(CachedImage {
                reference,
                id,
                bytes,
            });
        }
        images.sort_by(|a, b| a.reference.cmp(&b.reference));
        Ok(images)
    }
    pub fn find(&self, name: &str) -> Result<Option<CachedImage>> {
        let mut images = self.list()?;
        if let Some(index) = images.iter().position(|entry| entry.reference == name) {
            return Ok(Some(images.swap_remove(index)));
        }
        if let Ok(reference) = Image::reference(name)
            && let Some(index) = images
                .iter()
                .position(|entry| Image::reference(&entry.reference).is_ok_and(|r| r == reference))
        {
            return Ok(Some(images.swap_remove(index)));
        }
        let id = name.strip_prefix("sha256:").unwrap_or(name);
        if id.len() < 12 {
            return Ok(None);
        }
        let mut matches = images.into_iter().filter(|entry| entry.id.starts_with(id));
        let first = matches.next();
        if matches.next().is_some() {
            return Err(Error::Configuration("ambiguous image ID, use a reference"));
        }
        Ok(first)
    }
    pub fn open(&self, name: &str) -> Result<Image> {
        let entry = self
            .find(name)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "image is not cached"))?;
        let mut file = File::open(self.path(&entry.reference))?;
        if header(&mut file)? != entry.reference {
            return Err(Error::Protocol);
        }
        Image::read(file)
    }
    pub fn remove(&self, name: &str) -> Result<()> {
        let entry = self
            .find(name)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "image is not cached"))?;
        fs::remove_file(self.path(&entry.reference))?;
        Ok(())
    }
}
