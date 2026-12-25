use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use licoup_foundation::upstream_endpoints::{GITHUB_CONTENT_HOST, GITHUB_HOST, GITHUB_ORIGIN};
use serde_json::Value;
use url::Url;

use super::super::{constants::MAX_UPDATE_METADATA_BYTES, params::bool_param};

pub(super) struct Source {
    local: Option<PathBuf>,
    repo: String,
    agent: ureq::Agent,
    force: bool,
}

impl Source {
    pub(super) fn new(params: &Value) -> Result<Self> {
        let repo = params["repo"].as_str().unwrap_or("LicoLand/Lico-CLI");
        let (org, name) = repo
            .split_once('/')
            .context("invalid CLI update repository")?;
        ensure!(
            [org, name].iter().all(|part| !part.is_empty()
                && part.len() <= 100
                && !matches!(*part, "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))),
            "invalid CLI update repository"
        );
        Ok(Self {
            repo: repo.to_owned(),
            local: params["manifestPath"].as_str().map(PathBuf::from),
            agent: ureq::AgentBuilder::new()
                .redirects(0)
                .user_agent("licoup-self-update")
                .build(),
            force: bool_param(params, "force")?,
        })
    }

    pub(super) fn manifest(&self) -> Result<Value> {
        if let Some(path) = &self.local {
            return document(path);
        }
        parse_document(self.get(&format!(
            "{GITHUB_ORIGIN}/{}/releases/latest/download/licoup-update-manifest.json",
            self.repo
        ))?)
    }

    pub(super) fn archive(&self, version: &str, name: &str) -> Result<Box<dyn Read>> {
        if let Some(path) = &self.local {
            return Ok(Box::new(regular_file(&path.with_file_name(name))?));
        }
        self.get(&format!(
            "{GITHUB_ORIGIN}/{}/releases/download/v{version}/{name}",
            self.repo
        ))
    }

    fn get(&self, address: &str) -> Result<Box<dyn Read>> {
        let mut url = Url::parse(address)?;
        for _ in 0..=4 {
            ensure!(
                url.scheme() == "https"
                    && url.host_str().is_some_and(|host| host == GITHUB_HOST
                        || host
                            .strip_suffix(GITHUB_CONTENT_HOST)
                            .is_some_and(|prefix| prefix.ends_with('.')))
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.port().is_none(),
                "invalid CLI release URL"
            );
            let mut req = self.agent.get(url.as_str());
            if self.force {
                req = req.set("Cache-Control", "no-cache");
            }
            let response = req.call().map_err(|_| anyhow!("CLI update fetch failed"))?;
            match response.status() {
                200 => return Ok(response.into_reader()),
                301 | 302 | 303 | 307 | 308 => {
                    url = url.join(
                        response
                            .header("Location")
                            .context("invalid CLI release redirect")?,
                    )?
                }
                _ => bail!("CLI update fetch failed"),
            }
        }
        bail!("too many CLI release redirects")
    }
}

fn regular_file(path: &Path) -> Result<fs::File> {
    let parent = path.parent().context("invalid CLI release file")?;
    licoup_foundation::platform::file_security::validate_private_path_ancestors(parent)?;
    ensure!(
        fs::symlink_metadata(path)
            .context("CLI release file unavailable")?
            .is_file(),
        "invalid CLI release file"
    );
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).context("CLI release file unavailable")?;
    ensure!(file.metadata()?.is_file(), "invalid CLI release file");
    Ok(file)
}

pub(super) fn document(path: &Path) -> Result<Value> {
    parse_document(regular_file(path)?)
}

fn parse_document(reader: impl Read) -> Result<Value> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_UPDATE_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_UPDATE_METADATA_BYTES,
        "CLI update metadata exceeds limit"
    );
    serde_json::from_slice(&bytes).map_err(|_| anyhow!("invalid CLI update metadata"))
}
