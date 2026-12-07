//! Self-update: fetch the latest GitHub release and replace this binary.
//!
//! The release workflow publishes `atim-<target>.tar.gz` plus a `.sha256`
//! file for each supported target, so an installed atim can update itself
//! without a source checkout: download, verify, unpack, atomically replace
//! the running executable and let systemd restart the service.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use atim_core::im::ImAdapter;
use atim_core::message::MessageTarget;
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// GitHub repository that publishes atim releases.
const REPO: &str = "zitsen/atim";

/// Guards against two chats starting an update at the same time.
static UPDATE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    #[serde(rename = "browser_download_url")]
    url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

/// Run an update and report progress to the chat.
pub(super) async fn run(adapter: Arc<dyn ImAdapter>, target: MessageTarget, force: bool) {
    if UPDATE_IN_PROGRESS.swap(true, Ordering::SeqCst) {
        let _ = adapter
            .send_message(&target, "⏳ 已有更新正在进行，请稍候。")
            .await;
        return;
    }
    let result = update_once(&adapter, &target, force).await;
    UPDATE_IN_PROGRESS.store(false, Ordering::SeqCst);
    if let Err(e) = result {
        tracing::warn!("[update] failed: {e}");
        let _ = adapter
            .send_message(&target, &format!("❌ 更新失败：{e}"))
            .await;
    }
}

async fn update_once(
    adapter: &Arc<dyn ImAdapter>,
    target: &MessageTarget,
    force: bool,
) -> Result<(), String> {
    let _ = adapter.send_message(target, "🔄 正在检查 atim 更新…").await;

    let current = env!("CARGO_PKG_VERSION").to_string();
    let release = fetch_latest_release().await?;
    let latest = release.tag_name.trim_start_matches('v').to_string();

    if !force && !is_newer(&latest, &current) {
        let _ = adapter
            .send_message(target, &format!("✅ 已是最新版本：v{current}"))
            .await;
        return Ok(());
    }

    let triple = target_triple(std::env::consts::OS, std::env::consts::ARCH).ok_or_else(|| {
        format!(
            "不支持的平台：{} {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let archive_name = format!("atim-{triple}.tar.gz");
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == archive_name)
        .ok_or_else(|| format!("发布 v{latest} 中没有 {archive_name}"))?;

    let _ = adapter
        .send_message(
            target,
            &format!("⬇️ 正在下载 v{latest}（{}）…", human_size(asset.size)),
        )
        .await;

    let client = http_client()?;
    let bytes = download(&client, &asset.url).await?;
    let expected = expected_digest(&client, &release, asset, &archive_name).await?;
    verify_sha256(&bytes, &expected)?;

    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前可执行文件：{e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "无法确定可执行文件所在目录".to_string())?;
    let tmp = dir.join(format!(".atim-update-{}", std::process::id()));

    {
        let archive = bytes;
        let out = tmp.clone();
        tokio::task::spawn_blocking(move || extract_binary(&archive, &out))
            .await
            .map_err(|e| format!("解包任务失败：{e}"))??;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("设置可执行权限失败：{e}"))?;
    }

    replace_binary(&exe, &tmp)?;

    let _ = adapter
        .send_message(
            target,
            &format!("✅ 已更新到 v{latest}（原 v{current}），正在重启 atim…"),
        )
        .await;

    schedule_restart().await;
    Ok(())
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(concat!("atim/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| format!("HTTP 客户端创建失败：{e}"))
}

async fn fetch_latest_release() -> Result<Release, String> {
    let client = http_client()?;
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let response = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("请求 GitHub 失败：{e}"))?;
    if !response.status().is_success() {
        return Err(format!("GitHub 返回 HTTP {}", response.status()));
    }
    response
        .json::<Release>()
        .await
        .map_err(|e| format!("解析 GitHub 响应失败：{e}"))
}

async fn download(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("下载失败：{e}"))?;
    if !response.status().is_success() {
        return Err(format!("下载失败：HTTP {}", response.status()));
    }
    response
        .bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| format!("读取下载内容失败：{e}"))
}

/// Expected SHA-256 of the archive: the API `digest` when present, otherwise
/// the release's `.sha256` asset.
async fn expected_digest(
    client: &reqwest::Client,
    release: &Release,
    asset: &Asset,
    archive_name: &str,
) -> Result<String, String> {
    if let Some(digest) = asset.digest.as_deref()
        && let Some(hex) = digest.strip_prefix("sha256:")
    {
        return Ok(hex.to_string());
    }
    let name = format!("{archive_name}.sha256");
    let sha_asset = release
        .assets
        .iter()
        .find(|a| a.name == name)
        .ok_or_else(|| format!("发布中没有 {name}"))?;
    let text = String::from_utf8(download(client, &sha_asset.url).await?)
        .map_err(|e| format!("校验文件不是 UTF-8：{e}"))?;
    text.split_whitespace()
        .next()
        .map(str::to_string)
        .ok_or_else(|| "校验文件为空".to_string())
}

fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<(), String> {
    let actual = hex::encode(Sha256::digest(bytes));
    if actual.eq_ignore_ascii_case(expected_hex) {
        Ok(())
    } else {
        Err(format!(
            "SHA-256 校验失败（期望 {expected_hex}，实际 {actual}）"
        ))
    }
}

/// Pull the `atim` (or `atim.exe`) entry out of the release tarball.
fn extract_binary(archive: &[u8], out: &Path) -> Result<(), String> {
    let decoder = flate2::read::GzDecoder::new(archive);
    let mut tar = tar::Archive::new(decoder);
    let entries = tar.entries().map_err(|e| format!("读取压缩包失败：{e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("读取压缩包条目失败：{e}"))?;
        let path = entry
            .path()
            .map_err(|e| format!("压缩包条目路径无效：{e}"))?
            .to_path_buf();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if name == "atim" || name == "atim.exe" {
            let mut file =
                std::fs::File::create(out).map_err(|e| format!("创建临时文件失败：{e}"))?;
            std::io::copy(&mut entry, &mut file).map_err(|e| format!("写入临时文件失败：{e}"))?;
            return Ok(());
        }
    }
    Err("压缩包中没有 atim 可执行文件".to_string())
}

fn replace_binary(exe: &Path, new: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        // rename(2) is atomic on the same filesystem; the running process
        // keeps the old inode until it exits.
        std::fs::rename(new, exe).map_err(|e| format!("替换可执行文件失败：{e}"))
    }
    #[cfg(windows)]
    {
        // A running .exe cannot be overwritten, but it can be renamed aside.
        let old = exe.with_extension("old.exe");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(exe, &old).map_err(|e| format!("重命名当前可执行文件失败：{e}"))?;
        std::fs::rename(new, exe).map_err(|e| format!("替换可执行文件失败：{e}"))
    }
}

/// Restart the service after the binary replacement. Only possible when atim
/// runs under systemd; otherwise the user is expected to restart it.
async fn schedule_restart() {
    // Give the chat message a moment to flush before the process goes away.
    tokio::time::sleep(Duration::from_millis(800)).await;
    if std::env::var_os("INVOCATION_ID").is_none() && !Path::new("/run/systemd/system").exists() {
        tracing::info!("[update] not running under systemd; restart atim manually");
        return;
    }
    // Prefer the user unit used by the documented deployment, then fall back
    // to a system unit. Detached: the restart is what stops this process.
    let _ = tokio::process::Command::new("sh")
        .arg("-c")
        .arg("systemctl --user restart atim 2>/dev/null || systemctl restart atim")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => latest.trim_start_matches('v') != current.trim_start_matches('v'),
    }
}

fn target_triple(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

fn human_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version_comparison() {
        assert!(is_newer("0.15.0", "0.14.0"));
        assert!(is_newer("v0.14.1", "0.14.0"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.14.0", "0.14.0"));
        assert!(!is_newer("0.13.9", "0.14.0"));
    }

    #[test]
    fn test_target_triples() {
        assert_eq!(
            target_triple("linux", "x86_64"),
            Some("x86_64-unknown-linux-musl")
        );
        assert_eq!(
            target_triple("linux", "aarch64"),
            Some("aarch64-unknown-linux-musl")
        );
        assert_eq!(
            target_triple("windows", "x86_64"),
            Some("x86_64-pc-windows-msvc")
        );
        assert_eq!(target_triple("macos", "aarch64"), None);
    }

    #[test]
    fn test_sha256_verification() {
        let data = b"atim";
        let good = hex::encode(Sha256::digest(data));
        assert!(verify_sha256(data, &good).is_ok());
        assert!(verify_sha256(data, &good.to_uppercase()).is_ok());
        assert!(verify_sha256(data, "00").is_err());
    }

    #[test]
    fn test_extract_binary_from_tar_gz() {
        let mut tar_bytes = Vec::new();
        {
            let enc = flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
            let mut builder = tar::Builder::new(enc);

            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "LICENSE", &b"lic\n"[..])
                .unwrap();

            let mut header = tar::Header::new_gnu();
            header.set_size(6);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "atim", &b"binary"[..])
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }

        let dir = std::env::temp_dir().join(format!("atim-update-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("atim");
        extract_binary(&tar_bytes, &out).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"binary");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
