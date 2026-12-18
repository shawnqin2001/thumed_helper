use crate::cluster::{ClusterClient, PodInfo};
use crate::config::{self, AppPaths};
use crate::credentials::UserInfo;
use crate::error::{Invalid, Result, ThumedError};
use crate::runner::{CommandRunner, CommandSpec};
use crate::tools::{self, ManagedTool, SetupStep};
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CheckItem {
    Kubeconfig,
    Kubectl,
    Credentials,
    Helm,
    Cluster,
    Repo,
}

impl CheckItem {
    pub const ALL: [Self; 6] = [
        Self::Kubeconfig,
        Self::Kubectl,
        Self::Credentials,
        Self::Helm,
        Self::Cluster,
        Self::Repo,
    ];
}

pub enum CheckDetail {
    Text(String),
    Kubeconfig {
        path: String,
        backup: Option<String>,
    },
    Account(UserInfo),
    Pods(Vec<PodInfo>),
}

pub struct CheckResult {
    pub item: CheckItem,
    pub result: Result<CheckDetail>,
}

impl CheckResult {
    pub fn new(item: CheckItem, result: Result<CheckDetail>) -> Self {
        Self { item, result }
    }
}

pub fn is_initialized(paths: &AppPaths) -> bool {
    matches!(
        std::fs::read(paths.init_marker()),
        Ok(contents) if contents == config::INIT_MARKER_VERSION
    )
}

pub fn record_initialization(paths: &AppPaths, report: &[CheckResult]) -> Result<bool> {
    if !CheckItem::ALL.iter().all(|item| {
        report
            .iter()
            .any(|entry| entry.item == *item && entry.result.is_ok())
    }) {
        return Ok(false);
    }
    std::fs::create_dir_all(paths.config_dir())?;
    std::fs::write(paths.init_marker(), config::INIT_MARKER_VERSION)?;
    Ok(true)
}

pub fn check_kubeconfig(path: &Path) -> Result<String> {
    if !path.is_file() {
        return Err(ThumedError::MissingKubeconfig(path.display().to_string()));
    }
    std::fs::File::open(path)?;
    Ok(path.display().to_string())
}

/// Synchronous setup with a repaint before each operation/substep. Failures
/// remain in the report; dependent checks are explicitly marked as skipped.
pub fn check_env(
    paths: &AppPaths,
    runner: &dyn CommandRunner,
    startup_password: Option<&str>,
    mut progress: impl FnMut(&[CheckResult], CheckItem, SetupStep) -> Result<()>,
) -> Result<Vec<CheckResult>> {
    let mut report = Vec::new();
    progress(&report, CheckItem::Kubeconfig, SetupStep::Check)?;
    let config = check_kubeconfig(paths.kubeconfig());
    let config_exists = config.is_ok();
    report.push(CheckResult::new(
        CheckItem::Kubeconfig,
        config.map(|path| CheckDetail::Kubeconfig { path, backup: None }),
    ));
    if !config_exists {
        for item in CheckItem::ALL.into_iter().skip(1) {
            report.push(CheckResult::new(
                item,
                Err(Invalid::SetupPrerequisite.into()),
            ));
        }
        return Ok(report);
    }

    let kubectl = tools::ensure(ManagedTool::Kubectl, paths, runner, &mut |step| {
        progress(&report, CheckItem::Kubectl, step)
    });
    let kubectl_ready = kubectl.is_ok();
    report.push(CheckResult::new(
        CheckItem::Kubectl,
        kubectl.map(CheckDetail::Text),
    ));

    progress(&report, CheckItem::Credentials, SetupStep::Check)?;
    let credentials = if kubectl_ready {
        UserInfo::load_with_startup_password(paths, runner, startup_password)
    } else {
        Err(Invalid::SetupPrerequisite.into())
    };
    let credentials_ready = credentials.is_ok();
    report.push(CheckResult::new(
        CheckItem::Credentials,
        credentials.map(CheckDetail::Account),
    ));

    let helm = tools::ensure(ManagedTool::Helm, paths, runner, &mut |step| {
        progress(&report, CheckItem::Helm, step)
    });
    let helm_ready = helm.is_ok();
    report.push(CheckResult::new(
        CheckItem::Helm,
        helm.map(CheckDetail::Text),
    ));

    progress(&report, CheckItem::Cluster, SetupStep::Check)?;
    let cluster = if credentials_ready {
        ClusterClient::new(paths, runner).list_pods_with_timeout(10)
    } else {
        Err(Invalid::SetupPrerequisite.into())
    };
    report.push(CheckResult::new(
        CheckItem::Cluster,
        cluster.map(CheckDetail::Pods),
    ));

    let repo = if helm_ready {
        init_helm_repo(paths, runner, &mut |step| {
            progress(&report, CheckItem::Repo, step)
        })
    } else {
        Err(Invalid::SetupPrerequisite.into())
    };
    report.push(CheckResult::new(
        CheckItem::Repo,
        repo.map(CheckDetail::Text),
    ));
    Ok(report)
}

fn init_helm_repo(
    paths: &AppPaths,
    runner: &dyn CommandRunner,
    progress: &mut dyn FnMut(SetupStep) -> Result<()>,
) -> Result<String> {
    let helm = paths.resolve_tool("helm");
    progress(SetupStep::Configure)?;
    runner.run_command(&CommandSpec::new(&helm).args([
        "repo",
        "add",
        config::HELM_REPO_NAME,
        config::HELM_REPO_URL,
        "--force-update",
    ]))?;
    progress(SetupStep::Update)?;
    runner.run_command(&CommandSpec::new(&helm).args([
        "repo",
        "update",
        config::HELM_REPO_NAME,
    ]))?;
    Ok(format!(
        "{}\n{}\n{}",
        config::HELM_REPO_NAME,
        config::HELM_REPO_URL,
        config::HELM_CHART
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::fake::FakeRunner;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_paths(name: &str) -> AppPaths {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("thumed_env_test_{}_{}", name, nanos));
        AppPaths::new(dir.clone(), dir.join("kubeconfig"))
    }

    #[test]
    fn initialization_is_remembered_only_after_success() {
        let paths = unique_paths("initialization");
        assert!(!is_initialized(&paths));
        assert!(!record_initialization(&paths, &[]).unwrap());
        let failed = vec![CheckResult::new(
            CheckItem::Credentials,
            Err(Invalid::KubeUser.into()),
        )];
        assert!(!record_initialization(&paths, &failed).unwrap());

        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.init_marker(), b"1\n").unwrap();
        assert!(!is_initialized(&paths));

        let passed = CheckItem::ALL
            .into_iter()
            .map(|item| CheckResult::new(item, Ok(CheckDetail::Text(String::new()))))
            .collect::<Vec<_>>();
        assert!(record_initialization(&paths, &passed).unwrap());
        assert!(is_initialized(&paths));
        std::fs::remove_dir_all(paths.config_dir()).unwrap();
    }

    #[test]
    fn check_env_skips_dependents_when_kubeconfig_missing() {
        let paths = unique_paths("missing_cfg");
        let runner = FakeRunner::failing_all("should not run");
        let report = check_env(&paths, &runner, None, |_, _, _| Ok(())).unwrap();

        assert_eq!(report.len(), CheckItem::ALL.len());
        assert!(matches!(
            report[0].result,
            Err(ThumedError::MissingKubeconfig(_))
        ));
        for entry in &report[1..] {
            assert!(matches!(
                entry.result,
                Err(ThumedError::Invalid(Invalid::SetupPrerequisite))
            ));
        }
        assert!(runner.commands.borrow().is_empty());
    }

    #[test]
    fn check_env_isolates_kubectl_failure_from_helm_checks() {
        let paths = unique_paths("kubectl_fail");
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.kubeconfig(), "apiVersion: v1\n").unwrap();

        let runner = FakeRunner::new(|spec| {
            let cmd = spec.display_command();
            if cmd.starts_with("kubectl ") {
                Err(ThumedError::CommandFailed {
                    cmd,
                    stderr: "broken kubectl".into(),
                })
            } else if cmd == "helm version --short" {
                Ok("v3.16.0\n".into())
            } else {
                Ok(String::new())
            }
        });

        let report = check_env(&paths, &runner, None, |_, _, _| Ok(())).unwrap();
        let find = |item: CheckItem| &report.iter().find(|e| e.item == item).unwrap().result;
        assert!(find(CheckItem::Kubeconfig).is_ok());
        assert!(matches!(
            find(CheckItem::Kubectl),
            Err(ThumedError::CommandFailed { .. })
        ));
        assert!(matches!(
            find(CheckItem::Credentials),
            Err(ThumedError::Invalid(Invalid::SetupPrerequisite))
        ));
        assert!(find(CheckItem::Helm).is_ok());
        assert!(matches!(
            find(CheckItem::Cluster),
            Err(ThumedError::Invalid(Invalid::SetupPrerequisite))
        ));
        assert!(find(CheckItem::Repo).is_ok());

        std::fs::remove_dir_all(paths.config_dir()).unwrap();
    }

    #[test]
    fn check_env_succeeds_and_returns_parsed_pods() {
        let paths = unique_paths("full_ok");
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.kubeconfig(), "apiVersion: v1\n").unwrap();

        let runner = FakeRunner::new(|spec| {
            let cmd = spec.display_command();
            if cmd == "kubectl version --client" {
                Ok("Client Version: v1.31.0\n".into())
            } else if cmd.starts_with("kubectl config view") {
                Ok("lesson\nstudent01\nhttps://fixture.invalid\nclass".into())
            } else if cmd == "helm version --short" {
                Ok("v3.16.0\n".into())
            } else if cmd.starts_with("kubectl get pods") {
                Ok("pod1-med-abc 1/1 Running 0 4m\n".into())
            } else {
                Ok(String::new())
            }
        });

        let report = check_env(&paths, &runner, None, |_, _, _| Ok(())).unwrap();
        assert!(report.iter().all(|entry| entry.result.is_ok()));
        let cluster = report
            .iter()
            .find(|entry| entry.item == CheckItem::Cluster)
            .unwrap();
        match cluster.result.as_ref().unwrap() {
            CheckDetail::Pods(pods) => {
                assert_eq!(pods.len(), 1);
                assert_eq!(pods[0].name, "pod1-med-abc");
                assert_eq!(pods[0].status, "Running");
            }
            _ => panic!("expected CheckDetail::Pods"),
        }

        std::fs::remove_dir_all(paths.config_dir()).unwrap();
    }
}
