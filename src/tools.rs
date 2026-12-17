use crate::config::AppPaths;
use crate::error::{Invalid, Result, ThumedError};
use crate::runner::{CommandRunner, CommandSpec};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagedTool {
    Kubectl,
    Helm,
}

impl ManagedTool {
    pub fn binary_name(self) -> &'static str {
        match self {
            Self::Kubectl => "kubectl",
            Self::Helm => "helm",
        }
    }

    pub fn version_args(self) -> &'static [&'static str] {
        match self {
            Self::Kubectl => &["version", "--client"],
            Self::Helm => &["version", "--short"],
        }
    }

    fn version_source(self) -> (&'static str, &'static str) {
        match self {
            Self::Kubectl => ("https://dl.k8s.io/release/stable.txt", "1"),
            // Stay on Helm 3 for compatibility with the existing cluster/chart.
            Self::Helm => ("https://get.helm.sh/helm3-latest-version", "3"),
        }
    }

    fn download_url(self, version: &str, os: &str, arch: &str, executable: &str) -> String {
        match self {
            Self::Kubectl => format!(
                "https://dl.k8s.io/release/{}/bin/{}/{}/{}",
                version, os, arch, executable
            ),
            Self::Helm => format!(
                "https://get.helm.sh/helm-{}-{}-{}.tar.gz",
                version, os, arch
            ),
        }
    }

    fn checksum_suffix(self) -> &'static str {
        match self {
            Self::Kubectl => "sha256",
            Self::Helm => "sha256sum",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupStep {
    Check,
    FetchVersion,
    DownloadBinary,
    DownloadChecksum,
    VerifyChecksum,
    Extract,
    VerifyBinary,
    InstallBinary,
    Configure,
    Update,
}

/// Reuse working tools. Missing tools are installed per-user, never with sudo.
pub fn ensure(
    tool: ManagedTool,
    paths: &AppPaths,
    runner: &dyn CommandRunner,
    progress: &mut dyn FnMut(SetupStep) -> Result<()>,
) -> Result<String> {
    progress(SetupStep::Check)?;
    let run_version = || {
        let program = paths.resolve_tool(tool.binary_name());
        let spec = CommandSpec::new(&program).args(tool.version_args());
        runner.run_command(&spec).map(|version| (program, version))
    };

    let (program, version) = match run_version() {
        Ok(found) => found,
        Err(ThumedError::MissingTool(_)) => {
            install(tool, paths, runner, progress)?;
            run_version()?
        }
        Err(error) => return Err(error),
    };

    let location = if program.is_absolute() {
        program.display().to_string()
    } else {
        format!("PATH: {}", program.display())
    };
    Ok(format!("{}\n{}", first_line(&version), location))
}

/// First non-empty line, trimmed and truncated - good enough for version output.
fn first_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    line.chars().take(120).collect()
}

fn platform(os: &str, arch: &str) -> Result<(&'static str, &'static str)> {
    let os = match os {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "windows",
        _ => return Err(Invalid::UnsupportedPlatform.into()),
    };
    let arch = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return Err(Invalid::UnsupportedPlatform.into()),
    };
    Ok((os, arch))
}

fn release_version(text: &str, major: &str) -> Result<String> {
    let version = text.trim();
    let parts: Vec<_> = version.strip_prefix('v').unwrap_or("").split('.').collect();
    if parts.len() != 3
        || parts[0] != major
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|c| c.is_ascii_digit()))
    {
        return Err(Invalid::DownloadVerification.into());
    }
    Ok(version.to_string())
}

struct InstallDir(PathBuf);

impl Drop for InstallDir {
    fn drop(&mut self) {
        // Only the unique staging directory created by this installation.
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn install(
    tool: ManagedTool,
    paths: &AppPaths,
    runner: &dyn CommandRunner,
    progress: &mut dyn FnMut(SetupStep) -> Result<()>,
) -> Result<()> {
    let (os, arch) = platform(std::env::consts::OS, std::env::consts::ARCH)?;
    let destination = paths.managed_tool(tool.binary_name());
    let bin_dir = paths.bin_dir();
    fs::create_dir_all(&bin_dir)?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let stage = bin_dir.join(format!(
        ".install-{}-{}-{}",
        tool.binary_name(),
        std::process::id(),
        nonce
    ));
    fs::create_dir(&stage)?;
    let stage = InstallDir(stage);

    let (version_url, major) = tool.version_source();
    let metadata = stage.0.join("version");
    progress(SetupStep::FetchVersion)?;
    download(runner, version_url, &metadata)?;
    let version = release_version(&fs::read_to_string(metadata)?, major)?;
    let executable = format!("{}{}", tool.binary_name(), std::env::consts::EXE_SUFFIX);
    let url = tool.download_url(&version, os, arch, &executable);

    let payload = stage.0.join("download");
    let checksum = stage.0.join("checksum");
    progress(SetupStep::DownloadBinary)?;
    download(runner, &url, &payload)?;
    progress(SetupStep::DownloadChecksum)?;
    download(
        runner,
        &format!("{}.{}", url, tool.checksum_suffix()),
        &checksum,
    )?;
    progress(SetupStep::VerifyChecksum)?;
    verify_checksum(runner, &payload, &fs::read_to_string(checksum)?)?;

    let candidate = match tool {
        ManagedTool::Kubectl => {
            // Windows needs the .exe suffix even for a staged version check.
            let candidate = stage.0.join(&executable);
            fs::rename(payload, &candidate)?;
            candidate
        }
        ManagedTool::Helm => {
            let member = format!("{}-{}/{}", os, arch, executable);
            progress(SetupStep::Extract)?;
            // Extract only the expected executable, not an arbitrary archive tree.
            runner.run_command(
                &CommandSpec::new("tar")
                    .arg("-xzf")
                    .arg(&payload)
                    .arg("-C")
                    .arg(&stage.0)
                    .arg("--")
                    .arg(&member),
            )?;
            stage.0.join(member)
        }
    };
    publish(runner, &candidate, &destination, tool, progress)
}

fn download(runner: &dyn CommandRunner, url: &str, output: &Path) -> Result<()> {
    // curl and tar ship with current macOS/Windows and common Linux systems.
    // `--disable` must be first so a user's `.curlrc` cannot set `insecure`.
    // Never execute a downloaded installer script or disable TLS verification.
    runner.run_command(
        &CommandSpec::new("curl")
            .args([
                "--disable",
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--tlsv1.2",
                "--connect-timeout",
                "15",
                "--max-time",
                "120",
                "--output",
            ])
            .arg(output)
            .arg(url),
    )?;
    Ok(())
}

fn verify_checksum(runner: &dyn CommandRunner, path: &Path, expected: &str) -> Result<()> {
    let expected = expected.split_whitespace().next().unwrap_or("");
    if expected.len() != 64 || !expected.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(Invalid::DownloadVerification.into());
    }
    let spec = if cfg!(windows) {
        CommandSpec::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "(Get-FileHash -Algorithm SHA256 -LiteralPath $env:THUMED_HASH_FILE).Hash",
            ])
            .env("THUMED_HASH_FILE", path)
    } else if cfg!(target_os = "macos") {
        CommandSpec::new("shasum").args(["-a", "256"]).arg(path)
    } else {
        CommandSpec::new("sha256sum").arg(path)
    };
    let actual = runner.run_command(&spec)?;
    if !actual
        .split_whitespace()
        .next()
        .unwrap_or("")
        .eq_ignore_ascii_case(expected)
    {
        return Err(Invalid::DownloadVerification.into());
    }
    Ok(())
}

fn publish(
    runner: &dyn CommandRunner,
    candidate: &Path,
    destination: &Path,
    tool: ManagedTool,
    progress: &mut dyn FnMut(SetupStep) -> Result<()>,
) -> Result<()> {
    if !fs::symlink_metadata(candidate)?.file_type().is_file() {
        return Err(Invalid::DownloadVerification.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(candidate, fs::Permissions::from_mode(0o755))?;
    }
    progress(SetupStep::VerifyBinary)?;
    runner.run_command(&CommandSpec::new(candidate).args(tool.version_args()))?;
    progress(SetupStep::InstallBinary)?;
    // Atomically link into place without replacing an existing file or dangling
    // symlink (including one installed concurrently). `InstallDir` cleans up the
    // staging link on Drop.
    fs::hard_link(candidate, destination)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{fake::FakeRunner, SystemRunner};

    #[test]
    fn platforms_and_version_metadata_are_validated() {
        for (os, expected) in [
            ("macos", "darwin"),
            ("linux", "linux"),
            ("windows", "windows"),
        ] {
            assert_eq!(platform(os, "x86_64").unwrap(), (expected, "amd64"));
            assert_eq!(platform(os, "aarch64").unwrap(), (expected, "arm64"));
        }
        assert!(platform("linux", "unknown").is_err());
        assert!(platform("unknown", "x86_64").is_err());
        assert_eq!(release_version("v3.22.0\n", "3").unwrap(), "v3.22.0");
        for invalid in ["", "v3/../../file", "v4.0.0", "v3.1", "v3.1.2;exit"] {
            assert!(release_version(invalid, "3").is_err());
        }
    }

    #[test]
    fn first_line_skips_blanks() {
        assert_eq!(first_line("\n  v1.2.3 \nrest"), "v1.2.3");
        assert_eq!(first_line(""), "");
    }

    #[test]
    fn checksum_failure_does_not_publish_a_binary() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("thumed-checksum-{}", nonce));
        fs::create_dir(&dir).unwrap();
        let _stage = InstallDir(dir.clone());
        let payload = dir.join("download");
        fs::write(&payload, b"abc").unwrap();
        verify_checksum(
            &SystemRunner,
            &payload,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  download",
        )
        .unwrap();
        assert!(verify_checksum(&SystemRunner, &payload, &"0".repeat(64)).is_err());
        assert!(verify_checksum(&SystemRunner, &payload, "not-a-checksum").is_err());
        assert!(!dir.join("kubectl").exists());
    }

    #[test]
    fn ensure_reuses_available_tool_and_reports_location() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("thumed-tools-ensure-{}", nonce));
        let paths = AppPaths::new(dir.clone(), dir.join("kubeconfig"));

        let runner = FakeRunner::new(|_| Ok("Client Version: v1.31.0\nKustomize: v5\n".into()));
        let mut steps = Vec::new();
        let info = ensure(ManagedTool::Kubectl, &paths, &runner, &mut |step| {
            steps.push(step);
            Ok(())
        })
        .unwrap();
        assert_eq!(steps, vec![SetupStep::Check]);
        assert_eq!(info, "Client Version: v1.31.0\nPATH: kubectl");

        // When a managed binary exists in bin/, ensure reports its absolute path.
        let managed = paths.managed_tool("helm");
        fs::create_dir_all(managed.parent().unwrap()).unwrap();
        fs::write(&managed, b"stub").unwrap();
        let helm_runner = FakeRunner::new(|_| Ok("v3.16.0+g123\n".into()));
        let helm_info = ensure(ManagedTool::Helm, &paths, &helm_runner, &mut |_| Ok(())).unwrap();
        assert_eq!(helm_info, format!("v3.16.0+g123\n{}", managed.display()));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn publish_refuses_to_overwrite_concurrently_created_destination() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("thumed-publish-race-{}", nonce));
        fs::create_dir(&dir).unwrap();
        let _guard = InstallDir(dir.clone());
        let candidate = dir.join("staged-kubectl");
        let destination = dir.join("kubectl");
        fs::write(&candidate, b"new-binary").unwrap();

        let runner = FakeRunner::new(|_| Ok("Client Version: v1.31.0\n".into()));
        let destination_for_cb = destination.clone();
        let err = publish(
            &runner,
            &candidate,
            &destination,
            ManagedTool::Kubectl,
            &mut |step| {
                if step == SetupStep::InstallBinary {
                    // Simulate another process creating the destination right before publish.
                    fs::write(&destination_for_cb, b"existing-binary")?;
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ThumedError::Io(ref io_err) if io_err.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read(&destination).unwrap(), b"existing-binary");
    }
}
