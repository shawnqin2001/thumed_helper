use crate::cluster::PodInfo;
use crate::config;
use crate::environment::{CheckDetail, CheckItem, CheckResult};
use crate::error::{Invalid, ThumedError};
use crate::i18n::{check_name, error_text, fill, setup_step_name};
use crate::tools::SetupStep;
use crate::tui::state::{
    App, ConfirmUninstallState, CredentialField, CredentialsForm, ForwardingState, InitializeField,
    InitializeState, InstallField, InstallForm, MenuItem, PodPickerState, Screen, MAX_PODS_SHOWN,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

struct LayoutAreas {
    header: Rect,
    body: Rect,
    footer: Rect,
}

fn split_layout(area: Rect) -> LayoutAreas {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(2),
        ])
        .split(area);
    LayoutAreas {
        header: chunks[0],
        body: chunks[1],
        footer: chunks[2],
    }
}

pub fn body_area(frame_area: Rect) -> Rect {
    split_layout(frame_area).body
}

pub fn draw(frame: &mut Frame, app: &App) {
    let areas = split_layout(frame.area());
    draw_header(frame, areas.header, app);

    match &app.screen {
        Screen::Initialize(state) => draw_initialize(frame, areas.body, app, state),
        Screen::Menu => draw_menu(frame, areas.body, app),
        Screen::InstallFailed { release, error } => {
            draw_install_failure(frame, areas.body, app, release, error)
        }
        Screen::Report(state) => {
            draw_report(frame, areas.body, app, &state.results, None, state.scroll)
        }
        Screen::PodPicker(state) => draw_pod_picker(frame, areas.body, app, state),
        Screen::InstallForm(form) => draw_install_form(frame, areas.body, app, form),
        Screen::CredentialsForm(form) => draw_credentials_form(frame, areas.body, app, form),
        Screen::ConfirmUninstall(state) => {
            draw_uninstall_confirmation(frame, areas.body, app, state)
        }
        Screen::Forwarding(state) => draw_forwarding(frame, areas.body, app, state),
    }

    draw_footer(frame, areas.footer, app, false);
}

/// Render live environment check progress inside the standard header/footer frame
/// so the layout never jumps when checks finish.
pub fn draw_check_progress(
    frame: &mut Frame,
    app: &App,
    report: &[CheckResult],
    active: (CheckItem, SetupStep),
) {
    let areas = split_layout(frame.area());
    draw_header(frame, areas.header, app);
    draw_report(frame, areas.body, app, report, Some(active), 0);
    draw_footer(frame, areas.footer, app, true);
}

fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            format!(" {} ", config::APP_NAME),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" {}", app.lang.t().version)),
        Span::styled(
            format!("   [F2 {}]", app.lang.name()),
            Style::default().fg(Color::DarkGray),
        ),
    ]))
    .block(Block::default().borders(Borders::BOTTOM));
    frame.render_widget(header, area);
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &App, checking: bool) {
    let t = app.lang.t();
    let footer = if checking {
        t.check_running
    } else {
        match &app.screen {
            Screen::Initialize(_) => t.footer_initialize,
            Screen::InstallFailed { .. } => t.footer_install_result,
            Screen::InstallForm(form) if form.phase.is_busy() => t.footer_install_wait,
            Screen::InstallForm(_) | Screen::CredentialsForm(_) => t.footer_form,
            Screen::Menu => t.footer_menu,
            Screen::Report(_) => t.footer_back,
            Screen::PodPicker(_) => t.footer_picker,
            Screen::ConfirmUninstall(state) if state.uninstalling => t.footer_uninstall_wait,
            Screen::ConfirmUninstall(_) => t.footer_confirm,
            Screen::Forwarding(state) if state.forward.is_ready() => t.footer_forward,
            Screen::Forwarding(_) => t.footer_forward_starting,
        }
    };
    frame.render_widget(
        Paragraph::new(footer)
            .style(Style::default().fg(Color::DarkGray))
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn draw_initialize(frame: &mut Frame, area: Rect, app: &App, state: &InitializeState) {
    let t = app.lang.t();
    let mut lines = vec![
        Line::from(format!(
            "{} {}",
            t.initialize_hint,
            app.paths.kubeconfig().display()
        )),
        Line::from(""),
    ];
    for field in InitializeField::ALL {
        let label = match field {
            InitializeField::ConfigZip => t.initialize_zip,
            InitializeField::Password => t.initialize_password,
        };
        lines.push(format_form_field(
            label,
            state.field(field),
            field == state.focused,
            true,
        ));
    }
    lines.push(Line::from(""));
    lines.push(status_line(app));
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(t.panel_initialize)
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn draw_install_failure(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    release: &str,
    error: &ThumedError,
) {
    let t = app.lang.t();
    let message = error_text(error, app.lang);
    let mut lines = vec![
        Line::from(fill(t.uninstall_release, &[release])),
        Line::from(""),
    ];
    lines.extend(
        message
            .lines()
            .map(|line| Line::styled(line, Style::default().fg(Color::Red))),
    );
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(t.panel_install_failed)
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn draw_menu(frame: &mut Frame, area: Rect, app: &App) {
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(35), Constraint::Percentage(65)])
        .split(area);

    let t = app.lang.t();
    let items = MenuItem::ALL
        .iter()
        .map(|item| ListItem::new(item.label(app.lang)))
        .collect::<Vec<_>>();
    let menu = List::new(items)
        .block(
            Block::default()
                .title(t.panel_actions)
                .borders(Borders::ALL),
        )
        .highlight_style(highlight())
        .highlight_symbol("▶ ");
    let mut menu_state = ListState::default();
    menu_state.select(Some(app.menu_selected.index()));
    frame.render_stateful_widget(menu, columns[0], &mut menu_state);

    let mut details = vec![Line::from(Span::styled(
        app.menu_selected.detail(app.lang),
        Style::default().add_modifier(Modifier::BOLD),
    ))];
    if app.status.text(app.lang).is_some() {
        details.push(Line::from(""));
        details.push(status_line(app));
    }
    details.push(Line::from(""));
    details.push(Line::from(Span::styled(
        t.panel_pods,
        Style::default().fg(Color::Yellow),
    )));
    if app.pods.is_empty() {
        details.push(Line::from(t.no_pods_loaded));
    } else {
        for (index, pod) in app.pods.iter().take(MAX_PODS_SHOWN).enumerate() {
            details.push(format_pod_line(index, pod));
        }
        if app.pods.len() > MAX_PODS_SHOWN {
            details.push(Line::from(fill(
                t.and_more,
                &[&(app.pods.len() - MAX_PODS_SHOWN).to_string()],
            )));
        }
    }
    frame.render_widget(
        Paragraph::new(details)
            .block(
                Block::default()
                    .title(t.panel_details)
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: true }),
        columns[1],
    );
}

fn pod_status_color(status: &str) -> Color {
    match status {
        "Running" | "Completed" | "Succeeded" => Color::Green,
        "Pending" | "ContainerCreating" | "PodInitializing" => Color::Yellow,
        "" => Color::DarkGray,
        _ => Color::Red,
    }
}

fn format_pod_line(index: usize, pod: &PodInfo) -> Line<'static> {
    let mut spans = vec![Span::raw(format!("{:>2}. {}", index + 1, pod.name))];
    if !pod.status.is_empty() {
        spans.push(Span::raw("  ["));
        spans.push(Span::styled(
            pod.status.clone(),
            Style::default().fg(pod_status_color(&pod.status)),
        ));
        if !pod.ready.is_empty() {
            spans.push(Span::styled(
                format!(" {}", pod.ready),
                Style::default().fg(Color::DarkGray),
            ));
        }
        if !pod.age.is_empty() {
            spans.push(Span::styled(
                format!(" {}", pod.age),
                Style::default().fg(Color::DarkGray),
            ));
        }
        spans.push(Span::raw("]"));
    }
    Line::from(spans)
}

pub fn report_max_scroll(paragraph: &Paragraph<'_>, area: Rect) -> u16 {
    // ratatui's `Paragraph::line_count` already includes the attached Block's
    // top/bottom borders, so compare against total `area.height`.
    let inner_width = area.width.saturating_sub(2);
    paragraph
        .line_count(inner_width)
        .saturating_sub(area.height as usize)
        .min(u16::MAX as usize) as u16
}

pub fn report_paragraph(
    app: &App,
    report: &[CheckResult],
    active: Option<(CheckItem, SetupStep)>,
) -> Paragraph<'static> {
    let t = app.lang.t();
    let mut lines = Vec::new();
    if let Some((item, step)) = active {
        let number = CheckItem::ALL.iter().position(|key| *key == item).unwrap() + 1;
        lines.push(Line::styled(
            format!(
                "[{}/{}] {} — {}",
                number,
                CheckItem::ALL.len(),
                check_name(item, app.lang),
                setup_step_name(step, app.lang)
            ),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(""));
    }
    for item in CheckItem::ALL {
        let result = report
            .iter()
            .find(|entry| entry.item == item)
            .map(|entry| &entry.result);
        let (mark, color) = match result {
            Some(Ok(_)) => ("✔", Color::Green),
            Some(Err(ThumedError::Invalid(Invalid::SetupPrerequisite))) => ("-", Color::DarkGray),
            Some(Err(_)) => ("✘", Color::Red),
            None => ("…", Color::Yellow),
        };
        lines.push(Line::styled(
            format!("{} {}", mark, check_name(item, app.lang)),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        let details = match result {
            Some(Ok(CheckDetail::Text(detail))) => detail.clone(),
            Some(Ok(CheckDetail::Kubeconfig { path, backup })) => match backup {
                Some(backup) => format!("{}\n{}", path, fill(t.initialize_backup_note, &[backup])),
                None => path.clone(),
            },
            Some(Ok(CheckDetail::Account(info))) => format!(
                "{}: {}\n{}: {}\n{}: {}\n{}: {}\n{}: {}\n{}",
                t.context_label,
                info.context,
                t.server_label,
                info.server,
                t.namespace_label,
                info.namespace,
                t.credential_labels[0],
                info.user,
                t.credential_labels[1],
                info.password,
                if info.customized {
                    t.account_customized
                } else {
                    t.account_default
                },
            ),
            Some(Ok(CheckDetail::Pods(pods))) => format_report_pods(pods, app.lang),
            Some(Err(error)) => error_text(error, app.lang),
            None => match active {
                Some((key, step)) if key == item => setup_step_name(step, app.lang).to_string(),
                _ => t.check_pending.to_string(),
            },
        };
        for line in details.lines() {
            lines.push(Line::from(format!("  {}", line)));
        }
        lines.push(Line::from(""));
    }
    if active.is_none() {
        lines.push(status_line(app));
    }
    Paragraph::new(lines)
        .block(Block::default().title(t.panel_report).borders(Borders::ALL))
        .wrap(Wrap { trim: false })
}

fn format_report_pods(pods: &[PodInfo], lang: crate::i18n::Lang) -> String {
    let t = lang.t();
    if pods.is_empty() {
        return t.no_pods_loaded.to_string();
    }
    let mut lines = vec![fill(t.status_pods_loaded, &[&pods.len().to_string()])];
    for pod in pods {
        if pod.status.is_empty() {
            lines.push(pod.name.clone());
        } else {
            let mut summary = format!("{} [{}", pod.name, pod.status);
            if !pod.ready.is_empty() {
                summary.push(' ');
                summary.push_str(&pod.ready);
            }
            if !pod.age.is_empty() {
                summary.push(' ');
                summary.push_str(&pod.age);
            }
            summary.push(']');
            lines.push(summary);
        }
    }
    lines.join("\n")
}

pub fn draw_report(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    report: &[CheckResult],
    active: Option<(CheckItem, SetupStep)>,
    scroll: u16,
) {
    let paragraph = report_paragraph(app, report, active);
    let max = report_max_scroll(&paragraph, area);
    let effective_scroll = if active.is_some() { 0 } else { scroll.min(max) };
    frame.render_widget(paragraph.scroll((effective_scroll, 0)), area);
}

fn draw_pod_picker(frame: &mut Frame, area: Rect, app: &App, state: &PodPickerState) {
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(2)])
        .split(area);
    let items = app
        .pods
        .iter()
        .enumerate()
        .map(|(index, pod)| ListItem::new(format_pod_line(index, pod)))
        .collect::<Vec<_>>();
    let title = if state.number_input.is_empty() {
        state.action.title(app.lang).to_string()
    } else {
        format!(
            "{} — {}: {}",
            state.action.title(app.lang),
            app.lang.t().picker_number,
            state.number_input
        )
    };
    let list = List::new(items)
        .block(Block::default().title(title).borders(Borders::ALL))
        .highlight_style(highlight())
        .highlight_symbol("▶ ");
    let mut list_state = ListState::default();
    if !app.pods.is_empty() {
        list_state.select(Some(state.selected.min(app.pods.len() - 1)));
    }
    frame.render_stateful_widget(list, sections[0], &mut list_state);
    frame.render_widget(
        Paragraph::new(status_line(app)).wrap(Wrap { trim: true }),
        sections[1],
    );
}

fn draw_install_form(frame: &mut Frame, area: Rect, app: &App, form: &InstallForm) {
    let t = app.lang.t();
    let waiting = form.phase.is_busy();
    let mut lines = Vec::new();
    if waiting {
        lines.push(Line::from(t.footer_install_wait));
        lines.push(Line::from(""));
    }
    for field in InstallField::ALL {
        let label = t.install_labels[field.index()];
        let value = form.field(field);
        let selected = field == form.focused;
        lines.push(format_form_field(label, value, selected, !waiting));
    }
    lines.push(Line::from(""));
    lines.push(status_line(app));
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(t.title_install)
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn draw_credentials_form(frame: &mut Frame, area: Rect, app: &App, form: &CredentialsForm) {
    let t = app.lang.t();
    let mut lines = vec![
        Line::from(t.credentials_hint),
        Line::from(""),
        Line::from(format!("{}: {}", t.context_label, form.info.context)),
        Line::from(format!("{}: {}", t.server_label, form.info.server)),
        Line::from(""),
    ];
    for field in CredentialField::ALL {
        let label = t.credential_labels[field.index()];
        let value = form.field(field);
        let selected = field == form.focused;
        lines.push(format_form_field(label, value, selected, true));
    }
    lines.push(Line::from(""));
    lines.push(status_line(app));
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(t.title_credentials)
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn format_form_field(label: &str, value: &str, selected: bool, show_cursor: bool) -> Line<'static> {
    let cursor = if selected && show_cursor { "▏" } else { "" };
    Line::from(Span::styled(
        format!(
            "{} {}: {}{}",
            if selected { "▶" } else { " " },
            label,
            value,
            cursor
        ),
        if selected {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        },
    ))
}

fn draw_forwarding(frame: &mut Frame, area: Rect, app: &App, state: &ForwardingState) {
    let t = app.lang.t();
    let port = config::FORWARD_PORT.to_string();
    let ready = state.forward.is_ready();
    let headline = if ready {
        Line::from(Span::styled(
            fill(t.forward_running, &[&state.pod_name, &port]),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ))
    } else {
        Line::from(Span::styled(
            fill(t.forward_starting, &[&state.pod_name, &port]),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
    };
    let mut lines = vec![
        headline,
        Line::from(""),
        Line::from(fill(t.forward_url, &[&port])),
    ];
    if let Some((user, password)) = &state.credentials {
        lines.push(Line::from(""));
        lines.push(Line::from(format!("{}: {}", t.credential_labels[0], user)));
        lines.push(Line::from(format!(
            "{}: {}",
            t.credential_labels[1], password
        )));
    }
    lines.push(Line::from(""));
    lines.push(status_line(app));
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(t.panel_forward)
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn draw_uninstall_confirmation(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    state: &ConfirmUninstallState,
) {
    let t = app.lang.t();
    let mut lines = vec![
        Line::from(Span::styled(
            t.uninstall_warning,
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(fill(t.uninstall_pod, &[&state.pod_name])),
        Line::from(fill(t.uninstall_release, &[&state.release])),
    ];
    if app.status.text(app.lang).is_some() {
        lines.push(Line::from(""));
        lines.push(status_line(app));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(t.panel_confirm)
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn highlight() -> Style {
    Style::default()
        .bg(Color::Blue)
        .fg(Color::White)
        .add_modifier(Modifier::BOLD)
}

fn status_line(app: &App) -> Line<'static> {
    let Some(text) = app.status.text(app.lang) else {
        return Line::default();
    };
    Line::from(vec![
        Span::styled(
            app.lang.t().status_label,
            Style::default().fg(Color::Yellow),
        ),
        Span::raw(text),
    ])
}
