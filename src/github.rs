use crate::skate::Platform;
use anyhow::{anyhow, bail};
use serde::{Deserialize, Serialize};
// Name your user agent after your app?
static APP_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"),);

const SKATE_REPO_API: &str = "https://api.github.com/repos/skateco/skate";

pub struct Client {
    reqwest_client: reqwest::Client,
    repo_api: String,
}
impl Client {
    pub fn new() -> Self {
        Self::with_repo_api(SKATE_REPO_API)
    }

    /// A client for the GitHub REST API of the repository at `repo_api`
    /// (`https://api.github.com/repos/<owner>/<repo>`).
    pub fn with_repo_api(repo_api: &str) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(APP_USER_AGENT)
            .build()
            .unwrap();
        Client {
            reqwest_client: client,
            repo_api: repo_api.trim_end_matches('/').to_string(),
        }
    }

    /// The published release with exactly this tag, prereleases included. A missing
    /// release is an error naming the tag.
    pub async fn get_release_by_tag(&self, tag: &str) -> anyhow::Result<Release> {
        let url = format!("{}/releases/tags/{}", self.repo_api, tag);
        let resp = self
            .reqwest_client
            .get(&url)
            .send()
            .await
            .map_err(|e| anyhow!("failed to look up release {}: {}", tag, e))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            bail!("no published release with tag {} ({})", tag, url);
        }
        if !status.is_success() {
            bail!(
                "failed to look up release {}: HTTP {} ({})",
                tag,
                status,
                url
            );
        }
        resp.json::<Release>()
            .await
            .map_err(|e| anyhow!("invalid response for release {} ({}): {}", tag, url, e))
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Asset {
    pub url: Option<String>,
    pub name: Option<String>,
    pub label: Option<String>,
    pub content_type: Option<String>,
    pub state: Option<String>,
    pub browser_download_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Release {
    pub name: Option<String>,
    pub tag_name: Option<String>,
    pub prerelease: Option<bool>,
    pub created_at: Option<String>,
    pub published_at: Option<String>,
    pub assets: Option<Vec<Asset>>,
}

impl Release {
    /// The skatelet release asset name for `platform`.
    pub fn skatelet_archive_name(platform: &Platform) -> String {
        let (dl_arch, dl_os, dl_gnu) = platform.arch_as_linux_target_triple();
        format!("skatelet-{dl_arch}-{dl_os}-{dl_gnu}.tar.gz")
    }

    pub fn find_skatelet_archive(&self, platform: &Platform) -> Option<String> {
        self.assets.as_ref()?;
        let filename = Self::skatelet_archive_name(platform);
        let asset = self.assets.as_ref().unwrap().iter().find(|asset| {
            if asset.name.is_none() {
                return false;
            }

            if asset.name.as_ref().unwrap() != &filename {
                return false;
            }

            if asset.browser_download_url.is_none() {
                return false;
            }
            if asset.browser_download_url.as_ref().unwrap().is_empty() {
                return false;
            }

            true
        });

        asset?;

        Some(asset.unwrap().browser_download_url.clone().unwrap())
    }
}
