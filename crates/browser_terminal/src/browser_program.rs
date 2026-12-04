//! Finds the terminal-browser program on `PATH`, or downloads a pinned release into the miZed data directory.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use github_releases::{AssetKind, download_server_binary};
use gpui::{App, AppContext as _, Task};

pub(crate) const PROGRAM: &str = "terminal-browser";

/// The release that miZed downloads when `PATH` has no terminal-browser.
pub(crate) const MANAGED_VERSION: &str = "v0.16.7";

struct ReleaseAsset {
    arch: &'static str,
    target: &'static str,
    sha256: &'static str,
}

/// The checksums come from the install script of the same release.
const RELEASE_ASSETS: &[ReleaseAsset] = &[
    ReleaseAsset {
        arch: "aarch64",
        target: "darwin-arm64",
        sha256: "63d95190833af3d0a6e57f82643ce5bcf6dbddb152afa74d6f288ad6ba80f547",
    },
    ReleaseAsset {
        arch: "x86_64",
        target: "darwin-x64",
        sha256: "2cc8460ac3ae7daa81f014663f89b9f0752da015d06c4f93961b378db07f3451",
    },
];

/// Returns terminal-browser from `PATH`, else the copy that miZed downloaded before.
pub(crate) fn installed_program() -> Option<PathBuf> {
    if let Ok(program) = which::which(PROGRAM) {
        return Some(program);
    }
    let managed_program = managed_program(&managed_version_dir());
    managed_program.is_file().then_some(managed_program)
}

/// Downloads the pinned release, checks its SHA-256, and removes the other downloaded versions.
pub(crate) fn install_managed_program(cx: &App) -> Task<Result<PathBuf>> {
    let http_client = cx.http_client();
    let executor = cx.background_executor().clone();
    cx.background_spawn(async move {
        let asset = release_asset(std::env::consts::ARCH)?;
        let install_root = managed_install_root();
        std::fs::create_dir_all(&install_root)
            .with_context(|| format!("create {PROGRAM} directory {install_root:?}"))?;
        let version_dir = managed_version_dir();
        let url = format!(
            "https://terminal-browser.sh/install/dl/stable/{MANAGED_VERSION}/{PROGRAM}-{target}.tar.gz",
            target = asset.target,
        );
        download_server_binary(
            &executor,
            http_client,
            &url,
            Some(asset.sha256),
            &version_dir,
            AssetKind::TarGz,
        )
        .await
        .with_context(|| format!("download {PROGRAM} {MANAGED_VERSION} from {url}"))?;
        util::fs::remove_matching(&install_root, |path| path != version_dir).await;

        let program = managed_program(&version_dir);
        ensure!(
            program.is_file(),
            "download {PROGRAM} {MANAGED_VERSION}: the archive has no {program:?}"
        );
        Ok(program)
    })
}

fn release_asset(arch: &str) -> Result<&'static ReleaseAsset> {
    RELEASE_ASSETS
        .iter()
        .find(|asset| asset.arch == arch)
        .with_context(|| format!("download {PROGRAM}: no release for the {arch} architecture"))
}

fn managed_install_root() -> PathBuf {
    paths::data_dir().join(PROGRAM)
}

fn managed_version_dir() -> PathBuf {
    managed_install_root().join(MANAGED_VERSION)
}

/// The release archive holds one `terminal-browser` directory with the launcher script in `bin`.
fn managed_program(version_dir: &Path) -> PathBuf {
    version_dir.join(PROGRAM).join("bin").join(PROGRAM)
}
