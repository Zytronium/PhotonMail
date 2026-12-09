use std::{
    error::Error,
    fs,
    future::Future,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::Deserialize;
use sha2::{Digest, Sha256};

const RELEASES_URL: &str = "https://api.github.com/repos/Zytronium/PhotonMail/releases/latest";
const MAX_UPDATE_SIZE: u64 = 512 * 1024 * 1024;

type UpdaterResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Clone, Debug)]
pub struct Update {
    pub version: String,
    pub release_url: String,
    asset_name: String,
    asset_url: String,
    checksums_url: String,
    format: PackageFormat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PackageFormat {
    #[cfg(any(target_os = "windows", test))]
    WindowsExe,
    #[cfg(any(target_os = "windows", test))]
    WindowsMsi,
    #[cfg(any(target_os = "macos", test))]
    MacDmg,
    #[cfg(any(target_os = "linux", test))]
    LinuxAppImage,
    #[cfg(any(target_os = "linux", test))]
    LinuxFlatpak,
    #[cfg(any(target_os = "linux", test))]
    LinuxDeb,
    #[cfg(any(target_os = "linux", test))]
    LinuxRpm,
}

impl PackageFormat {
    fn asset_suffix(self) -> &'static str {
        match self {
            #[cfg(any(target_os = "windows", test))]
            Self::WindowsExe => "windows-x86_64.exe",
            #[cfg(any(target_os = "windows", test))]
            Self::WindowsMsi => "windows-x86_64.msi",
            #[cfg(any(target_os = "macos", test))]
            Self::MacDmg => "macos-universal.dmg",
            #[cfg(any(target_os = "linux", test))]
            Self::LinuxAppImage => "linux-x86_64.AppImage",
            #[cfg(any(target_os = "linux", test))]
            Self::LinuxFlatpak => "linux-x86_64.flatpak",
            #[cfg(any(target_os = "linux", test))]
            Self::LinuxDeb => "linux-x86_64.deb",
            #[cfg(any(target_os = "linux", test))]
            Self::LinuxRpm => "linux-x86_64.rpm",
        }
    }
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

pub async fn check_for_update() -> UpdaterResult<Option<Update>> {
    let Some(format) = current_package_format() else {
        return Ok(None);
    };

    let client = reqwest::Client::builder()
        .user_agent(concat!("PhotonMail/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let response = client.get(RELEASES_URL).send().await?.error_for_status()?;
    let release = serde_json::from_slice::<GithubRelease>(&response.bytes().await?)?;

    if !is_newer_version(&release.tag_name, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }

    let asset_name = format!("PhotonMail-{}-{}", release.tag_name, format.asset_suffix());
    let asset_url = release
        .assets
        .iter()
        .find(|asset| asset.name == asset_name)
        .map(|asset| asset.browser_download_url.clone());
    let checksums_url = release
        .assets
        .iter()
        .find(|asset| asset.name == "SHA256SUMS.txt")
        .map(|asset| asset.browser_download_url.clone());

    match (asset_url, checksums_url) {
        (Some(asset_url), Some(checksums_url)) => Ok(Some(Update {
            version: release.tag_name,
            release_url: release.html_url,
            asset_name,
            asset_url,
            checksums_url,
            format,
        })),
        _ => Ok(None),
    }
}

pub fn check_for_update_in_background() -> async_channel::Receiver<Result<Option<Update>, String>> {
    run_update_task(check_for_update)
}

pub fn download_and_install_in_background(
    update: Update,
) -> async_channel::Receiver<Result<(), String>> {
    run_update_task(move || download_and_install(update))
}

fn run_update_task<T, F, Fut>(task: F) -> async_channel::Receiver<Result<T, String>>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = UpdaterResult<T>> + Send + 'static,
{
    let (sender, receiver) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let result = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime.block_on(task()).map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        let _ = sender.send_blocking(result);
    });
    receiver
}

async fn download_and_install(update: Update) -> UpdaterResult<()> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("PhotonMail/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(300))
        .build()?;
    let checksums = client
        .get(&update.checksums_url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let expected_hash = checksum_for(&checksums, &update.asset_name)
        .ok_or("The release did not include a checksum for this installer")?;

    let response = client
        .get(&update.asset_url)
        .send()
        .await?
        .error_for_status()?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_UPDATE_SIZE)
    {
        return Err("The update is larger than the allowed download size".into());
    }
    let bytes = response.bytes().await?;
    if bytes.len() as u64 > MAX_UPDATE_SIZE {
        return Err("The update is larger than the allowed download size".into());
    }
    let actual_hash = format!("{:x}", Sha256::digest(&bytes));
    if actual_hash != expected_hash {
        return Err("The downloaded update failed its SHA-256 checksum".into());
    }

    let download_dir = update_directory(update.format)?;
    let asset_path = download_dir.join(&update.asset_name);
    fs::write(&asset_path, &bytes)?;
    launch_installer(update.format, &asset_path, &download_dir)
}

fn checksum_for(checksums: &str, filename: &str) -> Option<String> {
    checksums.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let hash = fields.next()?;
        let name = fields.next()?.trim_start_matches('*');
        (name == filename && hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

fn is_newer_version(candidate: &str, current: &str) -> bool {
    fn components(version: &str) -> Option<[u64; 3]> {
        let version = version.strip_prefix('v').unwrap_or(version);
        let mut parts = version.split('.');
        let result = [
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        ];
        parts.next().is_none().then_some(result)
    }

    match (components(candidate), components(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        _ => false,
    }
}

fn current_package_format() -> Option<PackageFormat> {
    #[cfg(target_os = "windows")]
    {
        let path = std::env::current_exe().ok()?;
        let path = path.to_string_lossy().to_ascii_lowercase();
        return Some(if path.contains("\\program files\\") {
            PackageFormat::WindowsMsi
        } else {
            PackageFormat::WindowsExe
        });
    }

    #[cfg(target_os = "macos")]
    {
        return app_bundle_path(&std::env::current_exe().ok()?).map(|_| PackageFormat::MacDmg);
    }

    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("APPIMAGE").is_some() {
            return Some(PackageFormat::LinuxAppImage);
        }
        if std::env::var_os("FLATPAK_ID").is_some() {
            return Some(PackageFormat::LinuxFlatpak);
        }
        let executable = std::env::current_exe().ok()?;
        if package_owns_file("dpkg-query", &executable, &["-S"]) {
            return Some(PackageFormat::LinuxDeb);
        }
        if package_owns_file("rpm", &executable, &["-qf"]) {
            return Some(PackageFormat::LinuxRpm);
        }
        return None;
    }

    #[allow(unreachable_code)]
    None
}

#[cfg(target_os = "linux")]
fn package_owns_file(command: &str, path: &Path, args: &[&str]) -> bool {
    Command::new(command)
        .args(args)
        .arg(path)
        .output()
        .is_ok_and(|output| output.status.success())
}

#[cfg(target_os = "macos")]
fn app_bundle_path(executable: &Path) -> Option<PathBuf> {
    executable
        .ancestors()
        .find(|path| path.extension().is_some_and(|extension| extension == "app"))
        .map(Path::to_path_buf)
}

fn update_directory(format: PackageFormat) -> UpdaterResult<PathBuf> {
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    #[cfg(target_os = "linux")]
    let base_directory = match format {
        PackageFormat::LinuxFlatpak => dirs::cache_dir()
            .ok_or("Could not locate the Flatpak app's cache directory")?
            .join("PhotonMail/updates"),
        _ => std::env::temp_dir(),
    };
    #[cfg(not(target_os = "linux"))]
    let base_directory = {
        let _ = format;
        std::env::temp_dir()
    };
    let path = base_directory.join(format!(
        "photon-mail-update-{}-{timestamp}",
        std::process::id()
    ));
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn launch_installer(
    format: PackageFormat,
    asset_path: &Path,
    download_dir: &Path,
) -> UpdaterResult<()> {
    match format {
        #[cfg(target_os = "windows")]
        PackageFormat::WindowsMsi => {
            Command::new("msiexec.exe")
                .arg("/i")
                .arg(asset_path)
                .args(["/passive", "/norestart"])
                .spawn()?;
            std::process::exit(0);
        }
        #[cfg(target_os = "windows")]
        PackageFormat::WindowsExe => {
            install_portable_windows(asset_path, download_dir)?;
            std::process::exit(0);
        }
        #[cfg(target_os = "macos")]
        PackageFormat::MacDmg => {
            install_macos_dmg(asset_path, download_dir)?;
            std::process::exit(0);
        }
        #[cfg(target_os = "linux")]
        PackageFormat::LinuxAppImage => {
            install_appimage(asset_path, download_dir)?;
            std::process::exit(0);
        }
        #[cfg(target_os = "linux")]
        PackageFormat::LinuxFlatpak => {
            Command::new("flatpak-spawn")
                .args([
                    "--host",
                    "flatpak",
                    "install",
                    "--user",
                    "--or-update",
                    "--noninteractive",
                ])
                .arg(asset_path)
                .spawn()?;
            std::process::exit(0);
        }
        #[cfg(target_os = "linux")]
        PackageFormat::LinuxDeb => {
            Command::new("pkexec")
                .args(["dpkg", "-i"])
                .arg(asset_path)
                .spawn()?;
            std::process::exit(0);
        }
        #[cfg(target_os = "linux")]
        PackageFormat::LinuxRpm => {
            Command::new("pkexec")
                .args(["rpm", "-Uvh"])
                .arg(asset_path)
                .spawn()?;
            std::process::exit(0);
        }
        #[cfg(test)]
        _ => Err("This update package cannot be installed on this operating system".into()),
    }
}

#[cfg(target_os = "windows")]
fn install_portable_windows(asset_path: &Path, download_dir: &Path) -> UpdaterResult<()> {
    let target = std::env::current_exe()?;
    let helper = download_dir.join("install-update.ps1");
    fs::write(
        &helper,
        r#"param([int]$ProcessId, [string]$Download, [string]$Target, [string]$Helper)
while (Get-Process -Id $ProcessId -ErrorAction SilentlyContinue) { Start-Sleep -Milliseconds 500 }
$staged = "$Target.update"
Copy-Item -LiteralPath $Download -Destination $staged -Force
Move-Item -LiteralPath $staged -Destination $Target -Force
Start-Process -FilePath $Target
Remove-Item -LiteralPath $Download, $Helper -Force -ErrorAction SilentlyContinue
"#,
    )?;
    Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&helper)
        .arg(std::process::id().to_string())
        .arg(asset_path)
        .arg(target)
        .arg(&helper)
        .spawn()?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn install_macos_dmg(asset_path: &Path, download_dir: &Path) -> UpdaterResult<()> {
    let executable = std::env::current_exe()?;
    let destination =
        app_bundle_path(&executable).ok_or("Could not locate the installed app bundle")?;
    let mount = download_dir.join("mount");
    fs::create_dir(&mount)?;
    let helper = download_dir.join("install-update.sh");
    fs::write(
        &helper,
        r#"#!/bin/sh
set -eu
pid="$1"; dmg="$2"; target="$3"; mount="$4"
while kill -0 "$pid" 2>/dev/null; do sleep 1; done
/usr/bin/hdiutil attach "$dmg" -nobrowse -readonly -mountpoint "$mount" >/dev/null
source=$(find "$mount" -maxdepth 3 -name 'Photon Mail.app' -print -quit)
[ -n "$source" ] || exit 1
staged="$target.update"; backup="$target.backup"
/usr/bin/ditto "$source" "$staged"
mv "$target" "$backup"
if mv "$staged" "$target"; then rm -rf "$backup"; else mv "$backup" "$target"; exit 1; fi
/usr/bin/hdiutil detach "$mount" -quiet || true
open "$target"
"#,
    )?;
    let apple_script = download_dir.join("install-update.applescript");
    fs::write(
        &apple_script,
        r#"on run argv
set helperPath to quoted form of item 1 of argv
set processId to item 2 of argv
set imagePath to quoted form of item 3 of argv
set targetPath to quoted form of item 4 of argv
set mountPath to quoted form of item 5 of argv
do shell script "/bin/sh " & helperPath & " " & processId & " " & imagePath & " " & targetPath & " " & mountPath with administrator privileges
end run
"#,
    )?;
    Command::new("osascript")
        .arg(&apple_script)
        .arg(&helper)
        .arg(std::process::id().to_string())
        .arg(asset_path)
        .arg(destination)
        .arg(mount)
        .spawn()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn install_appimage(asset_path: &Path, _download_dir: &Path) -> UpdaterResult<()> {
    let target = std::env::var_os("APPIMAGE").ok_or("Could not find the running AppImage")?;
    let mut helper = Command::new("sh");
    helper
        .arg("-c")
        .arg(
            "pid=\"$1\"; download=\"$2\"; target=\"$3\"; \
             while kill -0 \"$pid\" 2>/dev/null; do sleep 1; done; \
             staged=\"$target.update\"; cp \"$download\" \"$staged\"; \
             chmod --reference=\"$target\" \"$staged\"; mv \"$staged\" \"$target\"; \
             rm -f \"$download\"; exec \"$target\"",
        )
        .arg("photon-mail-updater")
        .arg(std::process::id().to_string())
        .arg(asset_path)
        .arg(target)
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{PackageFormat, checksum_for, is_newer_version, run_update_task};

    #[test]
    fn release_comparison_only_accepts_newer_semantic_versions() {
        assert!(is_newer_version("v0.2.0", "0.1.9"));
        assert!(!is_newer_version("v0.1.0", "0.1.0"));
        assert!(!is_newer_version("v0.1.0", "0.2.0"));
        assert!(!is_newer_version("nightly", "0.1.0"));
        assert!(!is_newer_version("v0.2.0+build", "0.1.0"));
    }

    #[test]
    fn checksum_lookup_requires_the_exact_asset_name() {
        let checksums = format!("{}  PhotonMail-v1-linux-x86_64.AppImage\n", "a".repeat(64));
        assert_eq!(
            checksum_for(&checksums, "PhotonMail-v1-linux-x86_64.AppImage"),
            Some("a".repeat(64))
        );
        assert_eq!(checksum_for(&checksums, "other.AppImage"), None);
    }

    #[test]
    fn release_assets_use_platform_specific_extensions() {
        assert_eq!(
            PackageFormat::WindowsExe.asset_suffix(),
            "windows-x86_64.exe"
        );
        assert_eq!(
            PackageFormat::WindowsMsi.asset_suffix(),
            "windows-x86_64.msi"
        );
        assert_eq!(PackageFormat::MacDmg.asset_suffix(), "macos-universal.dmg");
        assert_eq!(
            PackageFormat::LinuxAppImage.asset_suffix(),
            "linux-x86_64.AppImage"
        );
        assert_eq!(PackageFormat::LinuxDeb.asset_suffix(), "linux-x86_64.deb");
        assert_eq!(
            PackageFormat::LinuxFlatpak.asset_suffix(),
            "linux-x86_64.flatpak"
        );
        assert_eq!(PackageFormat::LinuxRpm.asset_suffix(), "linux-x86_64.rpm");
    }

    #[test]
    fn update_worker_provides_a_tokio_runtime() {
        let result = run_update_task(|| async { Ok(42) })
            .recv_blocking()
            .expect("update worker should send a result");

        assert_eq!(result.expect("Tokio runtime should run the task"), 42);
    }
}
