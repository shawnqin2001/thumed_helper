mod input;
mod state;
mod view;

use crate::config::AppPaths;
use crate::environment::{CheckItem, CheckResult};
use crate::error::Result;
use crate::runner::CommandRunner;
use crate::tools::SetupStep;
use crossterm::cursor;
use crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use input::{ControlFlow, UiHost};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;
use state::{App, Screen};
use std::io::{self, Stdout};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(250);

struct TerminalSession;

impl TerminalSession {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        if let Err(error) = execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste) {
            let _ = disable_raw_mode();
            return Err(error);
        }
        Ok(Self)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            LeaveAlternateScreen,
            cursor::Show
        );
    }
}

struct CrosstermHost {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl CrosstermHost {
    fn new() -> io::Result<Self> {
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        terminal.hide_cursor()?;
        Ok(Self { terminal })
    }
}

/// Ensures the TUI terminal state is always restored when returning from an
/// interactive child shell, even if setup fails or the child action panics.
struct SuspendGuard<'a> {
    terminal: &'a mut Terminal<CrosstermBackend<Stdout>>,
    active: bool,
}

impl<'a> SuspendGuard<'a> {
    fn new(terminal: &'a mut Terminal<CrosstermBackend<Stdout>>) -> Self {
        Self {
            terminal,
            active: true,
        }
    }

    fn restore(mut self) -> io::Result<()> {
        self.active = false;
        execute!(
            self.terminal.backend_mut(),
            EnterAlternateScreen,
            EnableBracketedPaste
        )?;
        enable_raw_mode()?;
        self.terminal.clear()?;
        self.terminal.hide_cursor()?;
        Ok(())
    }
}

impl Drop for SuspendGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = execute!(
                self.terminal.backend_mut(),
                EnterAlternateScreen,
                EnableBracketedPaste
            );
            let _ = enable_raw_mode();
            let _ = self.terminal.clear();
            let _ = self.terminal.hide_cursor();
        }
    }
}

impl UiHost for CrosstermHost {
    fn draw(&mut self, app: &App) -> io::Result<()> {
        self.terminal.draw(|frame| view::draw(frame, app))?;
        Ok(())
    }

    fn draw_check_progress(
        &mut self,
        app: &App,
        report: &[CheckResult],
        active: (CheckItem, SetupStep),
    ) -> io::Result<()> {
        self.terminal
            .draw(|frame| view::draw_check_progress(frame, app, report, active))?;
        Ok(())
    }

    fn frame_area(&mut self) -> Rect {
        let size = self.terminal.size().unwrap_or_default();
        Rect::new(0, 0, size.width, size.height)
    }

    fn flush_queued_input(&mut self) -> io::Result<()> {
        while event::poll(Duration::ZERO)? {
            let _ = event::read()?;
        }
        Ok(())
    }

    fn suspend<T>(&mut self, action: impl FnOnce() -> Result<T>) -> io::Result<Result<T>> {
        // Arm recovery before changing any terminal mode so a partial suspend
        // failure still restores the TUI on drop.
        let guard = SuspendGuard::new(&mut self.terminal);
        disable_raw_mode()?;
        execute!(
            guard.terminal.backend_mut(),
            DisableBracketedPaste,
            LeaveAlternateScreen
        )?;
        guard.terminal.show_cursor()?;
        let action_result = action();
        guard.restore()?;
        Ok(action_result)
    }
}

pub fn run(paths: &AppPaths, runner: &dyn CommandRunner) -> Result<()> {
    let _session = TerminalSession::enter()?;
    let mut host = CrosstermHost::new()?;
    let mut app = App::new(paths.clone());

    host.draw(&app)?;
    if matches!(app.screen, Screen::Menu) {
        input::refresh_pods(&mut app, runner);
    }

    let result = loop {
        app.poll_forward();
        host.draw(&app)?;

        if !event::poll(POLL_INTERVAL)? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if input::handle_event(&mut app, &mut host, runner, key)? == ControlFlow::Exit {
                    break Ok(());
                }
            }
            Event::Paste(text) => input::handle_paste(&mut app, &text),
            _ => {}
        }
    };

    app.stop_forward();
    result
}

#[cfg(test)]
mod tests {
    use super::input::{
        finish_installation, handle_event, handle_key, handle_paste, ControlFlow, KeyError, UiHost,
    };
    use super::state::{
        App, ConfirmUninstallState, CredentialsForm, InitializeField, InstallField, MenuItem,
        ReportState, Screen, Status,
    };
    use super::view;
    use crate::cluster::PodInfo;
    use crate::config::AppPaths;
    use crate::credentials::UserInfo;
    use crate::environment::{self, CheckDetail, CheckItem, CheckResult};
    use crate::error::{Invalid, Result, ThumedError};
    use crate::i18n::Lang;
    use crate::runner::fake::FakeRunner;
    use crate::tools::SetupStep;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::text::Line;
    use ratatui::Terminal;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn unique_paths(name: &str) -> AppPaths {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("thumed_{}_{}_{}", name, std::process::id(), id));
        AppPaths::new(dir.clone(), dir.join("kubeconfig"))
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    struct TestHost {
        terminal: Terminal<TestBackend>,
        pub progress_frames: Vec<String>,
        pub suspended_count: usize,
        pub flushed_count: usize,
        pub fail_flush: bool,
    }

    impl TestHost {
        fn new(width: u16, height: u16) -> Self {
            Self {
                terminal: Terminal::new(TestBackend::new(width, height)).unwrap(),
                progress_frames: Vec::new(),
                suspended_count: 0,
                flushed_count: 0,
                fail_flush: false,
            }
        }

        fn screen_text(&self) -> String {
            buffer_text(&self.terminal)
        }

        fn render(&mut self, app: &App) -> String {
            self.draw(app).unwrap();
            self.screen_text()
        }

        /// Join wrapped interior panel text by stripping box borders and
        /// collapsing line breaks/whitespace, so assertions on wrapped error
        /// strings remain reliable across terminal widths.
        fn render_unwrapped(&mut self, app: &App) -> String {
            self.render(app)
                .lines()
                .map(|line| line.trim_matches(|c| c == ' ' || c == '│'))
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        }
    }

    impl UiHost for TestHost {
        fn draw(&mut self, app: &App) -> io::Result<()> {
            self.terminal.draw(|frame| view::draw(frame, app))?;
            Ok(())
        }

        fn draw_check_progress(
            &mut self,
            app: &App,
            report: &[CheckResult],
            active: (CheckItem, SetupStep),
        ) -> io::Result<()> {
            self.terminal
                .draw(|frame| view::draw_check_progress(frame, app, report, active))?;
            self.progress_frames.push(self.screen_text());
            Ok(())
        }

        fn frame_area(&mut self) -> Rect {
            self.terminal.backend().buffer().area
        }

        fn flush_queued_input(&mut self) -> io::Result<()> {
            self.flushed_count += 1;
            if self.fail_flush {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "simulated stdin drain failure",
                ));
            }
            Ok(())
        }

        fn suspend<T>(&mut self, action: impl FnOnce() -> Result<T>) -> io::Result<Result<T>> {
            self.suspended_count += 1;
            Ok(action())
        }
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let width = terminal.backend().buffer().area.width as usize;
        let mut text = String::new();
        for row in terminal.backend().buffer().content.chunks(width) {
            let mut column = 0;
            while column < row.len() {
                let symbol = row[column].symbol();
                text.push_str(symbol);
                // Wide CJK glyphs occupy two cells; the second is only padding.
                column += Line::from(symbol).width().max(1);
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn first_launch_prompts_until_initialization_succeeds() {
        let paths = unique_paths("first_launch");
        let app = App::new(paths.clone());
        assert!(matches!(app.screen, Screen::Initialize(_)));
        assert_eq!(app.lang, Lang::Zh);

        let mut host = TestHost::new(120, 36);
        let text = host.render(&app);
        assert!(text.contains(Lang::Zh.t().initialize_hint));
        assert!(text.contains("Test1234"));
        assert!(text.contains(&paths.kubeconfig().display().to_string()));

        let report = CheckItem::ALL
            .into_iter()
            .map(|item| CheckResult::new(item, Ok(CheckDetail::Text(String::new()))))
            .collect::<Vec<_>>();
        environment::record_initialization(&paths, &report).unwrap();
        std::fs::write(paths.kubeconfig(), "apiVersion: v1\n").unwrap();
        assert!(matches!(App::new(paths.clone()).screen, Screen::Menu));
        std::fs::remove_dir_all(paths.config_dir()).unwrap();
    }

    #[test]
    fn first_launch_password_can_be_edited_and_shows_errors() {
        let mut app = App::new(unique_paths("pw_edit"));
        let mut host = TestHost::new(100, 36);
        let runner = FakeRunner::failing_all("unused");

        // When kubeconfig does not exist yet, focus starts on ConfigZip; Tab moves to Password.
        let Screen::Initialize(state) = &app.screen else {
            panic!("expected Initialize screen");
        };
        assert_eq!(state.focused, InitializeField::ConfigZip);
        handle_key(&mut app, &mut host, &runner, key(KeyCode::Tab)).unwrap();
        let Screen::Initialize(state) = &app.screen else {
            panic!("expected Initialize screen");
        };
        assert_eq!(state.focused, InitializeField::Password);

        // Ctrl+V must not insert characters into the password field.
        handle_key(
            &mut app,
            &mut host,
            &runner,
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
        )
        .unwrap();
        let Screen::Initialize(state) = &app.screen else {
            panic!("expected Initialize screen");
        };
        assert_eq!(state.password, "Test1234");
        assert!(!state.edited);

        handle_key(&mut app, &mut host, &runner, key(KeyCode::Char('x'))).unwrap();
        let Screen::Initialize(state) = &app.screen else {
            panic!("expected Initialize screen");
        };
        assert_eq!(state.password, "Test1234x");
        assert!(state.edited);

        handle_key(&mut app, &mut host, &runner, key(KeyCode::Backspace)).unwrap();
        let Screen::Initialize(state) = &app.screen else {
            panic!("expected Initialize screen");
        };
        assert_eq!(state.password, "Test1234");

        handle_key(&mut app, &mut host, &runner, key(KeyCode::Delete)).unwrap();
        let Screen::Initialize(state) = &app.screen else {
            panic!("expected Initialize screen");
        };
        assert_eq!(state.password, "");

        let err = handle_key(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap_err();
        let KeyError::App(err) = err else {
            panic!("expected operational validation error");
        };
        assert!(matches!(
            err,
            ThumedError::Invalid(Invalid::SavedCredentials)
        ));
        app.status = Status::Error(err);
        assert!(host
            .render(&app)
            .contains(Lang::Zh.t().invalid_saved_credentials));
    }

    fn write_sample_kube_zip(path: &std::path::Path, key_bytes: &[u8]) {
        use std::io::Write;
        use zip::write::SimpleFileOptions;
        use zip::{CompressionMethod, ZipWriter};

        let file = std::fs::File::create(path).unwrap();
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let config = r#"apiVersion: v1
clusters:
- cluster:
    certificate-authority: student01/ca.crt
    server: https://166.111.153.65:6443
  name: med.thu
contexts:
- context:
    cluster: med.thu
    namespace: lanxlab-student01
    user: student01
  name: student01@med.thu
current-context: student01@med.thu
kind: Config
preferences: {}
users:
- name: student01
  user:
    client-certificate: student01/student01.crt
    client-key: student01/student01.key
"#;
        for (name, bytes) in [
            ("out/student01/ca.crt", b"SYNTHETIC-CA".as_slice()),
            ("out/student01/student01.crt", b"SYNTHETIC-CERT".as_slice()),
            ("out/student01/student01.key", key_bytes),
            ("out/student01/config", config.as_bytes()),
        ] {
            writer.start_file(name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn initialize_imports_zip_via_paste_and_displays_backup_in_report() {
        let paths = unique_paths("zip_import_tui");
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let zip_path = paths.config_dir().join("student01_20260425.zip");
        write_sample_kube_zip(&zip_path, b"KEY-V1");

        let runner = FakeRunner::new(|spec| {
            let cmd = spec.display_command();
            if cmd == "kubectl version --client" {
                Ok("Client Version: v1.31.0\n".into())
            } else if cmd.starts_with("kubectl config view") {
                Ok(
                    "student01@med.thu\nstudent01\nhttps://166.111.153.65:6443\nlanxlab-student01"
                        .into(),
                )
            } else if cmd == "helm version --short" {
                Ok("v3.16.0\n".into())
            } else if cmd.starts_with("kubectl get pods") {
                Ok("lab-med-xyz 1/1 Running 0 8m\n".into())
            } else {
                Ok(String::new())
            }
        });

        // Fresh launch with missing kubeconfig: paste quoted path with trailing newline.
        let mut app = App::new(paths.clone());
        let mut host = TestHost::new(120, 40);
        handle_paste(&mut app, &format!("\"{}\"\n", zip_path.display()));
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();

        assert!(paths.kubeconfig().is_file());
        assert!(matches!(app.screen, Screen::Report(_)));
        assert_eq!(app.pods.len(), 1);
        let written = std::fs::read_to_string(paths.kubeconfig()).unwrap();
        assert!(written.contains("certificate-authority-data:"));
        assert!(written.contains("client-key-data:"));

        // Renewal launch (uninitialized marker removed, kubeconfig exists):
        // focus starts on Password; BackTab switches to ConfigZip, and replacing
        // existing config creates a backup shown in both Zh and En on Report.
        std::fs::remove_file(paths.init_marker()).unwrap();
        let renewal_zip = paths.config_dir().join("student01_renewal.zip");
        write_sample_kube_zip(&renewal_zip, b"KEY-V2");

        let mut app2 = App::new(paths.clone());
        let Screen::Initialize(state) = &app2.screen else {
            panic!("expected Initialize screen");
        };
        assert_eq!(state.focused, InitializeField::Password);

        handle_event(&mut app2, &mut host, &runner, key(KeyCode::BackTab)).unwrap();
        handle_paste(&mut app2, &renewal_zip.display().to_string());
        handle_event(&mut app2, &mut host, &runner, key(KeyCode::Enter)).unwrap();

        assert!(matches!(app2.screen, Screen::Report(_)));
        let report_zh = host.render_unwrapped(&app2);
        assert!(report_zh.contains("已备份旧 config："));
        assert!(report_zh.contains(".bak."));

        app2.toggle_lang();
        let report_en = host.render_unwrapped(&app2);
        assert!(report_en.contains("Backed up previous config:"));

        std::fs::remove_dir_all(paths.config_dir()).unwrap();
    }

    #[test]
    fn initialize_keeps_input_and_shows_error_on_bad_zip() {
        let paths = unique_paths("bad_zip_tui");
        let mut app = App::new(paths.clone());
        let mut host = TestHost::new(100, 36);
        let runner = FakeRunner::failing_all("should not run");

        handle_paste(&mut app, "/nonexistent/path/student.zip");
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();

        assert!(runner.commands.borrow().is_empty());
        let Screen::Initialize(state) = &app.screen else {
            panic!("must remain on Initialize screen after bad zip path");
        };
        assert_eq!(state.config_zip, "/nonexistent/path/student.zip");
        assert!(host
            .render_unwrapped(&app)
            .contains(Lang::Zh.t().invalid_config_source_not_found));

        app.toggle_lang();
        assert!(host
            .render_unwrapped(&app)
            .contains(Lang::En.t().invalid_config_source_not_found));

        handle_event(&mut app, &mut host, &runner, key(KeyCode::Delete)).unwrap();
        let Screen::Initialize(state) = &app.screen else {
            panic!("expected Initialize screen");
        };
        assert!(state.config_zip.is_empty());
    }

    #[test]
    fn reordered_menu_opens_correct_forms() {
        let mut app = App::new(unique_paths("menu_order"));
        let mut host = TestHost::new(100, 36);
        let runner = FakeRunner::failing_all("unused");

        handle_key(&mut app, &mut host, &runner, key(KeyCode::Esc)).unwrap();
        assert_eq!(app.menu_selected, MenuItem::CheckEnv);
        assert!(matches!(app.screen, Screen::Menu));

        app.menu_selected = MenuItem::Install;
        handle_key(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        assert!(matches!(app.screen, Screen::InstallForm(_)));
        let text = host.render(&app);
        assert!(text.contains("CPU 核数（留空默认为 8）"));
        assert!(text.contains("内存（留空默认为 50Gi）"));
        assert_eq!(MenuItem::Credentials.label(Lang::Zh), "更新用户信息");
        assert_eq!(MenuItem::CheckEnv.label(Lang::Zh), "检查环境");
        assert_eq!(MenuItem::CheckEnv.label(Lang::En), "Check environment");
    }

    #[test]
    fn form_ignores_control_modified_characters() {
        let mut app = App::new(unique_paths("form_ctrl"));
        let mut host = TestHost::new(80, 24);
        let runner = FakeRunner::failing_all("unused");
        app.open_install_form();

        handle_key(
            &mut app,
            &mut host,
            &runner,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        )
        .unwrap();
        handle_key(
            &mut app,
            &mut host,
            &runner,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT),
        )
        .unwrap();
        handle_key(&mut app, &mut host, &runner, key(KeyCode::Char('p'))).unwrap();
        let Screen::InstallForm(form) = &app.screen else {
            panic!("expected InstallForm");
        };
        assert_eq!(form.field(InstallField::PodName), "p");
    }

    #[test]
    fn report_and_credential_form_show_plaintext_lecture_credentials() {
        let paths = unique_paths("creds_view");
        let mut app = App::new(paths.clone());
        let mut host = TestHost::new(100, 36);
        let runner = FakeRunner::failing_all("unused");

        let mut info = UserInfo::from_username("student01").unwrap();
        info.context = "lesson".into();
        info.server = "https://fixture.invalid".into();
        info.namespace = "class".into();
        app.screen = Screen::Report(ReportState {
            results: vec![CheckResult::new(
                CheckItem::Credentials,
                Ok(CheckDetail::Account(info)),
            )],
            scroll: 0,
        });
        let text = host.render(&app);
        assert!(text.contains("用户名: student01"));
        assert!(text.contains("密码: Test1234"));
        assert!(text.contains("https://fixture.invalid"));
        assert!(text.contains(&format!("{}: lesson", Lang::Zh.t().context_label)));

        app.toggle_lang();
        assert!(host.render(&app).contains("Password: Test1234"));

        let mut edit_info = UserInfo::from_username("student01").unwrap();
        edit_info.context = "lesson".into();
        edit_info.server = "https://fixture.invalid".into();
        let mut form = CredentialsForm::new(edit_info);
        form.username = "edited".into();
        form.password = "VisiblePassword".into();
        app.screen = Screen::CredentialsForm(form);
        assert!(host.render(&app).contains("VisiblePassword"));

        handle_key(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        assert!(matches!(app.screen, Screen::Menu));
        assert!(paths.credentials_file().is_file());
        std::fs::remove_dir_all(paths.config_dir()).unwrap();
    }

    #[test]
    fn progress_displays_current_substep_and_reports_scroll_safely() {
        let mut app = App::new(unique_paths("report_scroll"));
        let runner = FakeRunner::failing_all("unused");
        let mut host = TestHost::new(100, 36);
        host.draw_check_progress(&app, &[], (CheckItem::Kubectl, SetupStep::DownloadBinary))
            .unwrap();
        let text = host.screen_text();
        assert!(text.contains("[2/6] kubectl — 下载安装包"));
        assert!(text.contains(Lang::Zh.t().check_pending));

        // Scrolling to End on a short viewport must reveal the very last status line.
        let report = CheckItem::ALL
            .into_iter()
            .map(|item| CheckResult::new(item, Ok(CheckDetail::Text("line1\nline2".into()))))
            .collect::<Vec<_>>();
        app.screen = Screen::Report(ReportState {
            results: report,
            scroll: 0,
        });
        app.status = Status::EnvDone;

        let mut small = TestHost::new(60, 14);
        small.draw(&app).unwrap();
        handle_key(&mut app, &mut small, &runner, key(KeyCode::Char('j'))).unwrap();
        let Screen::Report(state) = &app.screen else {
            panic!("expected Report");
        };
        assert_eq!(state.scroll, 1);

        handle_key(&mut app, &mut small, &runner, key(KeyCode::End)).unwrap();
        let end_screen = small.render(&app);
        let rows: Vec<&str> = end_screen.lines().collect();
        // Body spans rows 3..12 (height 14: 3 header, 9 body, 2 footer).
        // Bottom interior row of the bordered report box is row 10 (11 is bottom border).
        assert!(rows[10].contains(Lang::Zh.t().status_env_done));
    }

    #[test]
    fn successful_installation_returns_directly_to_menu() {
        let mut app = App::new(unique_paths("install_ok"));
        let mut host = TestHost::new(100, 36);
        app.open_install_form();
        finish_installation(
            &mut app,
            "lesson1".into(),
            Ok(vec![PodInfo {
                name: "lesson1-abc".into(),
                ready: "1/1".into(),
                status: "Running".into(),
                age: "10s".into(),
            }]),
        );
        assert!(matches!(app.screen, Screen::Menu));
        assert_eq!(
            app.status.text(app.lang).as_deref(),
            Some(Lang::Zh.t().status_installed)
        );
        assert_eq!(app.pods.len(), 1);
        assert_eq!(app.pods[0].name, "lesson1-abc");

        let text = host.render(&app);
        assert!(text.contains("lesson1-abc"));
        assert!(text.contains("[Running 1/1 10s]"));
    }

    #[test]
    fn failed_installation_stays_visible_until_dismissed() {
        let mut app = App::new(unique_paths("install_fail"));
        let mut host = TestHost::new(80, 24);
        let runner = FakeRunner::failing_all("unused");
        finish_installation(
            &mut app,
            "lesson1".into(),
            Err(ThumedError::CommandFailed {
                cmd: "kubectl rollout status deployment/lesson1-med --timeout=120s".into(),
                stderr: "timed out waiting for the condition".into(),
            }),
        );
        let rendered = host.render_unwrapped(&app);
        assert!(rendered.contains("lesson1"));
        assert!(rendered.contains("timed out waiting for the condition"));

        // No background recheck or deletion can be triggered by the result screen.
        for code in [KeyCode::Char('r'), KeyCode::Char('y')] {
            handle_key(&mut app, &mut host, &runner, key(code)).unwrap();
            assert!(matches!(app.screen, Screen::InstallFailed { .. }));
        }
        handle_key(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        assert!(matches!(app.screen, Screen::Menu));
        assert_eq!(app.menu_selected, MenuItem::Install);
    }

    #[test]
    fn uninstall_wait_status_is_visible_until_completion() {
        let mut app = App::new(unique_paths("uninstall_wait"));
        let mut host = TestHost::new(100, 36);
        app.screen = Screen::ConfirmUninstall(ConfirmUninstallState {
            pod_name: "ql1-med-abc".into(),
            release: "ql1".into(),
            uninstalling: true,
        });
        app.status = Status::Uninstalling;

        let text = host.render(&app);
        assert!(text.contains("卸载中"));
        assert!(!text.contains("y 确认"));
    }

    #[test]
    fn menu_text_covers_every_entry_and_shows_selected_detail() {
        assert_eq!(Lang::Zh.t().menu_labels.len(), MenuItem::ALL.len());
        assert_eq!(Lang::En.t().menu_labels.len(), MenuItem::ALL.len());
        assert_eq!(Lang::Zh.t().menu_details.len(), MenuItem::ALL.len());
        assert_eq!(Lang::En.t().menu_details.len(), MenuItem::ALL.len());

        let mut app = App::new(unique_paths("menu_details"));
        let mut host = TestHost::new(100, 36);
        app.screen = Screen::Menu;
        assert!(host
            .render(&app)
            .contains(MenuItem::Install.detail(Lang::Zh)));
        app.menu_selected = MenuItem::Credentials;
        assert!(host
            .render(&app)
            .contains(MenuItem::Credentials.detail(Lang::Zh)));
    }

    #[test]
    fn failed_refresh_keeps_error_visible_and_never_opens_stale_picker() {
        let mut app = App::new(unique_paths("refresh_err"));
        let mut host = TestHost::new(100, 36);
        app.screen = Screen::Menu;
        app.pods = vec![PodInfo::from_name("stale-med-abc")];
        app.menu_selected = MenuItem::Uninstall;

        let runner = FakeRunner::failing_all("connection refused");
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();

        // Must remain on Menu showing the real error, NOT open PodPicker on stale pods.
        assert!(matches!(app.screen, Screen::Menu));
        let rendered = host.render(&app);
        assert!(rendered.contains("connection refused"));

        // Even with an empty pod list, must NOT clobber the error with "No pods."
        app.pods.clear();
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        assert!(matches!(app.screen, Screen::Menu));
        let rendered = host.render(&app);
        assert!(rendered.contains("connection refused"));
        assert!(!rendered.contains("状态：无 Pod。"));

        // At 80x24 with 13 cached pods, the refresh error must STILL be visible.
        app.pods = (1..=13)
            .map(|i| PodInfo::from_name(format!("pod{:02}-med-abc", i)))
            .collect();
        let mut small = TestHost::new(80, 24);
        handle_event(&mut app, &mut small, &runner, key(KeyCode::Enter)).unwrap();
        assert!(matches!(app.screen, Screen::Menu));
        assert!(small.render_unwrapped(&app).contains("connection refused"));
    }

    #[test]
    fn picker_arrow_navigation_clears_typed_number_so_highlighted_pod_is_confirmed() {
        let mut app = App::new(unique_paths("picker_arrows"));
        let mut host = TestHost::new(100, 36);
        app.screen = Screen::Menu;
        app.menu_selected = MenuItem::Uninstall;

        let runner = FakeRunner::new(|spec| {
            let cmd = spec.display_command();
            if cmd.starts_with("kubectl get pods") {
                Ok("alpha-med-111 1/1 Running 0 3m\nbeta-med-222 1/1 Running 0 5m\n".into())
            } else {
                Ok(String::new())
            }
        });

        // Open Uninstall pod picker.
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        assert!(matches!(app.screen, Screen::PodPicker(_)));

        // Type '1' (selects alpha), then press Down (visually highlights beta).
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Char('1'))).unwrap();
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Down)).unwrap();
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();

        // Uninstall confirmation screen MUST display beta-med-222, NOT alpha-med-111.
        assert!(matches!(app.screen, Screen::ConfirmUninstall(_)));
        let rendered = host.render(&app);
        assert!(rendered.contains("beta-med-222"));
        assert!(rendered.contains("Helm release：beta"));
        assert!(!rendered.contains("alpha-med-111"));
    }

    #[test]
    fn failed_uninstall_renders_error_on_confirmation_screen_until_dismissed() {
        let mut app = App::new(unique_paths("uninstall_err"));
        let mut host = TestHost::new(100, 36);
        app.pods = vec![PodInfo::from_name("ql1-med-abc")];
        app.screen = Screen::ConfirmUninstall(ConfirmUninstallState {
            pod_name: "ql1-med-abc".into(),
            release: "ql1".into(),
            uninstalling: false,
        });

        let runner = FakeRunner::new(|spec| {
            let cmd = spec.display_command();
            if cmd.starts_with("helm status") {
                Ok(String::new())
            } else {
                Err(ThumedError::CommandFailed {
                    cmd,
                    stderr: "permission denied deleting release".into(),
                })
            }
        });

        handle_event(&mut app, &mut host, &runner, key(KeyCode::Char('y'))).unwrap();
        assert_eq!(host.flushed_count, 1);
        assert!(matches!(
            app.screen,
            Screen::ConfirmUninstall(ConfirmUninstallState {
                uninstalling: false,
                ..
            })
        ));
        let rendered = host.render_unwrapped(&app);
        assert!(rendered.contains("ql1-med-abc"));
        assert!(rendered.contains("permission denied deleting release"));
        assert!(rendered.contains("y 确认"));

        // Pressing Esc dismisses back to Menu.
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Esc)).unwrap();
        assert!(matches!(app.screen, Screen::Menu));
    }

    #[test]
    fn uninstall_success_refreshes_and_surfaces_refresh_failure_honestly() {
        let mut app = App::new(unique_paths("uninstall_ok"));
        let mut host = TestHost::new(120, 36);
        app.pods = vec![
            PodInfo::from_name("ql1-med-abc"),
            PodInfo::from_name("ql2-med-def"),
        ];
        app.screen = Screen::ConfirmUninstall(ConfirmUninstallState {
            pod_name: "ql1-med-abc".into(),
            release: "ql1".into(),
            uninstalling: false,
        });

        let runner = FakeRunner::new(|spec| {
            let cmd = spec.display_command();
            if cmd.starts_with("kubectl get pods") {
                Ok("ql2-med-def 1/1 Running 0 9m\n".into())
            } else {
                Ok(String::new())
            }
        });

        handle_event(&mut app, &mut host, &runner, key(KeyCode::Char('y'))).unwrap();
        assert!(matches!(app.screen, Screen::Menu));
        assert_eq!(app.pods.len(), 1);
        assert_eq!(app.pods[0].name, "ql2-med-def");
        let rendered = host.render_unwrapped(&app);
        assert!(rendered.contains("已卸载 ql1-med-abc（release ql1）；列表已刷新。"));

        // When helm uninstall succeeds but post-uninstall refresh fails, leave
        // ConfirmUninstall and surface the refresh error without claiming refreshed.
        app.screen = Screen::ConfirmUninstall(ConfirmUninstallState {
            pod_name: "ql2-med-def".into(),
            release: "ql2".into(),
            uninstalling: false,
        });
        let failing_refresh = FakeRunner::new(|spec| {
            let cmd = spec.display_command();
            if cmd.starts_with("kubectl get pods") {
                Err(ThumedError::CommandFailed {
                    cmd,
                    stderr: "refresh network blip".into(),
                })
            } else {
                Ok(String::new())
            }
        });
        handle_event(
            &mut app,
            &mut host,
            &failing_refresh,
            key(KeyCode::Char('y')),
        )
        .unwrap();
        assert!(matches!(app.screen, Screen::Menu));
        assert!(app.pods.is_empty());
        let rendered = host.render_unwrapped(&app);
        assert!(rendered.contains("refresh network blip"));
        assert!(!rendered.contains("列表已刷新"));
    }

    #[test]
    fn install_form_submits_and_refreshes_pods_on_rollout_timeout() {
        let mut app = App::new(unique_paths("install_e2e"));
        let mut host = TestHost::new(100, 36);
        app.open_install_form();

        let runner = FakeRunner::new(|spec| {
            let cmd = spec.display_command();
            if cmd.starts_with("kubectl config view") {
                Ok("lesson\nstudent01\nhttps://fixture.invalid\nclass".into())
            } else if cmd.starts_with("kubectl rollout status") {
                Err(ThumedError::CommandFailed {
                    cmd,
                    stderr: "rollout timed out".into(),
                })
            } else if cmd.starts_with("kubectl get pods") {
                Ok("newpod-med-xyz 0/1 Pending 0 2m\n".into())
            } else {
                Ok(String::new())
            }
        });

        for ch in "newpod".chars() {
            handle_event(&mut app, &mut host, &runner, key(KeyCode::Char(ch))).unwrap();
        }
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        assert_eq!(host.flushed_count, 1);
        assert!(matches!(app.screen, Screen::InstallFailed { .. }));
        // Timeout still refreshed app.pods using a bounded request timeout.
        assert_eq!(app.pods.len(), 1);
        assert_eq!(app.pods[0].name, "newpod-med-xyz");
        assert!(runner
            .commands
            .borrow()
            .iter()
            .any(|spec| spec.display_command().contains("--request-timeout=5s")));
        let rendered = host.render_unwrapped(&app);
        assert!(rendered.contains("rollout timed out"));
        assert!(rendered.contains("newpod-med-xyz (Pending, 0/1)"));
    }

    #[test]
    fn host_io_error_after_install_propagates_instead_of_leaving_form_busy() {
        let mut app = App::new(unique_paths("host_io_fail"));
        let mut host = TestHost::new(100, 36);
        host.fail_flush = true;
        app.open_install_form();

        let runner = FakeRunner::new(|spec| {
            let cmd = spec.display_command();
            if cmd.starts_with("kubectl config view") {
                Ok("lesson\nstudent01\nhttps://fixture.invalid\nclass".into())
            } else if cmd.starts_with("kubectl get pods") {
                Ok("pod01-med-abc 1/1 Running 0 1s\n".into())
            } else {
                Ok(String::new())
            }
        });

        for ch in "pod01".chars() {
            handle_event(&mut app, &mut host, &runner, key(KeyCode::Char(ch))).unwrap();
        }
        let err = handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn forwarding_opens_browser_and_surfaces_unexpected_exit() {
        let paths = unique_paths("forwarding");
        let mut app = App::new(paths.clone());
        let mut host = TestHost::new(100, 36);
        app.screen = Screen::Menu;
        app.menu_selected = MenuItem::Forward;

        let runner = FakeRunner::new(|spec| {
            let cmd = spec.display_command();
            if cmd.starts_with("kubectl get pods") {
                Ok("study-med-abc 1/1 Running 0 1m\n".into())
            } else if cmd.starts_with("kubectl config view") {
                Ok("lesson\nstudent01\nhttps://fixture.invalid\nclass".into())
            } else {
                Ok(String::new())
            }
        });

        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        assert!(matches!(app.screen, Screen::Forwarding(_)));

        // Before kubectl confirms it owns port 8787, show starting state and
        // keep 'o' disabled so an occupied port cannot open an unrelated service.
        let starting = host.render(&app);
        assert!(starting.contains("study-med-abc"));
        assert!(starting.contains("正在启动端口 8787 转发"));
        assert!(!starting.contains("o 打开浏览器"));
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Char('o'))).unwrap();
        assert!(runner.opened_urls.borrow().is_empty());

        // Simulate occupied port: child exits before ever becoming ready.
        let occupied = runner.latest_forward().unwrap();
        occupied.fail_with("bind: address already in use");
        app.poll_forward();
        assert!(matches!(app.screen, Screen::Menu));
        assert!(runner.opened_urls.borrow().is_empty());
        assert!(host.render(&app).contains("bind: address already in use"));

        // Start a fresh session and mark it ready once kubectl binds the port.
        app.menu_selected = MenuItem::Forward;
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        let ready_handle = runner.latest_forward().unwrap();
        ready_handle.set_ready();
        let rendered = host.render(&app);
        assert!(rendered.contains("study-med-abc"));
        assert!(rendered.contains("http://localhost:8787"));
        assert!(rendered.contains("student01"));
        assert!(rendered.contains("o 打开浏览器"));

        // Open browser with 'o' once ready.
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Char('o'))).unwrap();
        assert_eq!(
            runner.opened_urls.borrow().as_slice(),
            &["http://localhost:8787"]
        );
        assert!(host
            .render(&app)
            .contains(Lang::Zh.t().status_browser_opened));

        let spawned = runner.spawned_forwards.borrow();
        assert_eq!(spawned.len(), 2);
        assert_eq!(spawned[1].program, "kubectl");
        assert_eq!(spawned[1].pod_name, "study-med-abc");
        assert_eq!(spawned[1].port, 8787);
        drop(spawned);

        // Browser launch failure stays on Forwarding and displays the error.
        runner.set_open_url_error("no browser found");
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Char('o'))).unwrap();
        assert!(matches!(app.screen, Screen::Forwarding(_)));
        assert!(host.render_unwrapped(&app).contains("no browser found"));

        // Simulate port-forward dying unexpectedly.
        ready_handle.fail_with("lost connection to pod");
        app.poll_forward();
        assert!(matches!(app.screen, Screen::Menu));
        let rendered = host.render(&app);
        assert!(rendered.contains("lost connection to pod"));

        // Starting another forwarding session gets a fresh handle and stops cleanly on Esc.
        app.menu_selected = MenuItem::Forward;
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        let third = runner.latest_forward().unwrap();
        assert!(!third.was_stopped());
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Esc)).unwrap();
        assert!(third.was_stopped());
        assert!(matches!(app.screen, Screen::Menu));
        assert!(host
            .render(&app)
            .contains(Lang::Zh.t().status_forward_stopped));
    }

    #[test]
    fn check_env_populates_pods_and_renders_header_and_footer_during_progress() {
        let paths = unique_paths("check_env_flow");
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(paths.kubeconfig(), "apiVersion: v1\n").unwrap();

        let mut app = App::new(paths.clone());
        let mut host = TestHost::new(100, 36);
        let runner = FakeRunner::new(|spec| {
            let cmd = spec.display_command();
            if cmd == "kubectl version --client" {
                Ok("Client Version: v1.31.0\n".into())
            } else if cmd.starts_with("kubectl config view") {
                Ok("lesson\nstudent01\nhttps://fixture.invalid\nclass".into())
            } else if cmd == "helm version --short" {
                Ok("v3.16.0\n".into())
            } else if cmd.starts_with("kubectl get pods") {
                Ok("lab-med-xyz 1/1 Running 0 8m\n".into())
            } else {
                Ok(String::new())
            }
        });

        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        assert!(!host.progress_frames.is_empty());
        assert!(host.progress_frames[0].contains("THU-Med Cluster Helper"));
        assert!(matches!(app.screen, Screen::Report(_)));
        assert_eq!(app.pods.len(), 1);
        assert_eq!(app.pods[0].name, "lab-med-xyz");

        // Returning to Menu immediately displays the discovered pod.
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        assert!(matches!(app.screen, Screen::Menu));
        assert!(host.render(&app).contains("lab-med-xyz"));

        std::fs::remove_dir_all(paths.config_dir()).unwrap();
    }

    #[test]
    fn ctrl_c_exits_from_any_screen_including_caps_lock() {
        let mut app = App::new(unique_paths("ctrl_c"));
        let mut host = TestHost::new(80, 24);
        let runner = FakeRunner::failing_all("unused");

        assert_eq!(
            handle_event(
                &mut app,
                &mut host,
                &runner,
                KeyEvent::new(KeyCode::Char('C'), KeyModifiers::CONTROL),
            )
            .unwrap(),
            ControlFlow::Exit
        );
    }

    #[test]
    fn login_suspends_terminal_and_returns_to_menu() {
        let mut app = App::new(unique_paths("login_suspend"));
        let mut host = TestHost::new(100, 36);
        app.screen = Screen::Menu;
        app.menu_selected = MenuItem::Login;

        let runner = FakeRunner::new(|_| Ok("dev-med-123 1/1 Running 0 2m\n".into()));
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();

        assert_eq!(host.suspended_count, 1);
        assert_eq!(runner.interactive_calls.borrow().len(), 1);
        assert!(matches!(app.screen, Screen::Menu));
        assert!(host.render(&app).contains(Lang::Zh.t().status_login_ended));

        // Interactive exec failure still returns to Menu and surfaces the error.
        runner.set_interactive_error("exit status: 1");
        app.menu_selected = MenuItem::Login;
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        handle_event(&mut app, &mut host, &runner, key(KeyCode::Enter)).unwrap();
        assert_eq!(host.suspended_count, 2);
        assert!(matches!(app.screen, Screen::Menu));
        assert!(host.render_unwrapped(&app).contains("exit status: 1"));
    }
}
