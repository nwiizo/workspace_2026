//! Prepare an offline bundle and the Wasm input for wasm2rs.
use std::{env, fs, path::PathBuf};
use unkernel_rs::{
    DEFAULT_BUNDLE_SHA256, DEFAULT_SMP_SHA256, DEFAULT_UNKERNEL_VERSION, cache, default_cache_dir,
    kwpatch, oci,
};

const USAGE: &str = "usage: prepare NEW_DIRECTORY [OCI_IMAGE]";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let dir = PathBuf::from(args.next().ok_or(USAGE)?);
    let image = args.next();
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    let path =
        cache::resolve_bundle_path(None, &default_cache_dir(), DEFAULT_UNKERNEL_VERSION, false)?;
    let bundle = fs::read(path)?;
    if cache::sha256_hex(&bundle) != DEFAULT_BUNDLE_SHA256 {
        return Err("unexpected unkernel bundle checksum".into());
    }
    let unpacked = kwpatch::unpack_smp_bundle(&bundle)?;
    if cache::sha256_hex(&unpacked.smp_wasm) != DEFAULT_SMP_SHA256 {
        return Err("unexpected SMP kernel checksum".into());
    }
    let rootfs = image
        .map(|name| oci::fetch_oci_rootfs(&name, "arm64", &default_cache_dir(), false))
        .transpose()?;
    fs::create_dir(&dir)?;
    fs::write(dir.join("unkernel.wasm"), bundle)?;
    fs::write(dir.join("kernel.wasm"), unpacked.smp_wasm)?;
    if let Some(rootfs) = rootfs {
        let mut tar = tar::Builder::new(fs::File::create_new(dir.join("rootfs.tar"))?);
        // An absolute symlink in the image refers to the guest, never the build host.
        tar.follow_symlinks(false);
        tar.append_dir_all(".", &rootfs.rootfs_dir)?;
        tar.finish()?;
    }
    Ok(())
}
