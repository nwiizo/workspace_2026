use super::{Image, MAX_BYTES, bounded, invalid, layers, parse};
use crate::{Error, Result};
use sha2::{Digest, Sha256};
use std::time::Duration;

const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

fn http(err: ureq::Error) -> Error {
    match err {
        ureq::Error::Status(code, _) => invalid(&format!("registry HTTP {code}")),
        ureq::Error::Transport(e) => invalid(&format!("registry transport: {:?}", e.kind())),
    }
}

impl Image {
    pub(crate) fn reference(reference: &str) -> Result<(&str, String, &str)> {
        if reference.is_empty()
            || !reference
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-:@".contains(&b))
            || reference.split('/').any(|p| matches!(p, "" | "." | ".."))
        {
            return Err(invalid("invalid image reference"));
        }
        let (repository, tag) = if let Some((repo, digest)) = reference.split_once('@') {
            if !digest
                .strip_prefix("sha256:")
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(invalid("expected sha256 digest"));
            }
            (repo, digest)
        } else if let Some((repo, tag)) = reference.rsplit_once(':')
            && !tag.contains('/')
        {
            (repo, tag)
        } else {
            (reference, "latest")
        };
        let (host, repo) = match repository.split_once('/') {
            Some(("docker.io" | "index.docker.io" | "registry-1.docker.io", path)) => {
                ("registry-1.docker.io", path)
            }
            Some((host, path)) if host.contains(['.', ':']) => (host, path),
            _ => ("registry-1.docker.io", repository),
        };
        let repo = if host == "registry-1.docker.io" && !repo.contains('/') {
            format!("library/{repo}")
        } else {
            repo.to_owned()
        };
        if host.contains('@')
            || repo.is_empty()
            || repo.contains(['@', ':'])
            || tag.is_empty()
            || tag.contains(['@', '/'])
        {
            return Err(invalid("invalid image reference"));
        }
        Ok((host, repo, tag))
    }
    /// Pull a public linux/arm64 manifest. The guest itself receives no network access.
    pub fn pull(reference: &str) -> Result<Self> {
        let (host, repo, tag) = Self::reference(reference)?;
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(90))
            .build();
        let base = format!("https://{host}/v2/{repo}");
        let mut token = None;
        if host == "registry-1.docker.io" {
            let reply = agent
                .get("https://auth.docker.io/token")
                .query("service", "registry.docker.io")
                .query("scope", &format!("repository:{repo}:pull"))
                .call()
                .map_err(http)?;
            let json = parse(&bounded(reply.into_reader(), 1 << 20)?)?;
            token = Some(
                json["token"]
                    .as_str()
                    .ok_or_else(|| invalid("missing registry token"))?
                    .to_owned(),
            );
        }
        let get = |kind: &str, id: &str| -> Result<Vec<u8>> {
            let mut req = agent.get(&format!("{base}/{kind}/{id}"));
            if kind == "manifests" {
                req = req.set("Accept", ACCEPT);
            }
            if let Some(token) = &token {
                req = req.set("Authorization", &format!("Bearer {token}"));
            }
            bounded(
                req.call().map_err(http)?.into_reader(),
                if kind == "manifests" {
                    4 << 20
                } else {
                    MAX_BYTES
                },
            )
        };
        let json = get("manifests", tag)?;
        if let Some(hash) = tag.strip_prefix("sha256:")
            && format!("{:x}", Sha256::digest(&json)) != hash
        {
            return Err(invalid("manifest digest mismatch"));
        }
        layers::resolve(parse(&json)?, |kind, hash| {
            get(kind, &format!("sha256:{hash}"))
        })
    }
}
