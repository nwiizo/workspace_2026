use rust_linux_native::{Image, ImageStore};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, io};

fn tar(files: &[(&str, &[u8])]) -> io::Result<Vec<u8>> {
    let mut archive = tar::Builder::new(Vec::new());
    for (name, bytes) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        archive.append_data(&mut header, name, *bytes)?;
    }
    archive.into_inner()
}

fn descriptor(root: &std::path::Path, data: &[u8]) -> io::Result<Value> {
    let id = format!("{:x}", Sha256::digest(data));
    fs::write(root.join(&id), data)?;
    Ok(json!({"size":data.len(),"digest":format!("sha256:{id}")}))
}

#[test]
fn load_archives_and_verify_content_and_cache() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let config=json!({"os":"linux","architecture":"arm64","config":{"Cmd":["test"],"User":"guest","ExposedPorts":{"8080/tcp":{}}}}).to_string();
    let base = tar(&[("old", b"hidden"), ("dir/lower", b"hidden")])?;
    let top = tar(&[
        ("dir/new", b"present"),
        ("dir/.wh..wh..opq", b""),
        (".wh.old", b""),
    ])?;
    let manifest = json!([{"Config":"config.json","Layers":["1.tar","2.tar"]}]).to_string();
    let saved = tar(&[
        ("manifest.json", manifest.as_bytes()),
        ("config.json", config.as_bytes()),
        ("1.tar", &base),
        ("2.tar", &top),
    ])?;
    fs::write(root.join("docker.tar"), saved)?;
    let image = Image::load(root.join("docker.tar"))?;
    assert_eq!(image.cmd, ["test"]);
    assert_eq!(image.user, "guest");
    assert_eq!(image.exposed_ports, ["8080/tcp"]);
    let mut flat = Vec::new();
    image.write_to(&mut flat)?;
    assert!(flat.windows(7).any(|w| w == b"present"));
    assert!(!flat.windows(6).any(|w| w == b"hidden"));
    let blobs = root.join("blobs/sha256");
    fs::create_dir_all(&blobs)?;
    let manifest = json!({"config":descriptor(&blobs,config.as_bytes())?,
        "layers":[descriptor(&blobs,&base)?,descriptor(&blobs,&top)?]})
    .to_string();
    let desc = descriptor(&blobs, manifest.as_bytes())?;
    let index = json!({"manifests":[desc]});
    fs::write(root.join("index.json"), index.to_string())?;
    let oci = Image::load(root)?;
    let mut other = Vec::new();
    oci.write_to(&mut other)?;
    assert_eq!(other, flat);
    fs::write(
        blobs.join(format!("{:x}", Sha256::digest(&base))),
        b"corrupt",
    )?;
    assert!(Image::load(root).is_err());
    let store = ImageStore::new(root.join("cache"));
    assert!(store.list()?.is_empty());
    store.put("example/app:v1", &image)?;
    let entry = store.find("example/app:v1")?.expect("cached");
    assert_eq!(store.open(&entry.id[..12])?.cmd, ["test"]);
    store.remove(&entry.id)?;
    store.put("docker.io/library/alpine:3.21", &image)?;
    assert_eq!(store.open("alpine:3.21")?.cmd, ["test"]);
    store.remove("alpine:3.21")?;
    assert!(store.list()?.is_empty());
    Ok(())
}
