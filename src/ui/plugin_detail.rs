use std::io::{self, Write};

use super::{
    footer_start_row, rule_line,
    terminal_text::{clip, one_line, wrap_line},
    App, Color, Role,
};

struct Line {
    text: String,
    color: Color,
    bold: bool,
}

#[derive(Default)]
struct Body {
    lines: Vec<Line>,
    selected_row: Option<usize>,
    selected_label: Option<String>,
    logs_available: bool,
    unavailable: Option<&'static str>,
}

impl Body {
    fn push(&mut self, text: impl Into<String>) {
        self.push_color(text, Color::Plain);
    }

    fn push_color(&mut self, text: impl Into<String>, color: Color) {
        self.push_styled(text, color, false);
    }

    fn push_styled(&mut self, text: impl Into<String>, color: Color, bold: bool) {
        self.lines.push(Line {
            text: text.into(),
            color,
            bold,
        });
    }

    fn push_wrapped(&mut self, text: &str, width: usize) {
        self.push_wrapped_color(text, width, Color::Plain);
    }

    fn push_wrapped_color(&mut self, text: &str, width: usize, color: Color) {
        if text.is_empty() {
            return;
        }
        for line in wrap_line(&one_line(text), width) {
            self.push_color(line, color);
        }
    }

    fn offset(&self, requested: usize, visible: usize) -> usize {
        requested.min(self.lines.len().saturating_sub(visible))
    }
}

fn push_trust(body: &mut Body, report: &crate::plugin_trust::Report, width: usize) {
    body.push("");
    body.push_styled("Plugin provenance", Color::Plain, true);
    for fact in report.lines() {
        body.push_wrapped(&fact, width);
    }
}

fn body(app: &App, width: u16) -> Body {
    let mut body = Body::default();
    let Some(idx) = app.detail_of else {
        return body;
    };
    let Some(row) = app.rows.get(idx) else {
        return body;
    };

    let text_width = usize::from(width).saturating_sub(2).max(1);
    let detail = row.plugin_detail();
    if row.installed.is_some() && detail.is_none() {
        body.push_color("Installation · Unknown", app.theme.color(Role::Warning));
        if let Some(problem) = row.trust.bundle_problem() {
            body.push_wrapped(problem, text_width);
            body.push_wrapped(
                "Manifest, actions, compatibility, and logs are unavailable here.",
                text_width,
            );
        } else {
            body.push_wrapped(
                "The installed record cannot be attributed to this entry. Manifest, actions, compatibility, and logs are unavailable here.",
                text_width,
            );
        }
        push_trust(&mut body, &row.trust, text_width);
        return body;
    }
    let (status, role) = match (row.installed.is_some(), row.enabled) {
        (false, _) => ("Not installed", Role::Warning),
        (true, Some(true)) => ("Installed · enabled", Role::Success),
        (true, Some(false)) => ("Installed · disabled", Role::Accent),
        (true, None) => ("Installed", Role::Success),
    };
    body.push_color(status, app.theme.color(role));
    if let Some(warning) = row.herdr_warning {
        body.push_wrapped_color(
            &format!(
                "Requires Herdr {} · running {}",
                warning.required, warning.running
            ),
            text_width,
            app.theme.color(Role::Warning),
        );
    }
    body.push("");

    let Some(detail) = detail else {
        if let Some(problem) = row.trust.bundle_problem() {
            body.push_wrapped_color(problem, text_width, app.theme.color(Role::Warning));
        }
        body.push_wrapped(
            "Esc returns to the list. Press i there to install.",
            text_width,
        );
        push_trust(&mut body, &row.trust, text_width);
        return body;
    };

    if app.provenance_scroll.is_some() {
        push_trust(&mut body, &row.trust, text_width);
        return body;
    }

    let items = App::bindable(detail);
    let selected = items.get(app.detail_cursor);
    let record = app.operation_record(idx);
    body.logs_available = record.is_ok();
    body.unavailable = match (record, selected) {
        (Err(reason), _) => Some(reason),
        (Ok(record), Some((target, _))) if !record.has_target(target) => {
            Some("Run and bind unavailable · invalid or ambiguous entry ID")
        }
        _ => None,
    };
    if let Some(reason) = body.unavailable {
        body.push_wrapped_color(reason, text_width, app.theme.color(Role::Warning));
        body.push("");
    }

    if !detail.description.is_empty() {
        body.push_wrapped(&detail.description, text_width);
        body.push("");
    }

    if items.is_empty() && detail.events.is_empty() {
        body.push("No actions, panes or events declared.");
    }

    if !items.is_empty() {
        body.push_styled("Actions and panes", Color::Plain, true);
        for (i, (target, label)) in items.iter().enumerate() {
            let selected = i == app.detail_cursor;
            let kind = match target {
                crate::BindTarget::Action(_) => "Action",
                crate::BindTarget::Pane(_) => "Pane",
            };
            let pointer = if selected { ">" } else { " " };
            if selected {
                body.selected_row = Some(body.lines.len());
                body.selected_label = Some(label.clone());
            }
            let short = if width < 28 {
                format!("{pointer} {label}")
            } else {
                format!("{pointer} {kind} · {label}")
            };
            let text = if width >= 70 && label != target.id() {
                let (short, _) = clip(&short, text_width.saturating_sub(25));
                format!("{short} · {}", target.id())
            } else {
                short
            };
            let color = if selected {
                app.theme.color(Role::Accent)
            } else {
                Color::Plain
            };
            body.push_styled(text, color, selected);
        }
        body.push("");
    }

    if !detail.events.is_empty() {
        body.push_styled("Events", Color::Plain, true);
        for event in &detail.events {
            body.push(format!("  {event}"));
        }
        body.push("");
    }

    if let Some((target, _)) = selected.filter(|_| body.unavailable.is_none()) {
        let (kind, command) = crate::bind_toml_fields(target, &detail.plugin_id);
        body.push_styled("Binding preview", Color::Plain, true);
        body.push(format!("  type = \"{kind}\""));
        body.push_wrapped(&format!("  command = \"{command}\""), text_width);
    }
    body
}

fn footer_row(height: u16) -> usize {
    // As with the Manage list, Herdr may reserve the final two terminal rows.
    usize::from(footer_start_row(height)) + usize::from(height >= 3)
}

fn body_window(height: u16) -> (usize, usize) {
    let footer = footer_row(height);
    if height < 9 {
        (2, footer.saturating_sub(2))
    } else {
        (3, footer.saturating_sub(4))
    }
}

pub(super) fn confirm_selection_visible(app: &mut App, width: u16, height: u16) -> bool {
    let (_, visible) = body_window(height);
    if width < 6 || visible == 0 {
        app.flash = Some("Enlarge terminal to show the selected action".to_string());
        return false;
    }
    let body = body(app, width);
    if let Some(reason) = body.unavailable {
        app.flash = Some(reason.into());
        return false;
    }
    let Some(selected) = body.selected_row else {
        app.flash = Some("No actions or panes available".to_string());
        return false;
    };
    let offset = body.offset(app.detail_scroll, visible);
    if (offset..offset + visible).contains(&selected) {
        return true;
    }
    app.detail_scroll = offset.clamp(selected.saturating_sub(visible - 1), selected);
    app.flash = Some("Selection revealed · press the key again".to_string());
    false
}

pub(super) fn reveal_selection(app: &mut App, width: u16, height: u16) {
    let (_, visible) = body_window(height);
    if visible == 0 {
        return;
    }
    let body = body(app, width);
    let Some(selected) = body.selected_row else {
        return;
    };
    let offset = body.offset(app.detail_scroll, visible);
    app.detail_scroll = offset.clamp(selected.saturating_sub(visible - 1), selected);
}

pub(super) fn scroll_page(app: &mut App, width: u16, height: u16, forward: bool) {
    let (_, visible) = body_window(height);
    let step = visible.saturating_sub(1).max(1) as isize;
    scroll_rows(app, width, height, if forward { step } else { -step });
}

pub(super) fn scroll_rows(app: &mut App, width: u16, height: u16, amount: isize) {
    let (_, visible) = body_window(height);
    let body = body(app, width);
    let scroll = app
        .provenance_scroll
        .as_mut()
        .unwrap_or(&mut app.detail_scroll);
    let offset = body.offset(*scroll, visible);
    *scroll = body.offset(offset.saturating_add_signed(amount), visible);
}

pub(super) fn draw(app: &App, out: &mut impl Write, width: u16, height: u16) -> io::Result<()> {
    let Some(row) = app.detail_of.and_then(|idx| app.rows.get(idx)) else {
        return Ok(());
    };
    if width == 0 || height == 0 {
        return Ok(());
    }
    let columns = usize::from(width.saturating_sub(1)).max(1);
    let (start, visible) = body_window(height);
    let body = body(app, width);
    let offset = body.offset(app.provenance_scroll.unwrap_or(app.detail_scroll), visible);
    let selection_visible = body
        .selected_row
        .is_some_and(|index| (offset..offset + visible).contains(&index));
    // A bundle line can contain a local path or credentials. The evidence
    // pane uses only the validated repository shown in its own body.
    let title = if app.provenance_scroll.is_some() || row.plugin_detail().is_none() {
        format!(
            " {}",
            row.trust.repository_label().unwrap_or("Plugin details")
        )
    } else {
        format!(" {}", row.label)
    };
    let (_, title_cells) = clip(&title, columns);
    let summary = if let Some(label) = body.selected_label.as_ref().filter(|_| !selection_visible) {
        let budget = (columns * 2 / 3).max(columns - title_cells);
        clip(&format!(" · Selected: {label}"), budget)
    } else {
        (String::new(), 0)
    };
    let (summary, summary_cells) = summary;
    let (title, _) = clip(&title, columns - summary_cells);
    write!(out, "\x1b[H\x1b[2J\x1b[1m{title}\x1b[0m{summary}")?;
    for (i, line) in body.lines.iter().skip(offset).take(visible).enumerate() {
        let (text, _) = clip(&format!(" {}", line.text), columns);
        let bold = if line.bold { "\x1b[1m" } else { "" };
        write!(
            out,
            "\x1b[{};1H{}{bold}{text}\x1b[0m",
            start + i,
            line.color
        )?;
    }

    let footer_row = footer_row(height);
    if height >= 9 {
        let rule = rule_line(width);
        write!(
            out,
            "\x1b[2;1H\x1b[2m{rule}\x1b[{};1H{rule}\x1b[0m",
            footer_row - 1
        )?;
    }
    if footer_row > 1 {
        write!(out, "\x1b[{footer_row};1H")?;
        let status = if app.awaiting_bind {
            Some((
                "Letter binds to prefix+shift+letter · Esc cancels",
                app.theme.color(Role::Warning),
            ))
        } else {
            app.flash
                .as_deref()
                .map(|message| (message, app.theme.color(Role::Accent)))
        };
        if let Some((message, color)) = status {
            let (footer, _) = clip(message, columns);
            write!(out, "{color}{footer}\x1b[0m")?;
        } else {
            let mut hints = String::from("Esc Back");
            let compact = width < 88;
            hints.push_str(
                match (offset > 0, offset + visible < body.lines.len(), compact) {
                    (true, true, true) => " · Pg↑/↓",
                    (true, false, true) => " · Pg↑",
                    (false, true, true) => " · Pg↓",
                    (true, true, false) => " · PgUp/PgDn Scroll",
                    (true, false, false) => " · PgUp Scroll",
                    (false, true, false) => " · PgDn Scroll",
                    (false, false, _) => "",
                },
            );
            if body.selected_label.is_some() {
                hints.push_str(if body.unavailable.is_some() {
                    " · ↑↓ Select"
                } else if compact {
                    " · ↑↓ Enter b"
                } else {
                    " · ↑/↓ Select · Enter Run · b Bind"
                });
            }
            if row.plugin_detail().is_some() && app.provenance_scroll.is_none() {
                if body.logs_available {
                    hints.push_str(if compact { " · L" } else { " · L Logs" });
                }
                hints.push_str(if compact {
                    " · p Info"
                } else {
                    " · p Provenance"
                });
            }
            let (footer, _) = clip(&hints, columns);
            let primary = if compact { "Enter" } else { "Enter Run" };
            if let Some((before, after)) = footer.split_once(primary).filter(|_| selection_visible)
            {
                write!(out, "{before}\x1b[1m{primary}\x1b[0m{after}")?;
            } else {
                write!(out, "{footer}")?;
            }
        }
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::super::{bundle_read_error, rows, rows_from_bundle, rows_with_herdr_version, Row};
    use super::*;
    use crate::{Installed, Spec};

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    struct ScratchDir(std::path::PathBuf);

    impl ScratchDir {
        fn new() -> Self {
            let path = crate::lock_temp_path(&std::env::temp_dir().join("herdr-lazy-details"));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> App {
        let actions = (0..12)
            .map(|i| format!(r#"{{"id":"example.plugin.action-{i}","title":"Command {i}"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let plugins = crate::parse_plugin_list(&format!(
            r#"{{"result":{{"plugins":[{{
                "plugin_id":"example.plugin","name":"Plugin 界",
                "description":"{}","enabled":false,
                "source":{{"kind":"github","owner":"example","repo":"plugin",
                    "resolved_commit":"{SHA}","installed_unix_ms":123}},
                "actions":[{actions}],"events":[{{"on":"workspace.created"}}]
            }}]}}}}"#,
            "Navigation and workspace setup. ".repeat(3)
        ))
        .unwrap();
        let rows = rows(&[], &plugins);
        App {
            rows,
            detail_of: Some(0),
            ..Default::default()
        }
    }

    fn render(app: &App, width: u16, height: u16) -> String {
        let mut output = Vec::new();
        app.draw(&mut output, width, height).unwrap();
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn incomplete_installation_keeps_details_read_only_at_each_width() {
        let mut app = fixture();
        app.rows[0].detail.as_mut().unwrap().operation = None;
        for width in [50, 110] {
            let frame = render(&app, width, 60);
            assert!(frame.contains("Read-only"));
            assert!(frame.contains("Command 0"));
            assert!(frame.contains(" · p "));
            for hint in ["Enter", "b Bind", " · L", "Binding preview"] {
                assert!(!frame.contains(hint), "{hint} in {frame}");
            }
        }
        assert!(!confirm_selection_visible(&mut app, 110, 60));
        assert!(app.flash.unwrap().contains("installation identity"));
    }

    #[test]
    fn ambiguous_action_preserves_logs_and_unrelated_pane() {
        let plugins = crate::parse_plugin_list(&format!(
            r#"{{"result":{{"plugins":[{{
                "plugin_id":"demo","name":"Demo",
                "source":{{"kind":"github","owner":"org","repo":"demo",
                    "resolved_commit":"{SHA}","installed_unix_ms":123}},
                "actions":[{{"id":"run","title":"First"}},{{"id":"run","title":"Second"}}],
                "panes":[{{"id":"panel","title":"Panel"}}]
            }}]}}}}"#
        ))
        .unwrap();
        let mut app = App {
            rows: rows(&[], &plugins),
            detail_of: Some(0),
            ..App::default()
        };
        let frame = render(&app, 110, 32);
        assert!(frame.contains("ambiguous entry ID"));
        assert!(frame.contains("L Logs"));
        assert!(!frame.contains("Binding preview"));
        assert!(!confirm_selection_visible(&mut app, 110, 32));
        app.flash = None;
        app.detail_cursor = 2;
        assert!(confirm_selection_visible(&mut app, 110, 32));
        let frame = render(&app, 110, 32);
        assert!(frame.contains("Enter Run"));
        assert!(frame.contains("Binding preview"));
    }

    #[test]
    fn detail_description_wraps_whole_graphemes() {
        let mut app = fixture();
        let detail = app.rows[0].detail.as_mut().unwrap();
        detail.description = "x👩‍💻⌚\u{fe0e}☀\u{fe0f}e\u{301}界🇯🇵\tZ".into();
        let frame = render(&app, 5, 24);
        for line in [" x👩‍💻", " ⌚\u{fe0e}☀\u{fe0f}", " e\u{301}界", " 🇯🇵 ", " Z"]
        {
            assert!(frame.contains(&format!(";1H{line}\x1b[0m")), "{frame:?}");
        }
        assert!(!frame.contains('\t'));
        let frame = render(&app, 3, 24);
        assert!(frame.contains(";1H …\x1b[0m"));
        assert!(!frame.contains('💻'));
    }

    #[test]
    fn detail_visual_hierarchy_tracks_the_viewport() {
        let mut app = fixture();
        let initial = render(&app, 40, 9);
        assert!(initial.contains("Pg↓"));
        assert!(!initial.contains("Pg↑"));
        assert!(!initial.contains("\x1b[1mEnter\x1b[0m"));

        app.detail_cursor = 1;
        reveal_selection(&mut app, 40, 9);
        let selected = render(&app, 40, 9);
        assert!(selected.contains("\x1b[1m Actions and panes\x1b[0m"));
        assert!(selected.contains("\x1b[1m > Action · Command 1\x1b[0m"));
        assert!(selected.contains("Pg↑/↓"));
        assert!(selected.contains("\x1b[7;1HEsc Back · Pg↑/↓ · ↑↓ \x1b[1mEnter\x1b[0m b · L"));

        scroll_rows(&mut app, 40, 11, isize::MAX);
        app.rows[0].label = "owner/long-plugin-name".into();
        let end = render(&app, 40, 11);
        assert!(end.contains("Selected: Command 1"));
        assert!(end.contains("Binding preview"));
        assert!(end.contains("Pg↑"));
        assert!(!end.contains("Pg↓"));
        assert!(!end.contains("\x1b[1mEnter\x1b[0m"));
    }

    #[test]
    fn compact_view_keeps_selection_and_scrolls_to_binding_preview() {
        let mut app = fixture();
        app.detail_cursor = 10;
        reveal_selection(&mut app, 40, 10);
        let output = render(&app, 40, 10);
        assert!(output.contains("> Action · Command 10"));
        assert!(output.contains("Pg↑/↓"));
        assert!(output.contains("Enter\x1b[0m b"));
        assert!(output.contains("\x1b[8;1H"));
        assert!(!output.contains("\x1b[9;1H"));
        assert!(!output.contains("Command 0"));
        assert!(!output.contains('\n'));

        let mut scrolled = String::new();
        for _ in 0..5 {
            scroll_page(&mut app, 40, 10, true);
            scrolled.push_str(&render(&app, 40, 10));
        }
        assert!(scrolled.contains("Selected: Command 10"));
        assert!(!scrolled.contains("Plugin provenance"));
        assert!(scrolled.contains("Binding preview"));
        assert_eq!(app.detail_cursor, 10);
    }

    #[test]
    fn lock_wrapping_cannot_change_enter_after_paging_and_resize() {
        for count in 1..=12 {
            let decision = |matching: bool| {
                let mut app = fixture();
                app.rows[0].detail.as_mut().unwrap().actions.truncate(count);
                app.rows[0].detail.as_mut().unwrap().events.clear();
                let lock = format!("example/plugin@{SHA}");
                app.rows[0]
                    .trust
                    .set_lock(matching.then_some(lock.as_str()));
                for _ in 0..3 {
                    scroll_page(&mut app, 50, 12, true);
                }
                confirm_selection_visible(&mut app, 50, 32)
            };
            assert_eq!(decision(false), decision(true), "{count} actions");
        }
    }

    #[test]
    fn provenance_does_not_echo_the_raw_bundle_line_in_the_title() {
        for line in [
            "/private/fixture",
            "example/plugin@/private/fixture",
            "https://credential@example.invalid/repo",
        ] {
            let mut app = fixture();
            app.rows = rows(&[Spec::parse(line)], &[]);
            let frame = render(&app, 120, 30);
            assert!(!frame.contains("private/fixture") && !frame.contains("credential"));
        }
    }

    #[test]
    fn offscreen_selection_requires_another_keypress_before_dispatch() {
        let mut app = fixture();
        app.detail_cursor = 10;
        assert!(!confirm_selection_visible(&mut app, 40, 10));
        assert!(render(&app, 40, 10).contains("> Action · Command 10"));
        assert!(confirm_selection_visible(&mut app, 40, 10));
        assert!(!confirm_selection_visible(&mut app, 40, 3));
    }

    #[test]
    fn detail_shows_source_labelled_evidence_and_unknowns_for_missing_rows() {
        let mut app = fixture();
        let sha = SHA;
        let plugin = Installed {
            plugin_id: "fixture.plugin".into(),
            slug: Some("Example/Plugin".into()),
            source_kind: "github".into(),
            source_scope: crate::plugin_trust::SourceScope::GitHub("example/plugin".into()),
            resolved_commit: Some(sha.into()),
            ..Installed::default()
        };
        let spec = crate::Spec::parse("example/plugin@stable");
        app.rows = super::super::rows(&[spec], &[plugin]);
        app.rows[0]
            .trust
            .set_lock(Some(&format!("example/plugin@{sha}")));
        app.rows[0].herdr_warning = Some(super::super::HerdrVersionWarning {
            required: crate::HerdrVersion::parse("0.10.0").unwrap(),
            running: crate::HerdrVersion::parse("0.9.5").unwrap(),
        });
        app.provenance_scroll = Some(0);
        let wide = render(&app, 120, 24);
        for fact in [
            "Installed · disabled",
            "Requires Herdr 0.10.0 · running 0.9.5",
            "Plugin provenance",
            "Repository · example/plugin (bundle list)",
            "Resolved revision · 0123456789abcdef0123456789abcdef01234567 (installed registry)",
            "Requested ref · stable (bundle list)",
            "Registry revision matches lock",
        ] {
            assert!(wide.contains(fact), "missing {fact}: {wide:?}");
        }
        let narrow = body(&app, 25);
        let text: String = narrow.lines.into_iter().map(|line| line.text).collect();
        assert!(text.contains(sha));

        let spec = crate::Spec::parse("example/missing@v1");
        app.rows = super::super::rows(&[spec], &[]);
        let missing = render(&app, 80, 24);
        assert!(missing.contains("Not installed"));
        assert!(missing.contains("Repository · example/missing (bundle list)"));
        assert!(missing.contains("Requested ref · v1 (bundle list)"));
        assert!(missing.contains("Resolved revision · Unknown"));
        assert!(!missing.contains("Requires Herdr"));
    }

    fn assert_unattributed(spec: &str, plugins: &[Installed]) {
        let mut app = App {
            rows: rows_with_herdr_version(
                &[Spec::parse(spec)],
                plugins,
                &[],
                crate::HerdrVersion::parse("0.9.5"),
            ),
            ..App::default()
        };
        assert_eq!(app.rows[0].enabled, Some(true));
        assert!(app.rows[0].herdr_warning.is_none());
        assert!(app.rows[0].plugin_detail().is_none());
        let list = render(&app, 160, 24);
        assert!(!list.contains("Other manifest description"), "{list:?}");
        assert!(!list.contains("needs herdr"), "{list:?}");
        assert!(!list.contains("Requires newer Herdr"), "{list:?}");
        app.open_logs();
        assert!(app.log_view.is_none());
        assert_eq!(
            app.flash.take().as_deref(),
            Some("Logs unavailable · plugin identity is uncertain")
        );

        app.detail_of = Some(0);
        let frame = render(&app, 120, 24);
        assert!(frame.contains("Installation · Unknown"));
        assert!(frame.contains(&format!("Repository · {spec} (bundle list)")));
        for hidden in [
            "Installed ·",
            "Other manifest description",
            "Other action",
            "Other pane",
            "other.event",
            "Requires Herdr",
            "Other plugin changes",
            "Binding preview",
            "Enter Run",
            "L Logs",
        ] {
            assert!(!frame.contains(hidden), "unexpected {hidden}: {frame:?}");
        }
        assert!(!confirm_selection_visible(&mut app, 120, 24));
        app.flash = None;
        app.run_detail_action();
        app.detail_cursor = 1;
        app.run_detail_action();
        assert!(app.flash.is_none());
        app.bind_selected('t');
        assert!(app.pending_bind.is_none());
        app.open_logs_for(0);
        assert!(app.log_view.is_none());
        assert_eq!(
            app.flash.as_deref(),
            Some("Logs unavailable · plugin identity is uncertain")
        );
    }

    fn registry_source_fixture(id: &str, source_fields: &str) -> Installed {
        crate::parse_plugin_list(&format!(
            r#"{{"result":{{"plugins":[{{
                "plugin_id":"{id}","name":"plugin","description":"Other manifest description",
                "min_herdr_version":"0.10.0",
                "source":{{"resolved_commit":"{SHA}"{source_fields}}},
                "actions":[{{"id":"other.action","title":"Other action"}}],
                "panes":[{{"id":"other.pane","title":"Other pane"}}],
                "events":[{{"on":"other.event"}}]
            }}]}}}}"#
        ))
        .unwrap()
        .pop()
        .unwrap()
    }

    fn registry_fixture(repo: &str, id: &str, fields: &str) -> Installed {
        registry_source_fixture(
            id,
            &format!(r#","kind":"github","owner":"example","repo":"{repo}"{fields}"#),
        )
    }

    #[test]
    fn rejected_bundle_ref_keeps_facts_but_hides_and_blocks_the_payload() {
        let plugin = registry_fixture("plugin", "fixture.plugin", r#","installed_unix_ms":123"#);
        let market = [crate::registry::Entry {
            full_name: "example/plugin".into(),
            pushed_at: "2024-01-02T00:00:00Z".into(),
            ..Default::default()
        }];
        let desired = [Spec::parse("example/plugin@stable@{1}")];
        let mut app = App {
            rows: rows_with_herdr_version(
                &desired,
                &[plugin],
                &market,
                crate::HerdrVersion::parse("0.9.5"),
            ),
            detail_of: Some(0),
            ..App::default()
        };
        let row = &mut app.rows[0];
        row.trust.set_lock(Some(&format!("example/plugin@{SHA}")));
        assert!(row.maintenance.is_some());
        let frame = render(&app, 120, 24);
        for fact in [
            "Requested ref · Invalid suffix (bundle list)",
            "Provenance · GitHub (installed registry)",
            "Installation recorded · 123 Unix ms (installed registry)",
            "Registry revision matches lock",
            "Last push · 2024-01-02",
        ] {
            assert!(frame.contains(fact), "{frame:?}");
        }
        for hidden in [
            "Other manifest description",
            "Other action",
            "Other pane",
            "other.event",
            "Requires Herdr",
            "Binding preview",
            "Enter Run",
            "L Logs",
        ] {
            assert!(!frame.contains(hidden), "unexpected {hidden}: {frame:?}");
        }
        app.run_detail_action();
        assert!(app.flash.is_none());
        app.bind_selected('t');
        assert!(app.pending_bind.is_none());
        app.open_logs_for(0);
        assert!(app.log_view.is_none());
        assert_eq!(
            app.flash.as_deref(),
            Some("Logs unavailable · plugin identity is uncertain")
        );
    }

    fn assert_no_registry_revision(row: &Row) {
        assert!(row
            .trust
            .lines()
            .iter()
            .any(|line| line == "Resolved revision · Unknown"));
    }

    #[test]
    fn child_does_not_get_payload_from_weak_or_competing_registry_claims() {
        let spec = "example/plugin/Tools";
        let root = registry_fixture("plugin", "other-plugin", "");
        let second_root = registry_fixture("plugin", "second-plugin", "");
        let exact = registry_fixture("plugin/Tools", "exact-plugin", "");
        let sibling = registry_fixture("plugin/tools", "other-plugin", "");
        let url_only = registry_source_fixture(
            "other-plugin",
            r#","url":"https://github.com/example/plugin.git""#,
        );
        for candidates in [
            vec![root.clone()],
            vec![second_root, root.clone()],
            vec![root, exact.clone()],
            vec![sibling.clone()],
            vec![exact.clone(), sibling],
            vec![url_only.clone()],
            vec![url_only, exact],
        ] {
            assert_unattributed(spec, &candidates);
        }
    }

    #[test]
    fn a_path_in_source_owner_is_not_a_scoped_claim() {
        let records = crate::parse_plugin_list(
            r#"{"result":{"plugins":[{"plugin_id":"other-plugin","source":{
                "kind":"github","owner":"example/plugin","repo":"Tools"
            }}]}}"#,
        )
        .unwrap();
        assert_unattributed("example/plugin/Tools", &records);
    }

    #[test]
    fn a_present_bad_url_never_falls_back_to_absent() {
        for value in [
            "null".to_string(),
            "42".to_string(),
            r#"{"raw":"https://github.com/example/plugin"}"#.into(),
            r#""not a URL""#.into(),
            format!(r#""https://github.com/example/plugin/{}""#, "x".repeat(320)),
        ] {
            let field = format!(r#","url":{value}"#);
            for repo in ["plugin", "plugin/Tools"] {
                let plugin = registry_fixture(repo, "other-plugin", &field);
                assert_unattributed(&format!("example/{repo}"), &[plugin]);
            }
        }
    }

    #[test]
    fn invalid_structured_fields_cannot_be_replaced_by_a_clone_url() {
        let url = r#","url":"https://github.com/example/plugin.git""#;
        for fields in [
            r#","kind":"github","owner":null,"repo":"plugin""#,
            r#","kind":"github","owner":"example","repo":null"#,
            r#","kind":"github","owner":42,"repo":"plugin""#,
            r#","kind":"github","owner":"example","repo":["plugin"]"#,
            r#","kind":"github","owner":"example""#,
            r#","kind":"github","repo":"plugin""#,
            r#","kind":"github","owner":"","repo":"plugin""#,
            r#","kind":"github","owner":"https://github.com/example","repo":"plugin""#,
            r#","kind":"github","owner":"example","repo":"plugin/..""#,
            r#","kind":"github","owner":"example","repo":"plugin.git""#,
            r#","kind":"git","owner":"example","repo":"plugin""#,
            r#","owner":"example","repo":"plugin""#,
            r#","subdir":"Tools""#,
        ] {
            let plugin = registry_source_fixture("other-plugin", &format!("{fields}{url}"));
            let records = [plugin];
            assert_unattributed("example/plugin", &records);
            assert_no_registry_revision(&rows(&[Spec::parse("example/plugin")], &records)[0]);
            let direct = rows(&[], &records);
            assert!(direct[0].plugin_detail().is_none(), "{fields}");
            assert_no_registry_revision(&direct[0]);
        }
        for fields in ["", r#","kind":"github""#, r#","kind":"git""#] {
            let plugin = registry_source_fixture("other-plugin", &format!("{fields}{url}"));
            let records = [plugin];
            let bundle = rows(&[Spec::parse("example/plugin")], &records);
            assert!(bundle[0].plugin_detail().is_some(), "{fields}");
            assert!(rows(&[], &records)[0].plugin_detail().is_some(), "{fields}");
        }
    }

    #[test]
    fn canonical_subdir_proves_only_its_exact_scope_without_changing_lifecycle_match() {
        for repo in ["PLUGIN", "PLUGIN/Tools/Way"] {
            let child = registry_source_fixture(
                "other-plugin",
                &format!(
                    r#","kind":"github","owner":"EXAMPLE","repo":"{repo}","subdir":"Tools/Way","url":"git@github.com:example/plugin.git""#
                ),
            );
            assert_eq!(
                child.slug.as_deref(),
                Some(format!("EXAMPLE/{repo}").as_str())
            );
            let records = [child];
            let (root, exact) = ("example/plugin", "example/plugin/Tools/Way");
            assert_eq!(
                records[0].matches(&Spec::parse(exact)),
                crate::Match::Strong
            );
            assert!(rows(&[Spec::parse(exact)], &records)[0]
                .plugin_detail()
                .is_some());
            for nonmatching in [root, "example/plugin/tools/Way"] {
                assert_unattributed(nonmatching, &records);
                assert_no_registry_revision(&rows(&[Spec::parse(nonmatching)], &records)[0]);
            }
            let direct = rows(&[], &records);
            assert!(direct[0].plugin_detail().is_some());
            assert!(direct[0]
                .trust
                .lines()
                .iter()
                .any(|line| line == "Repository · example/plugin/Tools/Way (installed registry)"));
        }
        let root = registry_fixture("plugin", "other-plugin", "");
        assert!(rows(&[Spec::parse("example/plugin")], &[root])[0]
            .plugin_detail()
            .is_some());
    }

    #[test]
    fn malformed_or_contradictory_subdir_is_not_an_absent_subdir() {
        for (repo, subdir) in [
            ("plugin", "null"),
            ("plugin", "42"),
            ("plugin", r#""""#),
            ("plugin", r#""Tools/../Other""#),
            ("plugin", r#""/Tools""#),
            ("plugin/Tools", r#""Other""#),
            ("plugin/Tools", r#""tools""#),
        ] {
            let plugin = registry_fixture(repo, "other-plugin", &format!(r#","subdir":{subdir}"#));
            let records = [plugin];
            assert_unattributed("example/plugin", &records);
            assert_unattributed("example/plugin/Tools", &records);
            assert_no_registry_revision(&rows(&[Spec::parse("example/plugin")], &records)[0]);
            assert!(rows(&[], &records)[0].plugin_detail().is_none());
        }
    }

    #[test]
    fn duplicate_registry_keys_withhold_bundle_and_direct_payloads_in_both_orders() {
        let url = r#""https://github.com/example/plugin.git""#;
        for (first, last) in [("null", url), (url, "null")] {
            let records = crate::parse_plugin_list(&format!(
                r#"{{"result":{{"plugins":[{{
                    "plugin_id":"other-plugin","source":{{
                        "kind":"github","owner":"example","repo":"plugin","resolved_commit":"{SHA}",
                        "url":{first},"url":{last}
                    }}
                }},{{"plugin_id":"unrelated","source":{{"kind":"local","resolved_commit":"{SHA}"}},
                     "actions":[{{"id":"test","title":"Normally available"}}]
                }}]}}}}"#
            ))
            .unwrap();
            assert_eq!(records.len(), 2);
            assert_eq!(
                records[0]
                    .source_values
                    .iter()
                    .any(|s| s == "https://github.com/example/plugin.git"),
                last == url
            );
            let spec = "example/plugin";
            assert_eq!(records[0].matches(&Spec::parse(spec)), crate::Match::Strong);
            assert_unattributed(spec, &records);
            assert_no_registry_revision(&rows(&[Spec::parse(spec)], &records)[0]);
            for row in rows(&[], &records) {
                assert_eq!(row.commit.as_deref(), Some(SHA));
                assert_eq!(row.enabled, Some(true));
                assert!(row.plugin_detail().is_none());
                assert_no_registry_revision(&row);
            }
        }
    }

    #[test]
    fn exact_scope_still_requires_a_usable_unique_id() {
        let spec = "example/plugin";
        for id in ["", " ", "--invalid"] {
            assert_unattributed(spec, &[registry_fixture("plugin", id, "")]);
        }
        let exact = registry_fixture("plugin", "other-plugin", "");
        let unrelated = registry_fixture("different", "other-plugin", "");
        assert_unattributed(spec, &[exact, unrelated]);
    }

    #[test]
    fn unique_root_and_case_exact_child_keep_their_payload() {
        for (spec, repo, field) in [
            ("example/plugin", "plugin", ""),
            (
                "example/plugin/Tools",
                "PLUGIN/Tools",
                r#","url":"git@github.com:EXAMPLE/plugin.git""#,
            ),
        ] {
            let p = registry_fixture(
                repo,
                "other-plugin",
                &format!(r#"{field},"installed_unix_ms":123"#),
            );
            let mut app = App {
                rows: rows_with_herdr_version(
                    &[Spec::parse(spec)],
                    &[p],
                    &[],
                    crate::HerdrVersion::parse("0.9.5"),
                ),
                detail_of: Some(0),
                ..App::default()
            };
            let frame = render(&app, 120, 30);
            for shown in [
                "Other manifest description",
                "Other action",
                "Other pane",
                "other.event",
                "Requires Herdr",
                "Binding preview",
                "L Logs",
            ] {
                assert!(frame.contains(shown), "{shown}: {frame:?}");
            }
            assert!(confirm_selection_visible(&mut app, 120, 30));
        }
    }

    #[test]
    fn an_unlisted_github_row_can_use_its_direct_id() {
        let p = registry_fixture("plugin", "other-plugin", r#","installed_unix_ms":123"#);
        let app = App {
            rows: rows(&[], &[p]),
            detail_of: Some(0),
            ..App::default()
        };
        let frame = render(&app, 120, 24);
        assert!(frame.contains("Other action"));
        assert!(frame.contains("Binding preview"));
        assert!(frame.contains("L Logs"));
    }

    #[test]
    fn rejected_bundle_bytes_never_authorize_direct_details() {
        let dir = ScratchDir::new();
        let path = dir.0.join("plugins.list");
        let records = [
            registry_fixture("plugin", "fixture.plugin", ""),
            Installed {
                plugin_id: "local-plugin".into(),
                source_kind: "local".into(),
                actions: vec![("local.action".into(), "Local action".into())],
                ..Default::default()
            },
        ];
        let prefix = b"other/plugin@v1\n";
        let mut invalid = prefix.to_vec();
        invalid.push(0xff);
        let mut oversized = prefix.to_vec();
        oversized.resize(crate::MAX_LOCAL_INPUT_BYTES as usize + 1, b'a');
        for rejected in [invalid, oversized] {
            std::fs::write(&path, rejected).unwrap();
            let error = crate::read_ui_bundle(&path).unwrap_err();
            let mut app = App {
                rows: rows_from_bundle(None, &records, &[], None),
                bundle_error: Some(bundle_read_error(&error)),
                ..App::default()
            };
            assert_eq!(app.rows.len(), 2);
            assert_eq!(app.rows[0].label, "example/plugin");
            let list = render(&app, 120, 24);
            assert!(list.contains("Cannot read plugin list"));
            assert!(!list.contains("other/plugin"));
            assert!(!list.contains("Unlisted"));
            app.detail_of = Some(0);
            let frame = render(&app, 120, 24);
            assert!(frame.contains("bundle snapshot rejected"));
            assert!(frame.contains(&format!("Resolved revision · {SHA} (installed registry)")));
            for index in 0..app.rows.len() {
                assert!(app.rows[index].plugin_detail().is_none());
                app.detail_of = Some(index);
                assert!(!confirm_selection_visible(&mut app, 120, 24));
                app.flash = None;
                app.run_detail_action();
                assert!(app.flash.is_none());
                app.bind_selected('t');
                assert!(app.pending_bind.is_none());
                app.open_logs_for(index);
                assert!(app.log_view.is_none());
                assert_eq!(
                    app.flash.as_deref(),
                    Some("Logs unavailable · bundle snapshot rejected")
                );
            }
        }
        let empty = rows_from_bundle(Some(&[]), &records, &[], None);
        assert!(empty.iter().all(|row| row.plugin_detail().is_some()));
    }

    #[test]
    fn details_reject_invalid_or_aliased_lock_snapshots_without_revoking_payload() {
        let dir = ScratchDir::new();
        let lock = dir.0.join("plugins.lock");
        let actual = format!("example/plugin@{SHA}\n");
        let mut app = fixture();
        std::fs::write(&lock, actual.as_bytes()).unwrap();
        app.open_detail_with_lock(&lock);
        app.provenance_scroll = Some(0);
        assert!(render(&app, 120, 45).contains("Registry revision matches lock"));

        let mut invalid = actual.as_bytes().to_vec();
        invalid.push(0xff);
        let mut oversized = actual.as_bytes().to_vec();
        oversized.resize(crate::MAX_LOCAL_INPUT_BYTES as usize + 1, b'a');
        let assert_unknown = |app: &mut App| {
            assert!(render(app, 120, 45).contains("Binding preview"));
            assert!(render(app, 120, 45).contains("L Logs"));
            app.provenance_scroll = Some(0);
            let frame = render(app, 120, 45);
            assert!(frame.contains("Lockfile ref · Unknown"), "{frame:?}");
            assert!(frame.contains("Locked revision · Unknown"), "{frame:?}");
            assert!(frame.contains("Lock consistency · Unknown"), "{frame:?}");
            assert!(!frame.contains("Binding preview"));
            assert!(!frame.contains("L Logs"));
        };
        for bytes in [invalid, oversized] {
            std::fs::write(&lock, bytes).unwrap();
            app.open_detail_with_lock(&lock);
            assert_unknown(&mut app);
        }

        #[cfg(unix)]
        {
            std::fs::remove_file(&lock).unwrap();
            let target = dir.0.join("alias-target");
            std::fs::write(&target, actual).unwrap();
            std::os::unix::fs::symlink(&target, &lock).unwrap();
            app.open_detail_with_lock(&lock);
            assert_unknown(&mut app);
            std::fs::remove_file(&lock).unwrap();
            std::fs::hard_link(&target, &lock).unwrap();
            app.open_detail_with_lock(&lock);
            assert_unknown(&mut app);
        }
    }

    #[test]
    fn weak_local_claim_does_not_authorize_a_bundle_row_but_direct_id_still_works() {
        let root = if cfg!(windows) {
            "C:/fixture"
        } else {
            "/fixture"
        };
        let plugin = crate::parse_plugin_list(&format!(
            r#"{{"result":{{"plugins":[{{
            "plugin_id":"local-plugin","name":"plugin","plugin_root":"{root}",
            "source":{{"kind":"local"}},"actions":[{{"id":"local.action","title":"Local action"}}]
        }}]}}}}"#
        ))
        .unwrap()
        .pop()
        .unwrap();
        assert_unattributed("example/plugin", std::slice::from_ref(&plugin));
        let mut app = App {
            rows: rows(&[], &[plugin]),
            detail_of: Some(0),
            ..App::default()
        };
        let frame = render(&app, 120, 24);
        assert!(frame.contains("Installed · enabled"));
        assert!(frame.contains("Local action"));
        assert!(frame.contains("L Logs"));
        assert!(confirm_selection_visible(&mut app, 120, 24));
    }

    #[test]
    fn provenance_scrolling_is_independent_of_command_selection() {
        let mut app = fixture();
        let cursor = app.detail_cursor;
        let original = render(&app, 80, 9);
        app.provenance_scroll = Some(0);
        scroll_rows(&mut app, 80, 9, isize::MAX);
        assert!(render(&app, 80, 9).contains("Lock comparison does not authenticate"));
        assert_eq!(app.detail_scroll, 0);
        assert!(!confirm_selection_visible(&mut app, 80, 9));
        app.flash = None;
        let offset = app.provenance_scroll;
        app.log_view = Some(super::super::LogView::from_result(
            "example.plugin".into(),
            Ok("example log".into()),
        ));
        let modal = render(&app, 80, 24);
        assert!(modal.contains("example log"));
        assert!(!modal.contains("Lock comparison"));
        app.log_view = None;
        assert_eq!(app.provenance_scroll, offset);
        assert_eq!(app.detail_cursor, cursor);
        assert!(render(&app, 80, 9).contains("Lock comparison does not authenticate"));
        app.provenance_scroll = None;
        assert_eq!(render(&app, 80, 9), original);
    }

    #[test]
    fn wide_view_keeps_the_action_id_visible() {
        let app = fixture();
        assert!(render(&app, 120, 24).contains("Command 0 · example.plugin.action-0"));
    }

    #[test]
    fn detail_display_does_not_emit_control_text_or_write_below_the_view() {
        let mut app = fixture();
        app.rows[0].label = "unsafe\x1b[2Jlabel".into();
        let output = render(&app, 30, 5);
        assert_eq!(output.matches("\x1b[2J").count(), 1);
        assert!(output.contains("\x1b[3;1H"));
        assert!(!output.contains("\x1b[4;1H"));
    }
}
