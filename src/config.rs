use crate::error::{Result, ThumedError};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

pub const APP_DIR: &str = "thumed_helper";
pub const APP_NAME: &str = "THU-Med Cluster Helper";
pub const LECTURE_PASSWORD: &str = "Test1234";

pub const DEFAULT_CPU_CORES: u8 = 8;
pub const DEFAULT_MEMORY_GB: u8 = 50;
pub const MAX_POD_NAME_LEN: usize = 32;
pub const POD_READY_TIMEOUT_SECS: u64 = 120;

pub const HELM_REPO_URL: &str = "http://166.111.153.65:7001";
pub const HELM_REPO_NAME: &str = "med-helm";
pub const HELM_CHART: &str = "med-helm/med";

pub const FORWARD_PORT: u16 = 8787;

pub const INIT_MARKER_FILE: &str = "initialized";
pub const INIT_MARKER_VERSION: &[u8] = b"2\n";
pub const CREDENTIALS_FILE: &str = "lecture-user.config";

/// Resolved filesystem locations for application state, managed tools, and kubeconfig.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPaths {
    config_dir: PathBuf,
    kubeconfig: PathBuf,
}

impl AppPaths {
    pub fn discover() -> Result<Self> {
        let home = dirs::home_dir().ok_or_else(|| {
            ThumedError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "could not determine home directory",
            ))
        })?;
        let base_config = dirs::config_local_dir().unwrap_or_else(|| home.clone());
        let config_dir = base_config.join(APP_DIR);
        let kubeconfig = kubeconfig_path_from(std::env::var_os("KUBECONFIG").as_deref(), &home);
        Ok(Self {
            config_dir,
            kubeconfig,
        })
    }

    #[cfg(test)]
    pub fn new(config_dir: PathBuf, kubeconfig: PathBuf) -> Self {
        Self {
            config_dir,
            kubeconfig,
        }
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn bin_dir(&self) -> PathBuf {
        self.config_dir.join("bin")
    }

    pub fn managed_tool(&self, binary: &str) -> PathBuf {
        self.bin_dir()
            .join(format!("{}{}", binary, std::env::consts::EXE_SUFFIX))
    }

    /// Prefer app-installed tools in `bin/`; otherwise fall back to PATH lookup.
    pub fn resolve_tool(&self, binary: &str) -> PathBuf {
        let installed = self.managed_tool(binary);
        if installed.is_file() {
            installed
        } else {
            PathBuf::from(binary)
        }
    }

    pub fn credentials_file(&self) -> PathBuf {
        self.config_dir.join(CREDENTIALS_FILE)
    }

    pub fn init_marker(&self) -> PathBuf {
        self.config_dir.join(INIT_MARKER_FILE)
    }

    pub fn kubeconfig(&self) -> &Path {
        &self.kubeconfig
    }
}

/// kubectl performs the actual config merging; this path is used for prompts
/// and existence checks.
pub fn kubeconfig_path_from(value: Option<&OsStr>, home: &Path) -> PathBuf {
    if let Some(value) = value {
        let paths: Vec<_> = std::env::split_paths(value)
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        if let Some(path) = paths
            .iter()
            .find(|path| path.is_file())
            .or_else(|| paths.first())
        {
            return path.clone();
        }
    }
    home.join(".kube").join("config")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("thumed_config_test_{}_{}", name, nanos))
    }

    #[test]
    fn kubeconfig_path_respects_home_and_platform_path_lists() {
        let dir = unique_temp_dir("kubeconfig");
        let default = dir.join(".kube").join("config");
        assert_eq!(kubeconfig_path_from(None, &dir), default);

        std::fs::create_dir_all(&dir).unwrap();
        let custom = dir.join("custom.config");
        std::fs::write(&custom, "fixture").unwrap();
        let paths = std::env::join_paths([dir.join("missing"), custom.clone()]).unwrap();
        assert_eq!(kubeconfig_path_from(Some(&paths), &dir), custom);

        let missing_only = std::env::join_paths([dir.join("first"), dir.join("second")]).unwrap();
        assert_eq!(
            kubeconfig_path_from(Some(&missing_only), &dir),
            dir.join("first")
        );

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resolve_tool_prefers_managed_binary_when_present() {
        let dir = unique_temp_dir("resolve");
        let paths = AppPaths::new(dir.clone(), dir.join("kubeconfig"));
        assert_eq!(paths.resolve_tool("kubectl"), PathBuf::from("kubectl"));

        let managed = paths.managed_tool("kubectl");
        std::fs::create_dir_all(managed.parent().unwrap()).unwrap();
        std::fs::write(&managed, b"stub").unwrap();
        assert_eq!(paths.resolve_tool("kubectl"), managed);

        std::fs::remove_dir_all(dir).unwrap();
    }
}
