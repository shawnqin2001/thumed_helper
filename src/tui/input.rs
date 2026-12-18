use crate::cluster::{ClusterClient, PodConfig, PodInfo};
use crate::config;
use crate::credentials::{self, UserInfo};
use crate::environment::{self, CheckDetail, CheckItem, CheckResult};
use crate::error::{Result, ThumedError};
use crate::kubeconfig_import;
use crate::runner::CommandRunner;
use crate::tools::SetupStep;
use crate::tui::state::{
    append_pod_number, move_index, scroll_report, App, ConfirmUninstallState, CredentialsForm,
    ForwardingState, InitializeField, InstallPhase, MenuItem, PodAction, PodPickerState,
    ReportState, Screen, Status,
};
use crate::tui::view;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use std::io;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ControlFlow {
    Continue,
    Exit,
}

/// Distinguishes recoverable operational errors (shown in the TUI status line)
/// from terminal/host I/O failures (which must tear down the TUI cleanly).
#[derive(Debug)]
pub enum KeyError {
    App(ThumedError),
    Host(io::Error),
}

impl From<ThumedError> for KeyError {
    fn from(error: ThumedError) -> Self {
        Self::App(error)
    }
}

impl From<io::Error> for KeyError {
    fn from(error: io::Error) -> Self {
        Self::Host(error)
    }
}

type KeyResult = std::result::Result<(), KeyError>;

/// Terminal I/O boundary used by TUI workflows so production runs against
/// crossterm while unit tests render deterministically against `TestBackend`.
pub trait UiHost {
    fn draw(&mut self, app: &App) -> io::Result<()>;
    fn draw_check_progress(
        &mut self,
        app: &App,
        report: &[CheckResult],
        active: (CheckItem, SetupStep),
    ) -> io::Result<()>;
    fn frame_area(&mut self) -> Rect;
    fn flush_queued_input(&mut self) -> io::Result<()>;
    fn suspend<T>(&mut self, action: impl FnOnce() -> Result<T>) -> io::Result<Result<T>>;
}

pub fn handle_event<H: UiHost>(
    app: &mut App,
    host: &mut H,
    runner: &dyn CommandRunner,
    key: KeyEvent,
) -> io::Result<ControlFlow> {
    if matches!(key.code, KeyCode::Char('c' | 'C')) && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        return Ok(ControlFlow::Exit);
    }
    if key.code == KeyCode::F(2) {
        app.toggle_lang();
        return Ok(ControlFlow::Continue);
    }
    if matches!(app.screen, Screen::Menu)
        && (key.code == KeyCode::Esc || is_plain_char(key) == Some('q'))
    {
        return Ok(ControlFlow::Exit);
    }
    match handle_key(app, host, runner, key) {
        Ok(()) => Ok(ControlFlow::Continue),
        Err(KeyError::App(error)) => {
            app.status = Status::Error(error);
            Ok(ControlFlow::Continue)
        }
        Err(KeyError::Host(io_error)) => Err(io_error),
    }
}

pub fn handle_key<H: UiHost>(
    app: &mut App,
    host: &mut H,
    runner: &dyn CommandRunner,
    key: KeyEvent,
) -> KeyResult {
    match &app.screen {
        Screen::Initialize(_) => handle_initialize_key(app, host, runner, key),
        Screen::Menu => handle_menu_key(app, host, runner, key),
        Screen::Report(_) => handle_report_key(app, host, runner, key),
        Screen::InstallFailed { .. } => {
            if matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
                app.screen = Screen::Menu;
            }
            Ok(())
        }
        Screen::PodPicker(_) => handle_pod_picker_key(app, host, runner, key),
        Screen::InstallForm(_) => handle_install_form_key(app, host, runner, key),
        Screen::CredentialsForm(_) => handle_credentials_form_key(app, key),
        Screen::ConfirmUninstall(_) => handle_uninstall_confirmation(app, host, runner, key),
        Screen::Forwarding(_) => handle_forwarding_key(app, runner, key),
    }
}

pub fn refresh_pods(app: &mut App, runner: &dyn CommandRunner) -> bool {
    match ClusterClient::new(&app.paths, runner).list_pods() {
        Ok(pods) => {
            let count = pods.len();
            app.pods = pods;
            app.status = Status::PodsLoaded(count);
            true
        }
        Err(error) => {
            app.status = Status::Error(error);
            false
        }
    }
}

fn is_plain_char(key: KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            Some(c)
        }
        _ => None,
    }
}

pub fn handle_paste(app: &mut App, text: &str) {
    let cleaned: String = text.chars().filter(|c| !c.is_control()).collect();
    if cleaned.is_empty() {
        return;
    }
    match &mut app.screen {
        Screen::Initialize(state) => match state.focused {
            InitializeField::ConfigZip => state.config_zip.push_str(&cleaned),
            InitializeField::Password => {
                state.password.push_str(&cleaned);
                state.edited = true;
            }
        },
        Screen::InstallForm(form) if !form.phase.is_busy() => {
            form.focused_mut().push_str(&cleaned);
        }
        Screen::CredentialsForm(form) => {
            form.focused_mut().push_str(&cleaned);
        }
        _ => {}
    }
}

fn handle_initialize_key<H: UiHost>(
    app: &mut App,
    host: &mut H,
    runner: &dyn CommandRunner,
    key: KeyEvent,
) -> KeyResult {
    match key.code {
        KeyCode::Up | KeyCode::BackTab => {
            if let Screen::Initialize(state) = &mut app.screen {
                state.focused = state.focused.shift(-1);
            }
        }
        KeyCode::Down | KeyCode::Tab => {
            if let Screen::Initialize(state) = &mut app.screen {
                state.focused = state.focused.shift(1);
            }
        }
        KeyCode::Enter => {
            let (raw_zip, edited_password) = {
                let Screen::Initialize(state) = &app.screen else {
                    return Ok(());
                };
                credentials::validate_password(&state.password)?;
                (
                    state.config_zip.trim().to_string(),
                    state.edited.then(|| state.password.clone()),
                )
            };
            let backup = if !raw_zip.is_empty() {
                let zip_path =
                    kubeconfig_import::normalize_user_path(&raw_zip, dirs::home_dir().as_deref());
                let outcome = kubeconfig_import::import_zip(&zip_path, app.paths.kubeconfig())?;
                if let Screen::Initialize(state) = &mut app.screen {
                    state.config_zip.clear();
                }
                outcome.backup
            } else {
                None
            };
            if let Some(password) = edited_password {
                app.pending_startup_password = Some(password);
            }
            check_environment(app, host, runner, backup.as_deref())?;
        }
        KeyCode::Backspace => {
            if let Screen::Initialize(state) = &mut app.screen {
                match state.focused {
                    InitializeField::ConfigZip => {
                        state.config_zip.pop();
                    }
                    InitializeField::Password => {
                        state.password.pop();
                        state.edited = true;
                    }
                }
            }
        }
        KeyCode::Delete => {
            if let Screen::Initialize(state) = &mut app.screen {
                match state.focused {
                    InitializeField::ConfigZip => state.config_zip.clear(),
                    InitializeField::Password => {
                        state.password.clear();
                        state.edited = true;
                    }
                }
            }
        }
        KeyCode::Esc => {
            app.menu_selected = MenuItem::CheckEnv;
            app.screen = Screen::Menu;
        }
        _ => {
            if let Some(character) = is_plain_char(key) {
                if let Screen::Initialize(state) = &mut app.screen {
                    match state.focused {
                        InitializeField::ConfigZip => state.config_zip.push(character),
                        InitializeField::Password => {
                            state.password.push(character);
                            state.edited = true;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn handle_menu_key<H: UiHost>(
    app: &mut App,
    host: &mut H,
    runner: &dyn CommandRunner,
    key: KeyEvent,
) -> KeyResult {
    if key.code == KeyCode::Up || is_plain_char(key) == Some('k') {
        app.move_menu(-1);
    } else if key.code == KeyCode::Down || is_plain_char(key) == Some('j') {
        app.move_menu(1);
    } else if is_plain_char(key) == Some('r') {
        refresh_pods(app, runner);
    } else if key.code == KeyCode::Enter {
        match app.menu_selected {
            MenuItem::Install => app.open_install_form(),
            MenuItem::Login => open_pod_picker(app, runner, PodAction::Login),
            MenuItem::Forward => open_pod_picker(app, runner, PodAction::Forward),
            MenuItem::Uninstall => open_pod_picker(app, runner, PodAction::Uninstall),
            MenuItem::Credentials => open_credentials_form(app, runner)?,
            MenuItem::CheckEnv => check_environment(app, host, runner, None)?,
        }
    }
    Ok(())
}

fn handle_report_key<H: UiHost>(
    app: &mut App,
    host: &mut H,
    runner: &dyn CommandRunner,
    key: KeyEvent,
) -> KeyResult {
    let scroll_key = match key.code {
        KeyCode::Up
        | KeyCode::Down
        | KeyCode::PageUp
        | KeyCode::PageDown
        | KeyCode::Home
        | KeyCode::End => Some(key.code),
        _ => match is_plain_char(key) {
            Some('k') => Some(KeyCode::Up),
            Some('j') => Some(KeyCode::Down),
            _ => None,
        },
    };
    if let Some(scroll_key) = scroll_key {
        let body = view::body_area(host.frame_area());
        let max_scroll = {
            let Screen::Report(state) = &app.screen else {
                return Ok(());
            };
            view::report_max_scroll(&view::report_paragraph(app, &state.results, None), body)
        };
        if let Screen::Report(state) = &mut app.screen {
            state.scroll = scroll_report(state.scroll, scroll_key, max_scroll);
        }
        return Ok(());
    }
    match key.code {
        KeyCode::Esc | KeyCode::Enter => app.screen = Screen::Menu,
        _ => match is_plain_char(key) {
            Some('r') => check_environment(app, host, runner, None)?,
            Some('u') => open_credentials_form(app, runner)?,
            _ => {}
        },
    }
    Ok(())
}

fn open_credentials_form(app: &mut App, runner: &dyn CommandRunner) -> KeyResult {
    // A damaged override can still be repaired using kubeconfig defaults.
    let info = UserInfo::load(&app.paths, runner)
        .or_else(|_| UserInfo::from_kubeconfig(&app.paths, runner))?;
    app.status = Status::Empty;
    app.screen = Screen::CredentialsForm(CredentialsForm::new(info));
    Ok(())
}

fn open_pod_picker(app: &mut App, runner: &dyn CommandRunner, action: PodAction) {
    if !refresh_pods(app, runner) {
        // Keep the refresh error visible instead of clobbering it with "No pods"
        // or opening the picker on stale entries.
        return;
    }
    if app.pods.is_empty() {
        app.status = Status::NoPods;
    } else {
        app.status = Status::Empty;
        app.screen = Screen::PodPicker(PodPickerState::new(action));
    }
}

fn check_environment<H: UiHost>(
    app: &mut App,
    host: &mut H,
    runner: &dyn CommandRunner,
    kubeconfig_backup: Option<&Path>,
) -> KeyResult {
    app.status = Status::Checking;
    let initial_password = app.pending_startup_password.clone();
    let mut host_error: Option<io::Error> = None;
    let check_result = environment::check_env(
        &app.paths,
        runner,
        initial_password.as_deref(),
        |report, item, step| match host.draw_check_progress(app, report, (item, step)) {
            Ok(()) => Ok(()),
            Err(error) => {
                host_error = Some(error);
                Err(io::Error::other("host draw failed").into())
            }
        },
    );
    if let Some(io_error) = host_error {
        return Err(KeyError::Host(io_error));
    }
    // Do not let keys queued while checking/installing dismiss the report.
    host.flush_queued_input()?;
    let mut report = check_result?;

    if let Some(backup_path) = kubeconfig_backup {
        if let Some(entry) = report
            .iter_mut()
            .find(|entry| entry.item == CheckItem::Kubeconfig)
        {
            if let Ok(CheckDetail::Kubeconfig { backup, .. }) = &mut entry.result {
                *backup = Some(backup_path.display().to_string());
            }
        }
    }

    if report
        .iter()
        .any(|entry| entry.item == CheckItem::Credentials && entry.result.is_ok())
    {
        app.pending_startup_password = None;
    }
    if let Some(Ok(CheckDetail::Pods(pods))) = report
        .iter()
        .find(|entry| entry.item == CheckItem::Cluster)
        .map(|entry| &entry.result)
    {
        app.pods = pods.clone();
    }

    let initialized = environment::record_initialization(&app.paths, &report);
    // Keep successful reports visible too, until the user explicitly leaves.
    app.screen = Screen::Report(ReportState {
        results: report,
        scroll: 0,
    });
    match initialized {
        Ok(true) => {
            app.menu_selected = MenuItem::Install;
            app.status = Status::EnvDone;
        }
        Ok(false) => {
            app.menu_selected = MenuItem::CheckEnv;
            app.status = Status::EnvIncomplete;
        }
        Err(error) => {
            app.menu_selected = MenuItem::CheckEnv;
            app.status = Status::Error(error);
        }
    }
    Ok(())
}

fn handle_pod_picker_key<H: UiHost>(
    app: &mut App,
    host: &mut H,
    runner: &dyn CommandRunner,
    key: KeyEvent,
) -> KeyResult {
    let count = app.pods.len();
    if key.code == KeyCode::Esc {
        app.screen = Screen::Menu;
        return Ok(());
    }
    if key.code == KeyCode::Up || is_plain_char(key) == Some('k') {
        if let Screen::PodPicker(state) = &mut app.screen {
            state.number_input.clear();
            state.selected = move_index(state.selected, -1, count);
        }
        return Ok(());
    }
    if key.code == KeyCode::Down || is_plain_char(key) == Some('j') {
        if let Screen::PodPicker(state) = &mut app.screen {
            state.number_input.clear();
            state.selected = move_index(state.selected, 1, count);
        }
        return Ok(());
    }
    if key.code == KeyCode::Backspace {
        if let Screen::PodPicker(state) = &mut app.screen {
            state.number_input.pop();
            if let Ok(number) = state.number_input.parse::<usize>() {
                if number >= 1 && number <= count {
                    state.selected = number - 1;
                }
            }
        }
        return Ok(());
    }
    if let Some(digit) = is_plain_char(key) {
        if let Screen::PodPicker(state) = &mut app.screen {
            if append_pod_number(&mut state.number_input, digit) {
                if let Ok(number) = state.number_input.parse::<usize>() {
                    if number >= 1 && number <= count {
                        state.selected = number - 1;
                    }
                }
            }
        }
        return Ok(());
    }
    if key.code == KeyCode::Enter {
        let (action, selected_index) = {
            let Screen::PodPicker(state) = &mut app.screen else {
                return Ok(());
            };
            if !state.number_input.is_empty() {
                let number = state.number_input.parse::<usize>().unwrap_or(0);
                if number == 0 || number > count {
                    app.status = Status::PodRange(count);
                    return Ok(());
                }
                state.selected = number - 1;
            }
            (state.action, state.selected)
        };
        let Some(pod_name) = app.pods.get(selected_index).map(|pod| pod.name.clone()) else {
            app.status = Status::NoPods;
            app.screen = Screen::Menu;
            return Ok(());
        };
        let client = ClusterClient::new(&app.paths, runner);
        match action {
            PodAction::Login => {
                app.screen = Screen::Menu;
                host.suspend(|| client.login_pod(&pod_name, &app.pods))??;
                app.status = Status::LoginEnded;
            }
            PodAction::Forward => {
                let forward = client.start_forward(&pod_name, &app.pods)?;
                let credentials = UserInfo::load(&app.paths, runner)
                    .or_else(|_| UserInfo::from_kubeconfig(&app.paths, runner))
                    .ok()
                    .map(|info| (info.user, info.password));
                app.status = Status::Empty;
                app.screen = Screen::Forwarding(ForwardingState {
                    pod_name,
                    forward,
                    credentials,
                });
            }
            PodAction::Uninstall => {
                let release = client.release_for_pod(&pod_name, &app.pods)?;
                app.status = Status::Empty;
                app.screen = Screen::ConfirmUninstall(ConfirmUninstallState {
                    pod_name,
                    release,
                    uninstalling: false,
                });
            }
        }
    }
    Ok(())
}

fn handle_install_form_key<H: UiHost>(
    app: &mut App,
    host: &mut H,
    runner: &dyn CommandRunner,
    key: KeyEvent,
) -> KeyResult {
    match key.code {
        KeyCode::Esc => {
            app.screen = Screen::Menu;
        }
        KeyCode::Up | KeyCode::BackTab => {
            if let Screen::InstallForm(form) = &mut app.screen {
                form.focused = form.focused.shift(-1);
            }
        }
        KeyCode::Down | KeyCode::Tab => {
            if let Screen::InstallForm(form) = &mut app.screen {
                form.focused = form.focused.shift(1);
            }
        }
        KeyCode::Backspace => {
            if let Screen::InstallForm(form) = &mut app.screen {
                form.focused_mut().pop();
            }
        }
        KeyCode::Delete => {
            if let Screen::InstallForm(form) = &mut app.screen {
                form.focused_mut().clear();
            }
        }
        KeyCode::Enter => {
            submit_install_form(app, host, runner)?;
        }
        _ => {
            if let Some(character) = is_plain_char(key) {
                if let Screen::InstallForm(form) = &mut app.screen {
                    form.focused_mut().push(character);
                }
            }
        }
    }
    Ok(())
}

fn handle_credentials_form_key(app: &mut App, key: KeyEvent) -> KeyResult {
    match key.code {
        KeyCode::Esc => {
            app.screen = Screen::Menu;
        }
        KeyCode::Up | KeyCode::BackTab => {
            if let Screen::CredentialsForm(form) = &mut app.screen {
                form.focused = form.focused.shift(-1);
            }
        }
        KeyCode::Down | KeyCode::Tab => {
            if let Screen::CredentialsForm(form) = &mut app.screen {
                form.focused = form.focused.shift(1);
            }
        }
        KeyCode::Backspace => {
            if let Screen::CredentialsForm(form) = &mut app.screen {
                form.focused_mut().pop();
            }
        }
        KeyCode::Delete => {
            if let Screen::CredentialsForm(form) = &mut app.screen {
                form.focused_mut().clear();
            }
        }
        KeyCode::Enter => {
            if let Screen::CredentialsForm(form) = &mut app.screen {
                form.info.user = form.username.trim().to_string();
                form.info.password = form.password.clone();
                form.info.save(&app.paths)?;
            }
            app.pending_startup_password = None;
            app.screen = Screen::Menu;
            app.status = Status::UserSaved;
        }
        _ => {
            if let Some(character) = is_plain_char(key) {
                if let Screen::CredentialsForm(form) = &mut app.screen {
                    form.focused_mut().push(character);
                }
            }
        }
    }
    Ok(())
}

fn submit_install_form<H: UiHost>(
    app: &mut App,
    host: &mut H,
    runner: &dyn CommandRunner,
) -> KeyResult {
    let pod_config = {
        let Screen::InstallForm(form) = &app.screen else {
            return Ok(());
        };
        PodConfig::from_values(&form.pod_name, &form.cpu, &form.memory)?
    };
    if let Screen::InstallForm(form) = &mut app.screen {
        form.phase = InstallPhase::Installing;
    }
    app.status = Status::Installing;
    host.draw(app)?;

    let client = ClusterClient::new(&app.paths, runner);
    let result = match client.install_pod(&pod_config) {
        Ok(()) => {
            if let Screen::InstallForm(form) = &mut app.screen {
                form.phase = InstallPhase::WaitingForPod;
            }
            app.status = Status::WaitingForPod;
            host.draw(app)?;
            let wait_result = client.wait_for_pod_running(pod_config.release_name());
            if wait_result.is_err() {
                // Keep pod list current with a bounded request timeout so the
                // created pod is visible even on rollout timeout.
                if let Ok(pods) = client.list_pods_with_timeout(5) {
                    app.pods = pods;
                }
            }
            wait_result
        }
        Err(error) => Err(error),
    };
    // Discard keys typed during the blocking operation so they cannot
    // accidentally submit another form or dismiss a failure message.
    host.flush_queued_input()?;
    finish_installation(app, pod_config.release_name().to_string(), result);
    Ok(())
}

pub fn finish_installation(app: &mut App, release: String, result: Result<Vec<PodInfo>>) {
    app.menu_selected = MenuItem::Install;
    match result {
        Ok(pods) => {
            app.merge_pods(pods);
            app.screen = Screen::Menu;
            app.status = Status::Installed;
        }
        Err(error) => {
            app.status = Status::Empty;
            app.screen = Screen::InstallFailed { release, error };
        }
    }
}

fn handle_uninstall_confirmation<H: UiHost>(
    app: &mut App,
    host: &mut H,
    runner: &dyn CommandRunner,
    key: KeyEvent,
) -> KeyResult {
    if matches!(is_plain_char(key), Some('y' | 'Y')) {
        let (pod_name, release) = {
            let Screen::ConfirmUninstall(state) = &mut app.screen else {
                return Ok(());
            };
            state.uninstalling = true;
            (state.pod_name.clone(), state.release.clone())
        };
        app.status = Status::Uninstalling;
        host.draw(app)?;

        let client = ClusterClient::new(&app.paths, runner);
        let uninstall_result = client.uninstall_release(&pod_name, &release, &app.pods);

        if let Err(error) = uninstall_result {
            host.flush_queued_input()?;
            if let Screen::ConfirmUninstall(state) = &mut app.screen {
                state.uninstalling = false;
            }
            return Err(error.into());
        }

        // Release deletion succeeded: refresh the pod list, then drain any keys
        // typed while waiting before returning to Menu. Only claim the list was
        // refreshed when the refresh succeeds.
        let refresh_result = client.list_pods();
        host.flush_queued_input()?;
        app.screen = Screen::Menu;
        match refresh_result {
            Ok(pods) => {
                app.pods = pods;
                app.status = Status::Uninstalled {
                    pod: pod_name,
                    release,
                };
            }
            Err(error) => {
                app.pods.retain(|pod| pod.name != pod_name);
                app.status = Status::Error(error);
            }
        }
    } else if key.code == KeyCode::Esc || matches!(is_plain_char(key), Some('n' | 'N')) {
        app.screen = Screen::Menu;
    }
    Ok(())
}

fn handle_forwarding_key(app: &mut App, runner: &dyn CommandRunner, key: KeyEvent) -> KeyResult {
    if key.code == KeyCode::Esc || is_plain_char(key) == Some('q') {
        app.stop_forward();
        app.screen = Screen::Menu;
        app.status = Status::ForwardStopped;
    } else if is_plain_char(key) == Some('o') {
        let ready = matches!(&app.screen, Screen::Forwarding(state) if state.forward.is_ready());
        if !ready {
            return Ok(());
        }
        let url = format!("http://localhost:{}", config::FORWARD_PORT);
        runner.open_url(&url)?;
        app.status = Status::BrowserOpened;
    }
    Ok(())
}
