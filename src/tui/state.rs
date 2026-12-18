use crate::cluster::PodInfo;
use crate::config::{self, AppPaths};
use crate::credentials::UserInfo;
use crate::environment::{self, CheckResult};
use crate::error::ThumedError;
use crate::i18n::{error_text, fill, Lang};
use crate::runner::PortForward;
use crossterm::event::KeyCode;

pub const MAX_PODS_SHOWN: usize = 12;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MenuItem {
    Install,
    Login,
    Forward,
    Uninstall,
    Credentials,
    CheckEnv,
}

impl MenuItem {
    pub const ALL: [Self; 6] = [
        Self::Install,
        Self::Login,
        Self::Forward,
        Self::Uninstall,
        Self::Credentials,
        Self::CheckEnv,
    ];

    pub fn index(self) -> usize {
        match self {
            Self::Install => 0,
            Self::Login => 1,
            Self::Forward => 2,
            Self::Uninstall => 3,
            Self::Credentials => 4,
            Self::CheckEnv => 5,
        }
    }

    pub fn from_index(index: usize) -> Self {
        Self::ALL[index % Self::ALL.len()]
    }

    pub fn shift(self, delta: isize) -> Self {
        Self::from_index(move_index(self.index(), delta, Self::ALL.len()))
    }

    pub fn label(self, lang: Lang) -> &'static str {
        lang.t().menu_labels[self.index()]
    }

    pub fn detail(self, lang: Lang) -> &'static str {
        lang.t().menu_details[self.index()]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PodAction {
    Login,
    Forward,
    Uninstall,
}

impl PodAction {
    pub fn title(self, lang: Lang) -> &'static str {
        let t = lang.t();
        match self {
            Self::Login => t.title_login,
            Self::Forward => t.title_forward,
            Self::Uninstall => t.title_uninstall,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InstallField {
    PodName,
    Cpu,
    Memory,
}

impl InstallField {
    pub const ALL: [Self; 3] = [Self::PodName, Self::Cpu, Self::Memory];

    pub fn index(self) -> usize {
        match self {
            Self::PodName => 0,
            Self::Cpu => 1,
            Self::Memory => 2,
        }
    }

    pub fn shift(self, delta: isize) -> Self {
        Self::ALL[move_index(self.index(), delta, Self::ALL.len())]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InstallPhase {
    Editing,
    Installing,
    WaitingForPod,
}

impl InstallPhase {
    pub fn is_busy(self) -> bool {
        !matches!(self, Self::Editing)
    }
}

pub struct InstallForm {
    pub pod_name: String,
    pub cpu: String,
    pub memory: String,
    pub focused: InstallField,
    pub phase: InstallPhase,
}

impl InstallForm {
    pub fn new() -> Self {
        Self {
            pod_name: String::new(),
            cpu: String::new(),
            memory: String::new(),
            focused: InstallField::PodName,
            phase: InstallPhase::Editing,
        }
    }

    pub fn field(&self, field: InstallField) -> &str {
        match field {
            InstallField::PodName => &self.pod_name,
            InstallField::Cpu => &self.cpu,
            InstallField::Memory => &self.memory,
        }
    }

    pub fn focused_mut(&mut self) -> &mut String {
        match self.focused {
            InstallField::PodName => &mut self.pod_name,
            InstallField::Cpu => &mut self.cpu,
            InstallField::Memory => &mut self.memory,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CredentialField {
    Username,
    Password,
}

impl CredentialField {
    pub const ALL: [Self; 2] = [Self::Username, Self::Password];

    pub fn index(self) -> usize {
        match self {
            Self::Username => 0,
            Self::Password => 1,
        }
    }

    pub fn shift(self, delta: isize) -> Self {
        Self::ALL[move_index(self.index(), delta, Self::ALL.len())]
    }
}

pub struct CredentialsForm {
    pub info: UserInfo,
    pub username: String,
    pub password: String,
    pub focused: CredentialField,
}

impl CredentialsForm {
    pub fn new(info: UserInfo) -> Self {
        let username = info.user.clone();
        let password = info.password.clone();
        Self {
            info,
            username,
            password,
            focused: CredentialField::Username,
        }
    }

    pub fn field(&self, field: CredentialField) -> &str {
        match field {
            CredentialField::Username => &self.username,
            CredentialField::Password => &self.password,
        }
    }

    pub fn focused_mut(&mut self) -> &mut String {
        match self.focused {
            CredentialField::Username => &mut self.username,
            CredentialField::Password => &mut self.password,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InitializeField {
    ConfigZip,
    Password,
}

impl InitializeField {
    pub const ALL: [Self; 2] = [Self::ConfigZip, Self::Password];

    pub fn index(self) -> usize {
        match self {
            Self::ConfigZip => 0,
            Self::Password => 1,
        }
    }

    pub fn shift(self, delta: isize) -> Self {
        Self::ALL[move_index(self.index(), delta, Self::ALL.len())]
    }
}

pub struct InitializeState {
    pub config_zip: String,
    pub password: String,
    pub edited: bool,
    pub focused: InitializeField,
}

impl InitializeState {
    pub fn new(kubeconfig_exists: bool) -> Self {
        Self {
            config_zip: String::new(),
            password: config::LECTURE_PASSWORD.to_string(),
            edited: false,
            focused: if kubeconfig_exists {
                InitializeField::Password
            } else {
                InitializeField::ConfigZip
            },
        }
    }

    pub fn field(&self, field: InitializeField) -> &str {
        match field {
            InitializeField::ConfigZip => &self.config_zip,
            InitializeField::Password => &self.password,
        }
    }
}

pub struct PodPickerState {
    pub action: PodAction,
    pub selected: usize,
    pub number_input: String,
}

impl PodPickerState {
    pub fn new(action: PodAction) -> Self {
        Self {
            action,
            selected: 0,
            number_input: String::new(),
        }
    }
}

pub struct ReportState {
    pub results: Vec<CheckResult>,
    pub scroll: u16,
}

pub struct ConfirmUninstallState {
    pub pod_name: String,
    pub release: String,
    pub uninstalling: bool,
}

pub struct ForwardingState {
    pub pod_name: String,
    pub forward: PortForward,
    pub credentials: Option<(String, String)>,
}

pub enum Screen {
    Initialize(InitializeState),
    Menu,
    Report(ReportState),
    InstallFailed { release: String, error: ThumedError },
    PodPicker(PodPickerState),
    InstallForm(InstallForm),
    CredentialsForm(CredentialsForm),
    ConfirmUninstall(ConfirmUninstallState),
    Forwarding(ForwardingState),
}

/// Structured status bar message so every status — including errors and dynamic
/// messages — re-renders cleanly when the user toggles the UI language.
pub enum Status {
    Empty,
    Loading,
    EnvDone,
    EnvIncomplete,
    WaitingForPod,
    PodsLoaded(usize),
    NoPods,
    LoginEnded,
    ForwardStopped,
    ForwardFailed(String),
    BrowserOpened,
    PodRange(usize),
    Installing,
    Installed,
    UserSaved,
    Uninstalling,
    Uninstalled { pod: String, release: String },
    Checking,
    Error(ThumedError),
}

impl Status {
    pub fn text(&self, lang: Lang) -> Option<String> {
        let t = lang.t();
        Some(match self {
            Self::Empty => return None,
            Self::Loading => t.status_loading.to_string(),
            Self::EnvDone => t.status_env_done.to_string(),
            Self::EnvIncomplete => t.status_env_incomplete.to_string(),
            Self::WaitingForPod => fill(
                t.pod_waiting,
                &[&config::POD_READY_TIMEOUT_SECS.to_string()],
            ),
            Self::PodsLoaded(count) => fill(t.status_pods_loaded, &[&count.to_string()]),
            Self::NoPods => t.status_no_pods.to_string(),
            Self::LoginEnded => t.status_login_ended.to_string(),
            Self::ForwardStopped => t.status_forward_stopped.to_string(),
            Self::ForwardFailed(reason) => fill(t.status_forward_failed, &[reason]),
            Self::BrowserOpened => t.status_browser_opened.to_string(),
            Self::PodRange(max) => fill(t.status_pod_range, &[&max.to_string()]),
            Self::Installing => t.status_installing.to_string(),
            Self::Installed => t.status_installed.to_string(),
            Self::UserSaved => t.status_user_saved.to_string(),
            Self::Uninstalling => t.status_uninstalling.to_string(),
            Self::Uninstalled { pod, release } => fill(t.status_uninstalled, &[pod, release]),
            Self::Checking => t.check_running.to_string(),
            Self::Error(error) => error_text(error, lang),
        })
    }
}

pub struct App {
    pub paths: AppPaths,
    pub menu_selected: MenuItem,
    pub pods: Vec<PodInfo>,
    pub pending_startup_password: Option<String>,
    pub screen: Screen,
    pub status: Status,
    pub lang: Lang,
}

impl App {
    pub fn new(paths: AppPaths) -> Self {
        let kubeconfig_exists = paths.kubeconfig().is_file();
        let ready = environment::is_initialized(&paths) && kubeconfig_exists;
        let (screen, status) = if ready {
            (Screen::Menu, Status::Loading)
        } else {
            (
                Screen::Initialize(InitializeState::new(kubeconfig_exists)),
                Status::Empty,
            )
        };
        Self {
            paths,
            menu_selected: MenuItem::Install,
            pods: Vec::new(),
            pending_startup_password: None,
            screen,
            status,
            lang: Lang::Zh,
        }
    }

    pub fn toggle_lang(&mut self) {
        self.lang = self.lang.toggle();
    }

    pub fn move_menu(&mut self, delta: isize) {
        self.menu_selected = self.menu_selected.shift(delta);
    }

    pub fn open_install_form(&mut self) {
        self.status = Status::Empty;
        self.screen = Screen::InstallForm(InstallForm::new());
    }

    pub fn merge_pods(&mut self, pods: Vec<PodInfo>) {
        for pod in pods {
            if let Some(existing) = self.pods.iter_mut().find(|item| item.name == pod.name) {
                *existing = pod;
            } else {
                self.pods.push(pod);
            }
        }
        self.pods.sort_by(|a, b| a.name.cmp(&b.name));
    }

    /// Notice a port-forward that exited on its own and surface its last stderr line.
    pub fn poll_forward(&mut self) {
        let Screen::Forwarding(state) = &mut self.screen else {
            return;
        };
        let Some(last_err) = state.forward.try_wait_exited() else {
            return;
        };
        self.status = Status::ForwardFailed(last_err);
        self.screen = Screen::Menu;
    }

    pub fn stop_forward(&mut self) {
        if let Screen::Forwarding(state) = &mut self.screen {
            state.forward.stop();
        }
    }
}

pub fn move_index(index: usize, delta: isize, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    (index as isize + delta).rem_euclid(count as isize) as usize
}

pub fn append_pod_number(number: &mut String, digit: char) -> bool {
    if !digit.is_ascii_digit() || (digit == '0' && number.is_empty()) {
        return false;
    }
    number.push(digit);
    true
}

pub fn scroll_report(current: u16, key: KeyCode, max: u16) -> u16 {
    let current = current.min(max);
    match key {
        KeyCode::Up => current.saturating_sub(1),
        KeyCode::Down => current.saturating_add(1).min(max),
        KeyCode::PageUp => current.saturating_sub(10),
        KeyCode::PageDown => current.saturating_add(10).min(max),
        KeyCode::Home => 0,
        KeyCode::End => max,
        _ => current,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Invalid;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_paths() -> AppPaths {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("thumed_state_test_{}_{}", nanos, id));
        AppPaths::new(dir.clone(), dir.join("kubeconfig"))
    }

    #[test]
    fn menu_selection_wraps() {
        let mut app = App::new(temp_paths());
        app.move_menu(-1);
        assert_eq!(app.menu_selected, MenuItem::CheckEnv);
        app.move_menu(1);
        assert_eq!(app.menu_selected, MenuItem::Install);
    }

    #[test]
    fn move_index_wraps_and_tolerates_empty_lists() {
        assert_eq!(move_index(0, -1, 3), 2);
        assert_eq!(move_index(2, 1, 3), 0);
        assert_eq!(move_index(0, 1, 0), 0);
    }

    #[test]
    fn pod_number_allows_zero_after_first_digit() {
        let mut number = String::new();
        assert!(!append_pod_number(&mut number, '0'));
        assert!(append_pod_number(&mut number, '1'));
        assert!(append_pod_number(&mut number, '0'));
        assert_eq!(number, "10");
    }

    #[test]
    fn toggling_language_retranslates_static_dynamic_and_error_statuses() {
        let mut app = App::new(temp_paths());
        app.status = Status::Installed;
        assert_eq!(
            app.status.text(app.lang).as_deref(),
            Some(Lang::Zh.t().status_installed)
        );
        app.toggle_lang();
        assert_eq!(
            app.status.text(app.lang).as_deref(),
            Some(Lang::En.t().status_installed)
        );

        app.status = Status::PodsLoaded(3);
        assert_eq!(app.status.text(Lang::En).as_deref(), Some("3 pod(s)."));
        assert_eq!(app.status.text(Lang::Zh).as_deref(), Some("3 个 Pod。"));

        app.status = Status::Error(Invalid::PodName.into());
        assert_ne!(app.status.text(Lang::Zh), app.status.text(Lang::En));
    }

    #[test]
    fn scroll_report_clamps_bounds() {
        assert_eq!(scroll_report(0, KeyCode::Up, 20), 0);
        assert_eq!(scroll_report(0, KeyCode::PageDown, 20), 10);
        assert_eq!(scroll_report(19, KeyCode::PageDown, 20), 20);
        assert_eq!(scroll_report(0, KeyCode::End, 20), 20);
        assert_eq!(scroll_report(100, KeyCode::Up, 20), 19);
        assert_eq!(scroll_report(20, KeyCode::Home, 20), 0);
    }

    #[test]
    fn initialized_app_with_missing_kubeconfig_starts_on_initialize_with_empty_status() {
        let paths = temp_paths();
        let passed = environment::CheckItem::ALL
            .into_iter()
            .map(|item| {
                environment::CheckResult::new(
                    item,
                    Ok(environment::CheckDetail::Text(String::new())),
                )
            })
            .collect::<Vec<_>>();
        environment::record_initialization(&paths, &passed).unwrap();

        // Kubeconfig does not exist yet -> must show Initialize with NO stale "Loading pods..." status.
        let app = App::new(paths.clone());
        assert!(matches!(app.screen, Screen::Initialize(_)));
        assert!(matches!(app.status, Status::Empty));

        // Once kubeconfig exists -> starts on Menu with Loading status.
        std::fs::write(paths.kubeconfig(), "apiVersion: v1\n").unwrap();
        let ready = App::new(paths.clone());
        assert!(matches!(ready.screen, Screen::Menu));
        assert!(matches!(ready.status, Status::Loading));

        std::fs::remove_dir_all(paths.config_dir()).unwrap();
    }
}
