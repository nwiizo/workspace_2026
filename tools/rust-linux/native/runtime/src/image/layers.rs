use super::{Image, MAX_BYTES, bounded, invalid, parse};
use crate::Result;
use flate2::read::GzDecoder;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};

fn archive(bytes: &[u8]) -> tar::Archive<Box<dyn Read + '_>> {
    if bytes.starts_with(&[31, 139]) {
        tar::Archive::new(Box::new(GzDecoder::new(bytes)))
    } else {
        tar::Archive::new(Box::new(bytes))
    }
}

fn clean(path: &Path) -> Result<PathBuf> {
    let mut name = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(item) => name.push(item),
            Component::CurDir => (),
            _ => return Err(invalid("unsafe layer path")),
        }
    }
    Ok(name)
}

#[derive(Default)]
struct Tree {
    entries: BTreeMap<PathBuf, (tar::Header, Vec<u8>)>,
    budget: usize,
}

impl Tree {
    fn apply(&mut self, bytes: &[u8]) -> Result<()> {
        let mut added = Vec::new();
        for item in archive(bytes).entries()? {
            let mut item = item?;
            let name = clean(&item.path()?)?;
            if name.as_os_str().is_empty() {
                continue;
            }
            let base = name
                .file_name()
                .and_then(|p| p.to_str())
                .ok_or_else(|| invalid("invalid layer name"))?;
            if let Some(hidden) = base.strip_prefix(".wh.") {
                if hidden == ".wh..opq" {
                    let dir = name.parent().ok_or_else(|| invalid("invalid whiteout"))?;
                    self.entries
                        .retain(|path, _| path == dir || !path.starts_with(dir));
                } else {
                    let victim = name.with_file_name(hidden);
                    self.entries.retain(|path, _| !path.starts_with(&victim));
                }
                continue;
            }
            let header = item.header().clone();
            let kind = header.entry_type();
            if !matches!(
                kind,
                tar::EntryType::Regular
                    | tar::EntryType::Directory
                    | tar::EntryType::Symlink
                    | tar::EntryType::Link
            ) {
                return Err(invalid("unsupported layer entry"));
            }
            self.budget = self
                .budget
                .checked_add(512 + item.size().min(MAX_BYTES as u64 + 1) as usize)
                .ok_or_else(|| invalid("layers too large"))?;
            if self.budget > MAX_BYTES {
                return Err(invalid("layers exceed 256 MiB"));
            }
            let data = bounded(&mut item, MAX_BYTES)?;
            added.push((name, (header, data)));
        }
        // A whiteout affects only older layers, regardless of archive order.
        for (name, entry) in added {
            if !entry.0.entry_type().is_dir()
                && self
                    .entries
                    .get(&name)
                    .is_some_and(|(h, _)| h.entry_type().is_dir())
            {
                self.entries.retain(|p, _| !p.starts_with(&name));
            }
            self.entries.insert(name, entry);
        }
        Ok(())
    }

    fn finish(self, config: &Value) -> Result<Image> {
        let mut out = tar::Builder::new(Vec::new());
        // Hard links must follow the files they reference.
        let mut entries: Vec<_> = self.entries.into_iter().collect();
        entries.sort_by_key(|(_, (header, _))| header.entry_type().is_hard_link());
        for (path, (mut header, bytes)) in entries {
            out.append_data(&mut header, path, &bytes[..])?;
        }
        Image::with_config(out.into_inner()?, config)
    }
}

fn digest(value: &Value) -> Result<&str> {
    value["digest"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| invalid("missing SHA-256"))
}

fn blob(
    desc: &Value,
    kind: &str,
    get: &mut impl FnMut(&str, &str) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    let hash = digest(desc)?;
    let bytes = get(kind, hash)?;
    if format!("{:x}", Sha256::digest(&bytes)) != hash
        || desc["size"]
            .as_u64()
            .is_some_and(|n| n != bytes.len() as u64)
    {
        return Err(invalid("descriptor does not match blob"));
    }
    Ok(bytes)
}

pub(super) fn resolve(
    mut manifest: Value,
    mut get: impl FnMut(&str, &str) -> Result<Vec<u8>>,
) -> Result<Image> {
    for _ in 0..4 {
        let Some(list) = manifest["manifests"].as_array() else {
            break;
        };
        let selected = list
            .iter()
            .find(|d| d["platform"]["architecture"] == "arm64" && d["platform"]["os"] == "linux")
            .or_else(|| list.iter().find(|d| d["platform"].is_null()))
            .ok_or_else(|| invalid("no linux/arm64 image"))?;
        manifest = parse(&blob(selected, "manifests", &mut get)?)?;
    }
    let config = parse(&blob(&manifest["config"], "blobs", &mut get)?)?;
    let mut tree = Tree::default();
    for layer in manifest["layers"]
        .as_array()
        .ok_or_else(|| invalid("missing layers"))?
    {
        tree.apply(&blob(layer, "blobs", &mut get)?)?;
    }
    tree.finish(&config)
}

impl Image {
    /// Load a Docker save archive, an OCI layout (directory or tar), or a saved image.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if path.is_dir() {
            let index = parse(&bounded(fs::File::open(path.join("index.json"))?, 1 << 20)?)?;
            return resolve(index, |_, hash| {
                bounded(
                    fs::File::open(path.join("blobs/sha256").join(hash))?,
                    MAX_BYTES,
                )
            });
        }
        let data = bounded(fs::File::open(path)?, MAX_BYTES + (2 << 20))?;
        if data.starts_with(super::MAGIC) {
            return Self::read(&data[..]);
        }
        let mut files = BTreeMap::new();
        let mut left = MAX_BYTES;
        for entry in archive(&data).entries()? {
            let entry = entry?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let name = clean(&entry.path()?)?;
            let bytes = bounded(entry, left)?;
            left = left
                .checked_sub(bytes.len() + 512)
                .ok_or_else(|| invalid("archive too large"))?;
            files.insert(name, bytes);
        }
        let file = |name: &str| {
            files
                .get(Path::new(name))
                .ok_or_else(|| invalid("missing archive member"))
        };
        if let Some(index) = files.get(Path::new("index.json")) {
            return resolve(parse(index)?, |_, hash| {
                file(&format!("blobs/sha256/{hash}")).cloned()
            });
        }
        let manifest = parse(file("manifest.json")?)?;
        for entry in manifest
            .as_array()
            .ok_or_else(|| invalid("invalid Docker save manifest"))?
        {
            let config = parse(file(
                entry["Config"]
                    .as_str()
                    .ok_or_else(|| invalid("missing image config"))?,
            )?)?;
            if config["architecture"] != "arm64" || config["os"] != "linux" {
                continue;
            }
            let mut tree = Tree::default();
            for layer in super::strings(&entry["Layers"])? {
                tree.apply(file(&layer)?)?;
            }
            return tree.finish(&config);
        }
        Err(invalid("no linux/arm64 image"))
    }
}
