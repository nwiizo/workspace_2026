use crate::{Error, Guest, Linux};
use unkernel_rs::{DEFAULT_BUNDLE_SHA256, ExecOptions, Vm, VmConfig, cache};

pub(super) const ROOT: &str = "/mnt/image";

impl Linux {
    /// Boot the pinned bundle offline and unpack a trusted, flattened rootfs tar in the guest.
    /// The bundle is staged in a private temporary directory while the kernel loads.
    pub fn from_embedded(bundle: &[u8], rootfs: &[u8]) -> Result<Self, Error> {
        if cache::sha256_hex(bundle) != DEFAULT_BUNDLE_SHA256 {
            return Err(Error::BundleChecksum);
        }
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("unkernel.wasm");
        std::fs::write(&path, bundle)?;
        let vm = Vm::boot(VmConfig {
            distro: None,
            offline: true,
            bundle_file: Some(path),
            cache_dir: Some(temp.path().to_owned()),
            no_disk_cache: true,
            ..VmConfig::default()
        })
        .map_err(|e| Error::Boot(e.into()))?;

        let mut unpack = ExecOptions::new(
            "sh",
            ["-c", r#"mkdir "$1" && tar -xof - -C "$1""#, "unpack", ROOT],
        );
        unpack.user = Some("root".into());
        unpack.stdin = Some(rootfs.to_vec());
        let result = vm.exec(&unpack).map_err(|e| Error::Exec(e.into()))?;
        if result.exit_code != Some(0) {
            return Err(Error::Rootfs(result.stderr_lossy()));
        }
        Ok(Self(Guest::Embedded(Box::new(vm))))
    }
}
