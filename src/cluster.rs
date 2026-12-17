use crate::config::{self, AppPaths};
use crate::credentials::UserInfo;
use crate::error::{Invalid, Result, ThumedError};
use crate::runner::{CommandRunner, CommandSpec, PortForward};
use std::ffi::OsString;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodInfo {
    pub name: String,
    pub ready: String,
    pub status: String,
    pub age: String,
}

impl PodInfo {
    #[cfg(test)]
    pub fn from_name(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ready: String::new(),
            status: String::new(),
            age: String::new(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PodConfig {
    container_name: String,
    cpu: Option<u8>,
    memory: Option<u8>,
}

impl PodConfig {
    pub fn from_values(container_name: &str, cpu: &str, memory: &str) -> Result<Self> {
        let container_name = container_name.trim();
        let starts_with_letter = container_name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase());
        if !starts_with_letter
            || container_name.len() > config::MAX_POD_NAME_LEN
            || !container_name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        {
            return Err(Invalid::PodName.into());
        }
        Ok(Self {
            container_name: container_name.to_string(),
            cpu: parse_limit(cpu, Invalid::CpuValue)?,
            memory: parse_limit(memory, Invalid::MemoryValue)?,
        })
    }

    pub fn release_name(&self) -> &str {
        &self.container_name
    }

    pub fn render_values_yaml(&self, user_info: &UserInfo) -> String {
        let cpu = self.cpu.unwrap_or(config::DEFAULT_CPU_CORES);
        let memory = self.memory.unwrap_or(config::DEFAULT_MEMORY_GB);
        let username = yaml_scalar(&user_info.user);
        let password = yaml_scalar(&user_info.password);

        format!(
            r#"replicaCount: 1
mode: deployment

image:
  repository: base.med.thu/public/r-4.6
  pullPolicy: Always
  tag: "v1"

containerName: "{container_name}"

service:
  type: ClusterIP
  port: 8787

resources:
  cpu: "{cpu}"
  memory: "{memory}"

imageCredentials:
  registry: base.med.thu
  username: {username}
  password: {password}

loadDataPath:
  public:
    - "input"
    - "lessonPublic"
  personal:
    - {username}

type: centos

nfs: "Aries"

transfer: false
"#,
            container_name = self.container_name,
            cpu = cpu,
            memory = memory,
            username = username,
            password = password,
        )
    }
}

pub struct ClusterClient<'a> {
    paths: &'a AppPaths,
    runner: &'a dyn CommandRunner,
}

impl<'a> ClusterClient<'a> {
    pub fn new(paths: &'a AppPaths, runner: &'a dyn CommandRunner) -> Self {
        Self { paths, runner }
    }

    fn kubectl(&self) -> OsString {
        self.paths.resolve_tool("kubectl").into_os_string()
    }

    fn helm(&self) -> OsString {
        self.paths.resolve_tool("helm").into_os_string()
    }

    pub fn list_pods(&self) -> Result<Vec<PodInfo>> {
        let spec = CommandSpec::new(self.kubectl()).args(["get", "pods", "--no-headers"]);
        let stdout = self.runner.run_command(&spec)?;
        Ok(parse_pod_list(&stdout))
    }

    pub fn list_pods_with_timeout(&self, timeout_secs: u64) -> Result<Vec<PodInfo>> {
        let timeout = format!("--request-timeout={}s", timeout_secs);
        let spec = CommandSpec::new(self.kubectl()).args(["get", "pods", &timeout, "--no-headers"]);
        let stdout = self.runner.run_command(&spec)?;
        Ok(parse_pod_list(&stdout))
    }

    pub fn install_pod(&self, pod_config: &PodConfig) -> Result<()> {
        let user_info = UserInfo::load(self.paths, self.runner)?;
        let yaml_content = pod_config.render_values_yaml(&user_info);
        let spec = CommandSpec::new(self.helm())
            .args([
                "install",
                pod_config.release_name(),
                config::HELM_CHART,
                "-f",
                "-",
            ])
            .stdin(yaml_content.into_bytes());
        self.runner
            .run_command(&spec)
            .map_err(|error| match error {
                ThumedError::CommandFailed { stderr, .. } => ThumedError::CommandFailed {
                    cmd: "helm install".to_string(),
                    stderr,
                },
                other => other,
            })?;
        Ok(())
    }

    /// Wait for chart deployment readiness. Chart pods lack Helm release labels,
    /// so Kubernetes deployment rollout is the reliable release-scoped check.
    pub fn wait_for_pod_running(&self, release: &str) -> Result<Vec<PodInfo>> {
        let deployment = format!("deployment/{}-med", release);
        let timeout = format!("--timeout={}s", config::POD_READY_TIMEOUT_SECS);
        let rollout =
            CommandSpec::new(self.kubectl()).args(["rollout", "status", &deployment, &timeout]);
        if let Err(error) = self.runner.run_command(&rollout) {
            return Err(self.enrich_rollout_error(error, release));
        }
        let pods = self.list_pods()?;
        Ok(release_pods(&pods, release))
    }

    fn enrich_rollout_error(&self, error: ThumedError, release: &str) -> ThumedError {
        let ThumedError::CommandFailed { cmd, mut stderr } = error else {
            return error;
        };
        if let Ok(all_pods) = self.list_pods_with_timeout(5) {
            let pods = release_pods(&all_pods, release);
            if !pods.is_empty() {
                let summary = pods
                    .iter()
                    .map(|pod| format!("{} ({}, {})", pod.name, pod.status, pod.ready))
                    .collect::<Vec<_>>()
                    .join("\n");
                if !stderr.trim().is_empty() {
                    stderr.push('\n');
                }
                stderr.push_str(&summary);
            }
        }
        ThumedError::CommandFailed { cmd, stderr }
    }

    /// Start `kubectl port-forward` in the background; the caller owns the
    /// handle and stops it (and `Drop` cleans up as a safety net).
    pub fn start_forward(&self, pod_name: &str, known_pods: &[PodInfo]) -> Result<PortForward> {
        ensure_known_pod(known_pods, pod_name)?;
        self.runner
            .spawn_port_forward(&self.kubectl(), pod_name, config::FORWARD_PORT)
    }

    /// Interactive shell; the TUI must leave the alternate screen first.
    pub fn login_pod(&self, pod_name: &str, known_pods: &[PodInfo]) -> Result<()> {
        ensure_known_pod(known_pods, pod_name)?;
        let args: Vec<OsString> = ["exec", "-it", pod_name, "--", "sh", "/cmd.sh"]
            .into_iter()
            .map(OsString::from)
            .collect();
        self.runner
            .run_interactive(&self.kubectl(), &args)
            .map_err(|error| match error {
                ThumedError::CommandFailed { stderr, .. } => ThumedError::CommandFailed {
                    cmd: "kubectl exec".to_string(),
                    stderr,
                },
                other => other,
            })
    }

    pub fn release_for_pod(&self, pod_name: &str, known_pods: &[PodInfo]) -> Result<String> {
        ensure_known_pod(known_pods, pod_name)?;
        let release = release_name_from_pod(pod_name)?;
        self.runner
            .run_command(&CommandSpec::new(self.helm()).args(["status", release]))?;
        Ok(release.to_string())
    }

    pub fn uninstall_release(
        &self,
        pod_name: &str,
        release: &str,
        known_pods: &[PodInfo],
    ) -> Result<()> {
        if self.release_for_pod(pod_name, known_pods)? != release {
            return Err(Invalid::ReleaseChanged.into());
        }
        self.runner
            .run_command(&CommandSpec::new(self.helm()).args([
                "uninstall",
                release,
                "--cascade",
                "foreground",
                "--wait",
                "--timeout",
                "5m",
            ]))?;
        Ok(())
    }
}

fn ensure_known_pod(known_pods: &[PodInfo], pod_name: &str) -> Result<()> {
    if known_pods.iter().any(|pod| pod.name == pod_name) {
        Ok(())
    } else {
        Err(ThumedError::PodNotFound(pod_name.to_string()))
    }
}

pub fn parse_pod_list(output: &str) -> Vec<PodInfo> {
    output
        .lines()
        .filter_map(|line| {
            let cols: Vec<_> = line.split_whitespace().collect();
            let name = *cols.first()?;
            let ready = cols.get(1).copied().unwrap_or_default().to_string();
            let status = cols.get(2).copied().unwrap_or_default().to_string();
            let age = parse_age_column(&cols).unwrap_or_default().to_string();
            Some(PodInfo {
                name: name.to_string(),
                ready,
                status,
                age,
            })
        })
        .collect()
}

/// Extract AGE from `kubectl get pods --no-headers` columns:
/// `NAME READY STATUS RESTARTS [(N ago)] AGE`.
fn parse_age_column<'a>(cols: &[&'a str]) -> Option<&'a str> {
    if cols.len() < 5 {
        return None;
    }
    let after_restarts = if cols[4].starts_with('(') {
        let close = cols[4..].iter().position(|tok| tok.ends_with(')'))?;
        4 + close + 1
    } else {
        4
    };
    cols.get(after_restarts).copied()
}

fn release_pods(pods: &[PodInfo], release: &str) -> Vec<PodInfo> {
    pods.iter()
        .filter(|pod| {
            pod.name
                .rsplit_once("-med-")
                .is_some_and(|(derived, _)| derived == release)
        })
        .cloned()
        .collect()
}

fn release_name_from_pod(pod_name: &str) -> Result<&str> {
    pod_name
        .rsplit_once("-med-")
        .or_else(|| pod_name.split_once('-'))
        .map(|(release, _)| release)
        .filter(|release| !release.is_empty())
        .ok_or(Invalid::NoReleaseName.into())
}

fn yaml_scalar(value: &str) -> String {
    let mut escaped = String::new();
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c if c.is_control() => escaped.push_str(&format!("\\u{:04x}", c as u32)),
            c => escaped.push(c),
        }
    }
    format!("\"{}\"", escaped)
}

fn parse_limit(value: &str, kind: Invalid) -> Result<Option<u8>> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    match value.parse::<u8>() {
        Ok(0) | Err(_) => Err(kind.into()),
        Ok(parsed) => Ok(Some(parsed)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::fake::FakeRunner;

    fn test_paths() -> AppPaths {
        let dir = std::env::temp_dir().join("thumed_cluster_test_unused");
        AppPaths::new(dir.clone(), dir.join("kubeconfig"))
    }

    #[test]
    fn pod_config_validates_input() {
        assert!(PodConfig::from_values("pod01", "", "").is_ok());
        assert!(PodConfig::from_values(&"a".repeat(config::MAX_POD_NAME_LEN), "", "").is_ok());
        for invalid in [
            "",
            "Pod01",
            "1pod",
            "pod-1",
            &"a".repeat(config::MAX_POD_NAME_LEN + 1),
        ] {
            assert!(
                matches!(
                    PodConfig::from_values(invalid, "2", "4").unwrap_err(),
                    ThumedError::Invalid(Invalid::PodName)
                ),
                "expected invalid pod name for {:?}",
                invalid
            );
        }
        assert!(matches!(
            PodConfig::from_values("pod01", "0", "4").unwrap_err(),
            ThumedError::Invalid(Invalid::CpuValue)
        ));
        assert!(matches!(
            PodConfig::from_values("pod01", "2", "nope").unwrap_err(),
            ThumedError::Invalid(Invalid::MemoryValue)
        ));
    }

    #[test]
    fn render_values_yaml_uses_resource_defaults_and_escapes_credentials() {
        let mut user = UserInfo::from_username("alice").unwrap();
        user.password = "p\"w\\{username}".into();
        let yaml = PodConfig::from_values("pod01", "", "")
            .unwrap()
            .render_values_yaml(&user);

        assert!(yaml.contains("containerName: \"pod01\""));
        assert!(yaml.contains(&format!(
            "resources:\n  cpu: \"{}\"\n  memory: \"{}\"",
            config::DEFAULT_CPU_CORES,
            config::DEFAULT_MEMORY_GB
        )));
        assert!(yaml.contains("username: \"alice\""));
        assert!(yaml.contains("password: \"p\\\"w\\\\{username}\""));
    }

    #[test]
    fn parse_pod_list_handles_restarts_with_parenthesized_age() {
        let output = "\
lesson1-med-abc-123   1/1   Running            0            5m
other-med-def-456     0/1   CrashLoopBackOff   3 (2m ago)   12m
trunc-med-ghi-789     0/1   CrashLoopBackOff   3 (2m ago)
";
        let pods = parse_pod_list(output);
        assert_eq!(pods.len(), 3);
        assert_eq!(
            pods[0],
            PodInfo {
                name: "lesson1-med-abc-123".into(),
                ready: "1/1".into(),
                status: "Running".into(),
                age: "5m".into(),
            }
        );
        assert_eq!(
            pods[1],
            PodInfo {
                name: "other-med-def-456".into(),
                ready: "0/1".into(),
                status: "CrashLoopBackOff".into(),
                age: "12m".into(),
            }
        );
        assert_eq!(
            pods[2],
            PodInfo {
                name: "trunc-med-ghi-789".into(),
                ready: "0/1".into(),
                status: "CrashLoopBackOff".into(),
                age: "".into(),
            }
        );
        let filtered = release_pods(&pods, "lesson1");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "lesson1-med-abc-123");
    }

    #[test]
    fn release_name_handles_med_infix_and_rejects_invalid() {
        assert_eq!(
            release_name_from_pod("ql1-med-75b8d8f69f-pwtjd").unwrap(),
            "ql1"
        );
        assert_eq!(
            release_name_from_pod("my-app-med-75b8d8f69f-pwtjd").unwrap(),
            "my-app"
        );
        assert_eq!(
            release_name_from_pod("lab-one-med-demo-med-abc-123").unwrap(),
            "lab-one-med-demo"
        );
        for invalid in ["missingseparator", "-med-abc"] {
            assert!(matches!(
                release_name_from_pod(invalid),
                Err(ThumedError::Invalid(Invalid::NoReleaseName))
            ));
        }

        // Exact release attribution prevents cross-release collisions when one
        // release name contains `-med-`.
        let pods = vec![
            PodInfo::from_name("lab-one-med-abc-123"),
            PodInfo::from_name("lab-one-med-demo-med-def-456"),
        ];
        assert_eq!(
            release_pods(&pods, "lab-one")
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            vec!["lab-one-med-abc-123"]
        );
        assert_eq!(
            release_pods(&pods, "lab-one-med-demo")
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            vec!["lab-one-med-demo-med-def-456"]
        );

        let paths = test_paths();
        let runner = FakeRunner::new(|_| Ok(String::new()));
        let client = ClusterClient::new(&paths, &runner);
        let release = client
            .release_for_pod("lab-one-med-demo-med-def-456", &pods)
            .unwrap();
        assert_eq!(release, "lab-one-med-demo");
        client
            .uninstall_release("lab-one-med-demo-med-def-456", &release, &pods)
            .unwrap();
        let cmds: Vec<_> = runner
            .commands
            .borrow()
            .iter()
            .map(CommandSpec::display_command)
            .collect();
        assert!(cmds
            .iter()
            .any(|c| c.starts_with("helm uninstall lab-one-med-demo ")));
    }

    #[test]
    fn yaml_scalar_escapes_control_and_yaml_characters() {
        assert_eq!(yaml_scalar("#\\\"\n"), "\"#\\\\\\\"\\n\"");
    }

    #[test]
    fn unknown_pod_is_rejected() {
        let paths = test_paths();
        let runner = FakeRunner::failing_all("should not execute");
        let client = ClusterClient::new(&paths, &runner);
        let known = vec![PodInfo::from_name("known-pod")];

        assert!(matches!(
            client.login_pod("missing-pod", &known).unwrap_err(),
            ThumedError::PodNotFound(name) if name == "missing-pod"
        ));
        assert!(matches!(
            client.start_forward("missing-pod", &known).unwrap_err(),
            ThumedError::PodNotFound(_)
        ));
        assert!(runner.commands.borrow().is_empty());
    }

    #[test]
    fn wait_for_pod_running_enriches_rollout_timeout_with_pod_status() {
        let paths = test_paths();
        let runner =
            FakeRunner::new(|spec| {
                let cmd = spec.display_command();
                if cmd.contains("rollout status") {
                    Err(ThumedError::CommandFailed {
                        cmd,
                        stderr: "timed out waiting for the condition".into(),
                    })
                } else {
                    Ok("lesson1-med-abc 0/1 ImagePullBackOff 0 2m\nother-med-xyz 1/1 Running 0 9m\n"
                    .into())
                }
            });
        let client = ClusterClient::new(&paths, &runner);
        let err = client.wait_for_pod_running("lesson1").unwrap_err();
        let text = err.to_string();
        assert!(text.contains("timed out waiting for the condition"));
        assert!(text.contains("lesson1-med-abc (ImagePullBackOff, 0/1)"));
        assert!(!text.contains("other-med-xyz"));
        assert!(runner
            .commands
            .borrow()
            .iter()
            .any(|spec| spec.display_command().contains("--request-timeout=5s")));
    }
}
