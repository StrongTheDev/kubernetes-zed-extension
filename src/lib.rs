//! Zed side of the Kubernetes extension.
//!
//! Zed extensions run as sandboxed WASM and cannot draw UI or talk to a
//! cluster themselves, so this crate only *locates and launches* the native
//! `kube-lsp` language server for YAML files (hover docs, code actions,
//! diagnostics, completion, outline, inlay hints).
//!
//! Binary lookup order: the `binary` path from settings (handy while
//! developing), then the latest release downloaded from GitHub into the
//! extension's work directory, then `kube-lsp` on PATH.

use zed_extension_api::{
    self as zed, serde_json, settings::LspSettings, Command, LanguageServerId, Result, Worktree,
};

const BINARY: &str = "kube-lsp";
const REPO: &str = "StrongTheDev/kubernetes-zed-extension";
/// Release tags, which are also the download directories.
const RELEASE_PREFIX: &str = "kube-lsp-v";

#[derive(Default)]
struct KubernetesExtension {
    /// Release in use since Zed started, relative to the work directory.
    downloaded: Option<String>,
}

fn missing_binary_message(download_error: &str) -> String {
    format!(
        "`{BINARY}` could not be downloaded ({download_error}) and is not on PATH. Install it with \
         `cargo install --path kube-lsp` from the extension repository, or set \
         `lsp.kube-lsp.binary.path` in your Zed settings."
    )
}

/// Release asset for this platform; must match `.github/workflows/kube-lsp.yml`.
fn asset_name() -> Result<(String, zed::DownloadedFileType, &'static str)> {
    let (os, arch) = zed::current_platform();
    let arch = match arch {
        zed::Architecture::Aarch64 => "aarch64",
        zed::Architecture::X8664 => "x86_64",
        zed::Architecture::X86 => return Err("32-bit x86 is not supported".into()),
    };
    Ok(match os {
        zed::Os::Mac => (format!("{BINARY}-{arch}-apple-darwin.tar.gz"), zed::DownloadedFileType::GzipTar, BINARY),
        zed::Os::Linux => (format!("{BINARY}-{arch}-unknown-linux-musl.tar.gz"), zed::DownloadedFileType::GzipTar, BINARY),
        zed::Os::Windows => (format!("{BINARY}-{arch}-pc-windows-msvc.zip"), zed::DownloadedFileType::Zip, "kube-lsp.exe"),
    })
}

/// `kube-lsp-v1.2.3` → `[1, 2, 3]`.
fn version_of(dir: &str) -> Option<Vec<u32>> {
    dir.strip_prefix(RELEASE_PREFIX)?.split('.').map(|part| part.parse().ok()).collect()
}

fn is_file(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

/// Releases downloaded earlier, newest first, as paths relative to the
/// extension's work directory.
fn installed(exe: &str) -> Vec<String> {
    let mut found: Vec<(Vec<u32>, String)> = std::fs::read_dir(".")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let dir = entry.file_name().to_string_lossy().into_owned();
            let path = format!("{dir}/{exe}");
            Some((version_of(&dir).filter(|_| is_file(&path))?, path))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().map(|(_, path)| path).collect()
}

impl KubernetesExtension {
    /// The latest released `kube-lsp`, downloaded when it isn't there yet.
    ///
    /// The path is relative on purpose: Zed resolves commands against the
    /// extension's work directory, and an absolute path seen from WASM
    /// (`/C:/…`) is not one Windows understands.
    fn latest_release(&self, language_server_id: &LanguageServerId) -> Result<String> {
        let status = |s: zed::LanguageServerInstallationStatus| {
            zed::set_language_server_installation_status(language_server_id, &s);
        };
        let (asset_name, file_type, exe) = asset_name()?;
        status(zed::LanguageServerInstallationStatus::CheckingForUpdate);
        let result = (|| {
            let release = zed::latest_github_release(
                REPO,
                zed::GithubReleaseOptions { require_assets: true, pre_release: false },
            )?;
            let dir = release.version.clone();
            if version_of(&dir).is_none() {
                return Err(format!("unexpected release name {dir}"));
            }
            let path = format!("{dir}/{exe}");
            if is_file(&path) {
                return Ok(path);
            }
            let asset = release
                .assets
                .iter()
                .find(|a| a.name == asset_name)
                .ok_or_else(|| format!("release {dir} has no asset {asset_name}"))?;
            status(zed::LanguageServerInstallationStatus::Downloading);
            zed::download_file(&asset.download_url, &dir, file_type)
                .map_err(|e| format!("downloading {asset_name}: {e}"))?;
            zed::make_file_executable(&path)?;
            for old in installed(exe).iter().filter(|p| **p != path) {
                if let Some((dir, _)) = old.split_once('/') {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
            Ok(path)
        })();
        status(zed::LanguageServerInstallationStatus::None);
        // Offline or rate limited: an earlier download is better than nothing.
        result.or_else(|e| installed(exe).into_iter().next().ok_or(e))
    }

    /// The downloaded release, else `kube-lsp` from PATH.
    fn binary(&mut self, on_path: Option<String>, language_server_id: &LanguageServerId) -> Result<String> {
        if let Some(path) = self.downloaded.as_ref().filter(|p| is_file(p)) {
            return Ok(path.clone());
        }
        match self.latest_release(language_server_id) {
            Ok(path) => {
                self.downloaded = Some(path.clone());
                Ok(path)
            }
            Err(e) => on_path.ok_or_else(|| missing_binary_message(&e)),
        }
    }
}

impl zed::Extension for KubernetesExtension {
    fn new() -> Self {
        Self::default()
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<Command> {
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree)
            .unwrap_or_default();
        let (path, args, extra_env) = match settings.binary {
            Some(b) => (b.path, b.arguments, b.env),
            None => (None, None, None),
        };
        let command = match path {
            Some(path) => path,
            None => self.binary(worktree.which(BINARY), language_server_id)?,
        };
        // The shell env carries KUBECONFIG, cloud-provider auth helpers, etc.
        let mut env = worktree.shell_env();
        env.extend(extra_env.unwrap_or_default());
        Ok(Command { command, args: args.unwrap_or_else(|| vec!["lsp".into()]), env })
    }

    fn language_server_initialization_options(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &Worktree,
    ) -> Result<Option<serde_json::Value>> {
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree)
            .unwrap_or_default();
        Ok(settings.initialization_options.or(settings.settings))
    }
}

zed::register_extension!(KubernetesExtension);
