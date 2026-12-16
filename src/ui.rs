//! The manage pane — herdr-lazy's `:Lazy`.
//!
//! A scrolling list of the bundle plus anything installed outside it, with the same
//! operations the CLI exposes bound to single keys. herdr gives a plugin pane a real PTY, so
//! this is a normal full-screen TUI.
//!
//! Drawing is by hand (crossterm only, no ratatui): the whole view is a header, a list, and a
//! footer, which is not worth a layout engine. See Cargo.toml for that decision.
//!
//! Long operations deliberately drop out of the alternate screen and run with ordinary stdout
//! rather than being reimplemented as in-pane progress. `sync` shells out to `herdr plugin
//! install`, whose output is worth reading verbatim when a build fails — capturing it into a
//! spinner would hide the one thing you need.

use std::{
    io::{self, Write},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Duration,
};

mod command_palette;
mod list_columns;
mod managed_list;
mod marketplace;
mod plugin_detail;
mod terminal_text;
mod theme_picker;

use command_palette::{ManageCommand, Palette, PaletteAction};
use terminal_text::{clip, wrap_line, wrap_words};

use crate::theme::{Color, Role, Theme};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;

use crate::{
    current_herdr_version, installed_plugins, pin_state, ConfigLookup, HerdrVersion, Installed,
    Match, PinState, Spec,
};

/// What the list says about one plugin.
#[derive(Debug, Clone, PartialEq)]
enum Status {
    /// Installed at the expected commit, or installed when bundle membership is unknown.
    Ok,
    /// In the bundle, not installed.
    Missing,
    /// In the bundle, installed, but not at the pinned commit.
    Drifted { have: String },
    /// Pinned to a tag or branch, which cannot be checked locally.
    Unverifiable,
    /// Installed but disabled — present, yet herdr will not run it.
    Disabled,
    /// Installed and not in the bundle. `sync --prune` would remove it...
    Extra,
    /// ...unless it is a local link, which prune always protects.
    ExtraLocal,
    /// ...or herdr-lazy itself, which must never be pruned by its own prune.
    SelfEntry,
}

impl Status {
    fn marker(&self) -> &'static str {
        match self {
            Status::Ok => "✔",
            Status::Missing => "✗",
            Status::Drifted { .. } => "↻",
            Status::Unverifiable => "?",
            Status::Disabled => "○",
            Status::Extra => "+",
            Status::ExtraLocal => "⚑",
            Status::SelfEntry => "◆",
        }
    }

    fn role(&self) -> Role {
        match self {
            Status::Ok => Role::Success,
            Status::Missing | Status::Drifted { .. } => Role::Warning,
            Status::Unverifiable | Status::Disabled => Role::Accent,
            Status::Extra => Role::Danger,
            Status::ExtraLocal => Role::Local,
            Status::SelfEntry => Role::Info,
        }
    }

    /// Every note states BOTH axes — installed or not, listed or not.
    ///
    /// An earlier version said only "not in bundle" for an extra plugin, which reads as "not
    /// installed" to anyone who has not internalised what the bundle is. It means the exact
    /// opposite, and the two states sit next to each other in the same list, so the ambiguity
    /// is worth the extra words. "your list" rather than "bundle": the file is the user's,
    /// and the jargon is only explained in the README.
    fn note(&self) -> String {
        match self {
            Status::Ok => String::new(),
            Status::Missing => "in your list, not installed — press i to install".to_string(),
            Status::Drifted { have } => format!(
                "installed at {}, pinned elsewhere — press i to restore the pin",
                crate::short(have)
            ),
            Status::Unverifiable => {
                "installed; pinned to a tag/branch, so it cannot be verified".to_string()
            }
            Status::Disabled => "installed but disabled — herdr will not run it".to_string(),
            Status::Extra => {
                "installed, not in your list — press a to adopt, x to uninstall".to_string()
            }
            Status::ExtraLocal => "installed as a local link — never removed by prune".to_string(),
            Status::SelfEntry => "this is herdr-lazy — never removed by its own prune".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
struct Row {
    key: RowKey,
    label: String,
    commit: Option<String>,
    status: Status,
    /// The installed plugin requires a newer herdr than the one running this pane.
    herdr_warning: Option<HerdrVersionWarning>,
    /// The exact line in plugins.list, when this row came from there — what `d` removes.
    listed_as: Option<String>,
    /// `owner/repo`, when known — what `a` adds. `None` for a local link, which has no repo
    /// to record, so it can never be adopted into the list.
    slug: Option<String>,
    /// The plugin's repository has been pushed to since this copy was installed. A hint, not
    /// a fact — see `registry::pushed_since`.
    maybe_stale: bool,
    /// herdr's id for the installed plugin, and how it was installed. Present only when the
    /// row corresponds to something actually installed — which is exactly when `x` applies.
    installed: Option<(String, String)>,
    /// Whether herdr currently runs the installed plugin. `None` means the row is not installed.
    enabled: Option<bool>,
    /// The marketplace's last-push fact, when a cached entry is available. A quiet marker is a
    /// factual age bucket, not a judgement that the plugin is unhealthy.
    maintenance: Option<crate::registry::MaintenanceStatus>,
    /// Ticked for a bulk operation. Kept on the row rather than as a set of indices so it
    /// survives the list being rebuilt in a different order.
    picked: bool,
    /// Legacy operation payload, populated only from a validated legacy nominee.
    detail: Option<PluginDetail>,
    /// Local evidence for Plugin Details, separate from operational matches and pins.
    trust: crate::plugin_trust::Report,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RowKey {
    Listed(String),
    Direct {
        plugin_id: String,
        scope: Option<String>,
    },
}

fn unique_row(rows: &[Row], key: &RowKey) -> Option<usize> {
    let mut matches = rows.iter().enumerate().filter(|(_, row)| &row.key == key);
    let (index, _) = matches.next()?;
    matches.next().is_none().then_some(index)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HerdrVersionWarning {
    required: HerdrVersion,
    running: HerdrVersion,
}

impl Row {
    fn plugin_detail(&self) -> Option<&PluginDetail> {
        self.detail.as_ref()
    }

    fn detail_for(&self, key: &RowKey, plugin_id: &str) -> Option<&PluginDetail> {
        self.plugin_detail()
            .filter(|detail| &self.key == key && detail.plugin_id == plugin_id)
    }

    fn marker(&self) -> &'static str {
        if self.herdr_warning.is_some() {
            "⚠"
        } else {
            self.status.marker()
        }
    }

    fn color(&self, theme: Theme) -> Color {
        if self.herdr_warning.is_some() {
            theme.color(Role::Warning)
        } else {
            theme.color(self.status.role())
        }
    }

    /// What the trailing column shows: a status note when there is one, otherwise the
    /// plugin's own description.
    ///
    /// The order is the whole design. A status note ("not installed", "updates available")
    /// is about what to *do*; the description is about what the plugin *is*. When there is
    /// something to do, that wins — you need to know a plugin is missing before you care what
    /// it is for. When the row is healthy the description fills the space that used to be
    /// blank, which is where "the name alone doesn't tell me what it does" came from. Repository
    /// maintenance facts stay in the detail view so the main list can stay focused on actions.
    fn trailing_text(&self) -> String {
        if let Some(warning) = self.herdr_warning {
            let version = format!(
                "needs herdr {}, running {}",
                warning.required, warning.running
            );
            let note = self.status_note();
            return if note.is_empty() {
                version
            } else {
                format!("{} · {}", version, note)
            };
        }
        if self.maybe_stale && self.status_note().is_empty() {
            return "updates available — press l for details".to_string();
        }
        let note = self.status_note();
        if !note.is_empty() {
            return note;
        }
        self.plugin_detail()
            .map(|d| d.description.clone())
            .unwrap_or_default()
    }

    fn status_note(&self) -> String {
        let note = self.status.note();
        if self.enabled != Some(false) || self.status == Status::Disabled {
            return note;
        }

        let disabled = "installed but disabled — herdr will not run it";
        if note.is_empty() {
            disabled.to_string()
        } else {
            format!("{} · {}", note, disabled)
        }
    }
}

/// The manifest facts worth showing a user who just installed seven plugins at once.
#[derive(Debug, Clone, Default)]
struct PluginDetail {
    operation: Option<crate::operation::Record>,
    description: String,
    actions: Vec<(String, String)>,
    panes: Vec<(String, String, String)>,
    events: Vec<String>,
    plugin_id: String,
}

fn detail_of(p: &Installed) -> PluginDetail {
    PluginDetail {
        operation: p.operation.clone(),
        description: p.description.clone(),
        actions: p.actions.clone(),
        panes: p.panes.clone(),
        events: p.events.clone(),
        plugin_id: p.plugin_id.clone(),
    }
}

/// The result of `herdr plugin log list` while the log overlay is open.
///
/// Herdr currently returns a JSON response. Keeping it as text is deliberate: this view is a
/// diagnostic surface, so it should not discard fields when herdr adds one, and an unexpected
/// response should remain visible instead of becoming a second parse error. The renderer strips
/// terminal controls and wraps long lines only at draw time.
#[derive(Debug, Clone, Default)]
struct LogView {
    plugin_id: String,
    row_key: Option<RowKey>,
    output: Option<String>,
    error: Option<String>,
    scroll: usize,
}

impl LogView {
    fn originating_row(&self, rows: &[Row]) -> Option<usize> {
        let key = self.row_key.as_ref()?;
        let idx = unique_row(rows, key)?;
        rows[idx].detail_for(key, &self.plugin_id)?;
        Some(idx)
    }

    fn from_result(plugin_id: String, result: Result<String, String>) -> Self {
        let mut view = Self {
            plugin_id,
            ..Default::default()
        };
        view.set_result(result);
        view
    }

    fn set_result(&mut self, result: Result<String, String>) {
        self.scroll = 0;
        match result {
            Ok(output) => {
                let output = sanitize_log_output(&output);
                let empty = output.trim().is_empty() || native_log_response_is_empty(&output);
                self.output = (!empty).then(|| truncate_log_output(&output));
                self.error = None;
            }
            Err(error) => {
                self.output = None;
                self.error = Some(truncate_log_output(&sanitize_log_output(&error)));
            }
        }
    }

    fn display_lines(&self, width: usize) -> Vec<String> {
        self.error
            .as_deref()
            .or(self.output.as_deref())
            .map(|text| wrap_log_lines(text, width))
            .unwrap_or_default()
    }

    fn scroll_by(&mut self, amount: isize, visible: usize, width: usize) {
        let total = self.display_lines(width).len();
        let max = total.saturating_sub(visible.max(1));
        if amount < 0 {
            self.scroll = self.scroll.saturating_sub(amount.unsigned_abs());
        } else {
            self.scroll = self.scroll.saturating_add(amount as usize).min(max);
        }
    }

    fn scroll_to(&mut self, end: bool, visible: usize, width: usize) {
        let total = self.display_lines(width).len();
        let max = total.saturating_sub(visible.max(1));
        self.scroll = if end { max } else { 0 };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MachineAction {
    Sync,
    Update,
}

impl MachineAction {
    fn label(self) -> &'static str {
        match self {
            MachineAction::Sync => "sync",
            MachineAction::Update => "update",
        }
    }

    fn action_base(self) -> &'static str {
        match self {
            MachineAction::Sync => "sync",
            MachineAction::Update => "update",
        }
    }
}

fn machine_action_notification(
    action: MachineAction,
    target: &str,
    outcome: Result<(), String>,
) -> String {
    match outcome {
        Ok(()) => format!("{} started on {}", action.label(), target),
        Err(error) => format!("{} on {}: {}", action.label(), target, error),
    }
}

struct MachineEntry {
    health: crate::machine::MachineHealth,
    rows: Vec<Row>,
}

/// The machine picker and its per-machine health view. The picker owns the rows so opening a
/// saved machine never changes the local list behind it, and a disconnected profile cannot
/// accidentally turn into a list of "missing" plugins.
struct MachineView {
    entries: Vec<MachineEntry>,
    cursor: usize,
    detail_of: Option<usize>,
    plugin_cursor: usize,
    notice: Option<String>,
    bundle_error: Option<String>,
}

const MACHINE_LIST_TOP: usize = 3;
const MACHINE_DETAIL_TOP: usize = 7;

impl MachineView {
    fn new(
        collection: crate::machine::MachineCollection,
        desired: Result<&[String], &crate::BundleError>,
        market: &[crate::registry::Entry],
    ) -> Self {
        let entries = collection
            .machines
            .into_iter()
            .map(|health| {
                let rows = if health.plugin_list_available {
                    rows_from_bundle(
                        desired.ok(),
                        &health.installed,
                        market,
                        health.herdr_version,
                    )
                } else {
                    Vec::new()
                };
                MachineEntry { health, rows }
            })
            .collect();
        Self {
            entries,
            cursor: 0,
            detail_of: None,
            plugin_cursor: 0,
            notice: collection.notice,
            bundle_error: desired.err().map(bundle_read_error),
        }
    }

    fn selected_index(&self) -> usize {
        self.detail_of.unwrap_or(self.cursor)
    }

    fn move_machine(&mut self, down: bool) {
        if down {
            if self.cursor + 1 < self.entries.len() {
                self.cursor += 1;
            }
        } else {
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    fn open_selected(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.detail_of = Some(self.cursor);
        self.plugin_cursor = 0;
    }

    fn move_plugin(&mut self, down: bool) {
        let Some(index) = self.detail_of else {
            return;
        };
        let Some(entry) = self.entries.get(index) else {
            return;
        };
        if down {
            if self.plugin_cursor + 1 < entry.rows.len() {
                self.plugin_cursor += 1;
            }
        } else {
            self.plugin_cursor = self.plugin_cursor.saturating_sub(1);
        }
    }

    fn plugin_window(&self, height: u16) -> (usize, usize) {
        let visible = (height as usize)
            .saturating_sub(MACHINE_DETAIL_TOP + 4)
            .max(1);
        let start = if self.plugin_cursor >= visible {
            self.plugin_cursor - visible + 1
        } else {
            0
        };
        (visible, start)
    }
}

fn machine_target(entry: &MachineEntry) -> String {
    match entry.health.profile.as_ref() {
        None => "local machine".to_string(),
        Some(profile) => format!("{} ({})", profile.label, profile.target),
    }
}

fn machine_connection_label(
    connection: crate::machine::MachineConnection,
) -> (&'static str, &'static str) {
    match connection {
        crate::machine::MachineConnection::Local => ("local", "32"),
        crate::machine::MachineConnection::Connected => ("connected", "32"),
        crate::machine::MachineConnection::Disconnected => ("disconnected", "31"),
        crate::machine::MachineConnection::Incompatible => ("incompatible", "33"),
        crate::machine::MachineConnection::Disabled => ("disabled", "36"),
    }
}

fn machine_summary(entry: &MachineEntry, bundle_available: bool) -> String {
    if !entry.health.plugin_list_available {
        return "plugin health unavailable".to_string();
    }
    if !bundle_available {
        return format!("{} installed · bundle unknown", entry.rows.len());
    }
    if entry.rows.is_empty() {
        return "no plugins".to_string();
    }

    let count =
        |predicate: fn(&Row) -> bool| entry.rows.iter().filter(|row| predicate(row)).count();
    let ok = count(|row| row.status == Status::Ok && row.herdr_warning.is_none());
    let missing = count(|row| row.status == Status::Missing);
    let drifted = count(|row| matches!(row.status, Status::Drifted { .. }));
    let disabled = count(|row| row.status == Status::Disabled);
    let updates = count(|row| row.maybe_stale);
    let quiet = count(|row| {
        row.maintenance
            .as_ref()
            .is_some_and(crate::registry::MaintenanceStatus::is_quiet)
    });
    let mut parts = vec![format!("{} ok", ok)];
    if missing > 0 {
        parts.push(format!("{} missing", missing));
    }
    if drifted > 0 {
        parts.push(format!("{} drifted", drifted));
    }
    if disabled > 0 {
        parts.push(format!("{} disabled", disabled));
    }
    if updates > 0 {
        parts.push(format!("{} updates", updates));
    }
    if quiet > 0 {
        parts.push(format!("{} quiet", quiet));
    }
    parts.join(" · ")
}

fn sync_result_text(result: Option<&crate::machine::SyncResult>) -> String {
    let Some(result) = result else {
        return "no record".to_string();
    };
    match result.detail.as_deref() {
        Some(detail) => format!("{} — {}", result.status, detail),
        None => result.status.clone(),
    }
}

/// Remove terminal controls before plugin output is written into the manage pane.
///
/// Plugin commands are user code, so their logs must not be allowed to move the cursor or
/// rewrite the surrounding TUI. CSI and OSC escape sequences are skipped; other controls are
/// replaced with a visible marker so malformed output stays inspectable.
fn sanitize_log_output(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            match c {
                '\n' => output.push('\n'),
                '\r' => {}
                '\t' => output.push_str("    "),
                c if c.is_control() => output.push('�'),
                c => output.push(c),
            }
            continue;
        }

        match chars.next() {
            Some('[') => {
                // CSI sequences end at a byte in the final 0x40..=0x7e range.
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                // OSC sequences end at BEL or the two-byte ST sequence (ESC followed by `\\`).
                while let Some(next) = chars.next() {
                    if next == '\x07' {
                        break;
                    }
                    if next == '\x1b' && chars.next() == Some('\\') {
                        break;
                    }
                }
            }
            Some(_) | None => {}
        }
    }
    output
}

fn valid_repository_url(entry: &crate::registry::Entry) -> bool {
    let expected = format!("https://github.com/{}", entry.full_name);
    entry.url == expected || entry.url == format!("{}.git", expected)
}

const MAX_LOG_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_LOG_DISPLAY_LINES: usize = 10_000;
const LOG_TRUNCATION_MARKER: &str = "[… log output truncated …]";

fn truncate_log_output(input: &str) -> String {
    if input.len() <= MAX_LOG_OUTPUT_BYTES {
        return input.to_string();
    }

    let end = input
        .char_indices()
        .take_while(|(index, character)| index + character.len_utf8() <= MAX_LOG_OUTPUT_BYTES)
        .map(|(index, character)| index + character.len_utf8())
        .last()
        .unwrap_or(0);
    let mut output = input[..end].to_string();
    output.push('\n');
    output.push_str(LOG_TRUNCATION_MARKER);
    output
}

fn native_log_response_is_empty(output: &str) -> bool {
    let Ok(value) = crate::json::parse(output.trim()) else {
        return false;
    };
    let logs = value
        .path(&["result", "logs"])
        .or_else(|| value.path(&["logs"]));
    logs.and_then(|value| value.as_array())
        .is_some_and(|logs| logs.is_empty())
}

fn wrap_log_lines(text: &str, width: usize) -> Vec<String> {
    let mut wrapped = text.lines().flat_map(|line| wrap_line(line, width));
    let mut lines: Vec<_> = wrapped.by_ref().take(MAX_LOG_DISPLAY_LINES).collect();
    if wrapped.next().is_some() {
        lines[MAX_LOG_DISPLAY_LINES - 1] = LOG_TRUNCATION_MARKER.to_string();
    }
    lines
}

fn log_visible_lines(height: u16, has_error: bool) -> usize {
    let visible = (height as usize).saturating_sub(6).max(1);
    if has_error {
        visible.saturating_sub(1).max(1)
    } else {
        visible
    }
}

/// Build the view: every bundle entry, then anything installed that the bundle does not name.
/// The view without update information — what the tests use, since they are checking status
/// and selection rather than what the marketplace happens to say today.
#[cfg(test)]
fn rows(desired: &[Spec], installed: &[Installed]) -> Vec<Row> {
    rows_with_updates(desired, installed, &[])
}

/// Build the view, marking anything the marketplace says has moved since it was installed.
///
/// `market` is whatever is already cached; browsing has usually populated it, and when it is
/// empty the column simply does not appear. Checking for updates should never be the reason
/// the pane makes a network call.
#[cfg(test)]
fn rows_with_updates(
    desired: &[Spec],
    installed: &[Installed],
    market: &[crate::registry::Entry],
) -> Vec<Row> {
    rows_with_herdr_version(desired, installed, market, None)
}

/// Build the view with the running herdr version available for compatibility warnings.
///
/// The version is supplied by the caller instead of being read here so building rows stays a
/// pure operation and the UI shells out to `herdr --version` only once per refresh.
#[cfg(test)]
fn rows_with_herdr_version(
    desired: &[Spec],
    installed: &[Installed],
    market: &[crate::registry::Entry],
    running_herdr: Option<HerdrVersion>,
) -> Vec<Row> {
    rows_from_bundle(
        Some(&desired.iter().map(Spec::display).collect::<Vec<_>>()),
        installed,
        market,
        running_herdr,
    )
}

fn bundle_read_error(error: &crate::BundleError) -> String {
    let diagnostic = error.to_string();
    let mut chars = diagnostic
        .chars()
        .map(|ch| if ch.is_control() { '�' } else { ch });
    let mut message = String::from("Cannot read plugin list · ");
    message.extend(chars.by_ref().take(320));
    if chars.next().is_some() {
        message.push('…');
    }
    message
}

fn listed_hit<'a>(spec: &Spec, installed: &'a [Installed]) -> Option<&'a Installed> {
    installed
        .iter()
        .map(|p| (p, p.matches(spec)))
        .filter(|(_, m)| *m != Match::None)
        .max_by_key(|(_, m)| (*m == Match::Strong) as u8)
        .map(|(plugin, _)| plugin)
}

fn rows_from_bundle(
    desired: Option<&[String]>,
    installed: &[Installed],
    market: &[crate::registry::Entry],
    running_herdr: Option<HerdrVersion>,
) -> Vec<Row> {
    let version_warning = |p: &Installed| -> Option<HerdrVersionWarning> {
        let (Some(required), Some(running)) = (p.min_herdr_version, running_herdr) else {
            return None;
        };
        (required > running).then_some(HerdrVersionWarning { required, running })
    };
    let mut rows = Vec::new();
    use crate::plugin_trust::{registry_identity, BundleEvidence, Report};
    let (bundle, specs) = match desired {
        Some(lines) => (
            BundleEvidence::new(lines.iter().map(String::as_str)),
            lines
                .iter()
                .map(|line| Spec::parse(line))
                .collect::<Vec<_>>(),
        ),
        None => (BundleEvidence::rejected(), Vec::new()),
    };
    let snapshot = crate::plugin_trust::InstalledSnapshot::new(installed);

    for (index, (spec, line)) in specs.iter().zip(desired.unwrap_or_default()).enumerate() {
        let hit = listed_hit(spec, installed);
        let (status, commit) = match hit {
            None => (Status::Missing, None),
            Some(p) => {
                let commit = p.resolved_commit.clone();
                let status = match pin_state(spec, p) {
                    PinState::Drifted { have } => Status::Drifted { have },
                    PinState::Unverifiable if spec.reference.is_some() => Status::Unverifiable,
                    _ if !p.enabled => Status::Disabled,
                    _ => Status::Ok,
                };
                (status, commit)
            }
        };
        let exact_record = bundle.listed_record(index, &snapshot);
        let nominee = hit.filter(|p| bundle.allows_listed(index, &snapshot, p, exact_record));
        let trust = Report::for_row(&bundle, index, exact_record, market);
        let display = spec.display();
        rows.push(Row {
            key: RowKey::Listed(line.clone()),
            label: display.clone(),
            commit,
            status,
            herdr_warning: nominee.and_then(version_warning),
            listed_as: Some(display),
            slug: Some(spec.repo.clone()),
            installed: hit.map(|p| (p.plugin_id.clone(), p.source_kind.clone())),
            enabled: hit.map(|p| p.enabled),
            maintenance: trust.maintenance(),
            // A pinned entry is meant to sit still; calling it out of date is noise.
            maybe_stale: spec.reference.is_none() && trust.pushed_since_install(),
            picked: false,
            detail: nominee.map(detail_of),
            trust,
        });
    }

    for p in installed {
        let claimed = specs.iter().any(|s| p.matches(s) != Match::None);
        if claimed {
            continue;
        }
        let identity = registry_identity(p);
        let nominee = bundle.allows_direct(&snapshot, p, &identity).then_some(p);
        let trust = Report::for_direct(&bundle, p, &identity, market);
        rows.push(Row {
            key: RowKey::Direct {
                plugin_id: p.plugin_id.clone(),
                scope: identity.scope().map(str::to_owned),
            },
            label: p.slug.clone().unwrap_or_else(|| p.plugin_id.clone()),
            commit: p.resolved_commit.clone(),
            status: if desired.is_none() {
                if p.enabled {
                    Status::Ok
                } else {
                    Status::Disabled
                }
            } else if crate::is_self_id(&p.plugin_id) {
                Status::SelfEntry
            } else if p.source_kind == "local" {
                Status::ExtraLocal
            } else {
                Status::Extra
            },
            herdr_warning: nominee.and_then(version_warning),
            listed_as: None,
            slug: p.slug.clone(),
            installed: Some((p.plugin_id.clone(), p.source_kind.clone())),
            enabled: Some(p.enabled),
            maintenance: trust.maintenance(),
            maybe_stale: trust.pushed_since_install(),
            picked: false,
            detail: nominee.map(detail_of),
            trust,
        });
    }

    rows
}

/// Screen row where the list starts, in both views.
///
/// The standard header is two lines (title + rule) in Manage and three in the browser (title,
/// query, rule). Click handling and drawing must agree on this, so it lives in one place
/// rather than being counted twice.
const LIST_TOP: usize = 2;

const FOOTER_ROWS: u16 = 3;
const STARTUP_REDRAWS: u8 = 3;

/// Leave the terminal's last two rows to the host pane.
///
/// Herdr's overlay has a couple of rows that can remain outside the client viewport. A two-line
/// footer that starts at `height - 2` can therefore put its actual hint on the clipped row after
/// the rule.
fn footer_start_row(height: u16) -> u16 {
    height.saturating_sub(FOOTER_ROWS)
}

/// Keep decorative rules one cell short of the terminal edge.
///
/// Writing exactly `width` cells sets the terminal's wrap-pending state. The following CRLF
/// can then consume an extra row in a PTY, which pushes the two-line footer onto Herdr's
/// host-owned row. Leaving one cell empty keeps the cursor movement deterministic.
fn rule_line(width: u16) -> String {
    "─".repeat(usize::from(width.saturating_sub(1)).min(200))
}

/// One line of the extras picker. Categories are drawn but never landed on — a heading is not
/// something you can add.
enum PickerLine {
    Category(String),
    Item(PickerItem),
}

struct PickerItem {
    extra: crate::extras::Extra,
    /// Ticked for the bulk add, exactly as a list row is.
    picked: bool,
    /// Every plugin this extra names is already in the list, so applying it would do nothing.
    listed: bool,
}

/// `e` — the opt-in extras, in the pane.
///
/// The CLI (`herdr-lazy extras`) prints the same menu, and the pane exists because that is the
/// wrong place to browse a menu from: the README says the pane is the normal way to use this,
/// and extras shipped without one.
struct ExtrasPicker {
    lines: Vec<PickerLine>,
    /// Index into `lines`, always on an `Item` — `new` refuses to build an empty picker.
    cursor: usize,
}

impl ExtrasPicker {
    /// Build the menu, grouped by category in first-seen order — the same grouping the CLI
    /// prints, so the two views cannot present the same data in two different shapes.
    ///
    /// `listed` is the repos already declared, so an extra you have can say so.
    fn new(listed: &[String]) -> Option<ExtrasPicker> {
        let mut remaining = crate::extras::all();
        let mut categories: Vec<String> = Vec::new();
        for e in &remaining {
            if !categories.iter().any(|c| c == &e.category) {
                categories.push(e.category.clone());
            }
        }
        let mut lines = Vec::new();
        for cat in categories {
            let (mine, rest): (Vec<_>, Vec<_>) =
                remaining.into_iter().partition(|e| e.category == cat);
            remaining = rest;
            lines.push(PickerLine::Category(cat));
            for extra in mine {
                let listed = extra.is_listed(listed);
                lines.push(PickerLine::Item(PickerItem {
                    extra,
                    picked: false,
                    listed,
                }));
            }
        }
        let cursor = lines
            .iter()
            .position(|l| matches!(l, PickerLine::Item(_)))?;
        Some(ExtrasPicker { lines, cursor })
    }

    fn items(&self) -> impl Iterator<Item = (usize, &PickerItem)> {
        self.lines.iter().enumerate().filter_map(|(i, l)| match l {
            PickerLine::Item(it) => Some((i, it)),
            PickerLine::Category(_) => None,
        })
    }

    fn count(&self) -> usize {
        self.items().count()
    }

    /// Move to the next/previous item, stepping over headings and stopping at the ends.
    fn move_cursor(&mut self, down: bool) {
        let next = if down {
            self.items().map(|(i, _)| i).find(|&i| i > self.cursor)
        } else {
            self.items()
                .map(|(i, _)| i)
                .filter(|&i| i < self.cursor)
                .last()
        };
        if let Some(i) = next {
            self.cursor = i;
        }
    }

    /// Put the cursor on this line if it is an item. Used by clicks, which can land anywhere.
    fn focus(&mut self, line: usize) -> bool {
        if matches!(self.lines.get(line), Some(PickerLine::Item(_))) {
            self.cursor = line;
            return true;
        }
        false
    }

    /// How many lines fit, and which is at the top — shared by drawing and clicking, so the
    /// two cannot disagree about what is on screen. The header is two lines, as in the list.
    fn window(&self, height: u16) -> (usize, usize) {
        let visible = (height as usize).saturating_sub(6).max(1);
        let start = if self.cursor >= visible {
            self.cursor - visible + 1
        } else {
            0
        };
        (visible, start)
    }

    /// Which line is under this screen row, if any.
    fn line_at(&self, screen_row: u16, height: u16) -> Option<usize> {
        let (visible, start) = self.window(height);
        let y = screen_row as usize;
        if y < LIST_TOP {
            return None;
        }
        let idx = start + (y - LIST_TOP);
        if y - LIST_TOP < visible && idx < self.lines.len() {
            Some(idx)
        } else {
            None
        }
    }

    fn toggle(&mut self) {
        if let Some(PickerLine::Item(it)) = self.lines.get_mut(self.cursor) {
            it.picked = !it.picked;
        }
    }

    /// What Enter applies: the ticked extras, or the one under the cursor when none are — the
    /// same rule the list view uses for `i`/`u`/`x`.
    fn targets(&self) -> Vec<&PickerItem> {
        let picked: Vec<&PickerItem> = self
            .items()
            .map(|(_, it)| it)
            .filter(|it| it.picked)
            .collect();
        if !picked.is_empty() {
            return picked;
        }
        match self.lines.get(self.cursor) {
            Some(PickerLine::Item(it)) => vec![it],
            _ => Vec::new(),
        }
    }
}

/// `n` — the agent-aware recommendations picker.
///
/// This is intentionally separate from the normal extras menu: a recommendation is a hint about
/// the current focused agent, not a new default bundle. Adding one writes only the plugin list;
/// installation remains the existing, explicit `i` step.
struct RecommendationsPicker {
    agent: crate::recommendations::Agent,
    items: Vec<RecommendationItem>,
    cursor: usize,
}

struct RecommendationItem {
    extra: crate::extras::Extra,
    reason: &'static str,
    picked: bool,
    listed: bool,
}

const RECOMMENDATIONS_TOP: usize = 3;

impl RecommendationsPicker {
    fn new(agent: &str, listed: &[String]) -> Option<RecommendationsPicker> {
        let recommendations = crate::recommendations::for_agent(agent)?;
        let mut items = Vec::new();
        for recommendation in recommendations.items {
            if items
                .iter()
                .any(|item: &RecommendationItem| item.extra.id == recommendation.extra_id)
            {
                continue;
            }
            // A local extra may override or hide a bundled definition. If a curated id is
            // unavailable in this checkout, skip that recommendation rather than making the
            // whole known-agent view disappear.
            let Some(extra) = crate::extras::find(recommendation.extra_id) else {
                continue;
            };
            let listed = extra.is_listed(listed);
            items.push(RecommendationItem {
                extra,
                reason: recommendation.reason,
                picked: false,
                listed,
            });
        }
        (!items.is_empty()).then_some(RecommendationsPicker {
            agent: recommendations.agent,
            items,
            cursor: 0,
        })
    }

    fn count(&self) -> usize {
        self.items.len()
    }

    fn move_cursor(&mut self, down: bool) {
        if down {
            if self.cursor + 1 < self.items.len() {
                self.cursor += 1;
            }
        } else {
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    fn window(&self, height: u16) -> (usize, usize) {
        let visible = (height as usize).saturating_sub(8).max(1);
        let start = if self.cursor >= visible {
            self.cursor - visible + 1
        } else {
            0
        };
        (visible, start)
    }

    fn row_at(&self, screen_row: u16, height: u16) -> Option<usize> {
        let (visible, start) = self.window(height);
        let y = screen_row as usize;
        if y < RECOMMENDATIONS_TOP {
            return None;
        }
        let idx = start + (y - RECOMMENDATIONS_TOP);
        (y - RECOMMENDATIONS_TOP < visible && idx < self.items.len()).then_some(idx)
    }

    fn toggle(&mut self) {
        if let Some(item) = self.items.get_mut(self.cursor) {
            item.picked = !item.picked;
        }
    }

    /// Remove the highlighted item from this picker. Dismissals are intentionally session-local:
    /// they are presentation state, not configuration that should be written to disk.
    fn dismiss(&mut self) -> bool {
        if self.items.is_empty() {
            return false;
        }
        self.items.remove(self.cursor);
        self.cursor = self.cursor.min(self.items.len().saturating_sub(1));
        !self.items.is_empty()
    }

    /// Ticked recommendations win; with none ticked, Enter uses the highlighted item.
    fn targets(&self) -> Vec<&RecommendationItem> {
        let picked: Vec<&RecommendationItem> =
            self.items.iter().filter(|item| item.picked).collect();
        if !picked.is_empty() {
            return picked;
        }
        self.items.get(self.cursor).into_iter().collect()
    }
}

/// What your own list already says about an entry in someone else's.
#[derive(PartialEq, Clone, Copy, Debug)]
enum Held {
    /// Already in your list — ticking it would do nothing.
    Listed,
    /// Installed, but your list does not mention it. Taking it is bookkeeping, not a download.
    Installed,
    /// New to this machine.
    Fresh,
}

struct AdoptRow {
    entry: String,
    held: Held,
    picked: bool,
}

/// `f` — read someone else's list, and take some of it.
///
/// `init --from` is the all-or-nothing version, and a flag cannot express "these three". This
/// is the same source read as rows you can choose from — which is also the only way to see
/// what a list contains before it becomes your file.
struct AdoptPicker {
    /// What is being typed, until a list has been fetched.
    spec: String,
    /// Rows, once one has. Empty while the repository is still being asked for.
    rows: Vec<AdoptRow>,
    /// The spec the rows came from, which is what gets written as provenance.
    from: String,
    cursor: usize,
    /// Set when a fetch fails, so the view explains itself rather than looking empty.
    error: Option<String>,
}

impl AdoptPicker {
    fn new() -> AdoptPicker {
        AdoptPicker {
            spec: String::new(),
            rows: Vec::new(),
            from: String::new(),
            cursor: 0,
            error: None,
        }
    }

    fn asking(&self) -> bool {
        self.rows.is_empty()
    }

    /// Fetch and classify. `listed` is your list, `installed` what is on the machine.
    fn load(&mut self, listed: &[String], installed: &[String]) {
        let spec = self.spec.trim().to_string();
        if spec.is_empty() {
            return;
        }
        match crate::fetch_list(&spec) {
            Ok((_, entries)) => {
                self.rows = entries
                    .into_iter()
                    .map(|entry| {
                        let repo = crate::Spec::parse(&entry).repo;
                        let held = if listed.iter().any(|l| crate::same_plugin_path(l, &repo)) {
                            Held::Listed
                        } else if installed.iter().any(|l| crate::same_plugin_path(l, &repo)) {
                            Held::Installed
                        } else {
                            Held::Fresh
                        };
                        // Default to taking what you do not already have. Ticking everything
                        // would offer to re-add entries that are already yours; ticking nothing
                        // makes the common case — "give me the rest" — a row-by-row chore.
                        let picked = held != Held::Listed;
                        AdoptRow {
                            entry,
                            held,
                            picked,
                        }
                    })
                    .collect();
                self.from = spec;
                self.cursor = 0;
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn toggle(&mut self) {
        if let Some(r) = self.rows.get_mut(self.cursor) {
            r.picked = !r.picked;
        }
    }

    fn taken(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|r| r.picked)
            .map(|r| r.entry.clone())
            .collect()
    }

    fn move_cursor(&mut self, down: bool) {
        if down {
            if self.cursor + 1 < self.rows.len() {
                self.cursor += 1;
            }
        } else {
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    /// How many lines fit and which is at the top — shared by drawing and clicking.
    fn window(&self, height: u16) -> (usize, usize) {
        let visible = (height as usize).saturating_sub(6).max(1);
        let start = if self.cursor >= visible {
            self.cursor - visible + 1
        } else {
            0
        };
        (visible, start)
    }

    fn row_at(&self, screen_row: u16, height: u16) -> Option<usize> {
        let (visible, start) = self.window(height);
        let y = screen_row as usize;
        if y < LIST_TOP {
            return None;
        }
        let idx = start + (y - LIST_TOP);
        (y - LIST_TOP < visible && idx < self.rows.len()).then_some(idx)
    }
}

struct MarketplaceUpdate {
    entries: Vec<crate::registry::Entry>,
    note: String,
    installed: Option<Vec<Installed>>,
}

type MarketplaceResult = Result<MarketplaceUpdate, String>;

/// `Default` so tests can build one from just the rows they care about; this struct grows a
/// field per view, and every fixture should not have to know about all of them.
#[derive(Default)]
struct App {
    theme: Theme,
    palette: Option<Palette>,
    theme_picker: Option<theme_picker::Picker>,
    rows: Vec<Row>,
    /// The point-in-time workspace in which Herdr opened this pane, when available.
    workspace_context: Option<crate::context::PluginContext>,
    /// A valid project-scoped list discovered from that workspace, when present.
    workspace_profile: Option<crate::profile::WorkspaceProfile>,
    /// A profile path was found but could not be parsed safely. It is kept separate from the
    /// normal list error so the global list can still be shown and used.
    profile_error: Option<String>,
    /// The profile preview is modal; discovery itself never opens it or changes state.
    profile_open: bool,
    /// An explicit profile operation waiting for the user's y/n decision.
    pending_profile: Option<ProfileAction>,
    /// Set when Herdr supplied malformed context but the pane can still operate safely.
    context_warning: Option<String>,
    /// The last supported worktree event for this same workspace, if one was recorded.
    last_event: Option<crate::context::PluginEvent>,
    /// Present while the marketplace browser is open; the pane draws that instead of the list.
    browser: Option<crate::browse::Browser>,
    marketplace_installed: Option<Vec<Installed>>,
    marketplace_refresh: Option<Receiver<MarketplaceResult>>,
    /// Present while the extras picker is open, for the same reason.
    extras: Option<ExtrasPicker>,
    /// Present while the focused-agent recommendations are open.
    recommendations: Option<RecommendationsPicker>,
    /// Present while reading someone else's list.
    adopt: Option<AdoptPicker>,
    /// `?` — the full keymap. The footer only has room for the common half.
    help: Option<usize>,
    /// Open details for the row at this index: what the plugin does and how to reach it.
    detail_of: Option<usize>,
    /// Which action is highlighted in the details view.
    detail_cursor: usize,
    detail_scroll: usize,
    /// The read-only pane never shares scroll bounds with the command list.
    provenance_scroll: Option<usize>,
    /// Recent command logs for the selected plugin. This is a modal overlay so the list/detail
    /// cursor remains where the user left it when they go back.
    log_view: Option<LogView>,
    /// Machine health is a separate modal: its rows have their own navigation and selection.
    machine_view: Option<MachineView>,
    /// An operation is held until the confirmation screen names the exact target.
    pending_machine: Option<(usize, MachineAction)>,
    /// Set while waiting for the letter to bind an action to.
    awaiting_bind: bool,
    /// A binding chosen but not yet written, while the user confirms.
    ///
    /// Writing to `config.toml` cannot be sandboxed: the pane is launched by herdr, so an
    /// environment variable set in a shell never reaches it, and there is no "try it against
    /// a copy" mode to offer. The only honest safeguard is to show exactly what will be
    /// appended, and to where, before touching the file.
    pending_bind: Option<PendingBind>,
    cursor: usize,
    /// Set when a refresh fails, so the pane explains itself instead of showing an empty list.
    error: Option<String>,
    /// A rejected bundle is not empty; only independent installed facts can be shown.
    bundle_error: Option<String>,
    /// The observed contents and their logical location, not the target of a working link.
    bundle: Option<crate::ObservedBundle>,
    /// Result of the last instant action (`a`/`d`), shown until the next keypress. Editing the
    /// list is fast and touches only a file, so it stays in the pane rather than dropping out
    /// of the alternate screen the way `sync` does.
    flash: Option<String>,
}

struct PendingBind {
    row_key: RowKey,
    plugin_id: String,
    target: crate::BindTarget,
    key: String,
}

impl PendingBind {
    fn matches(&self, row: &Row) -> bool {
        let Some(detail) = row.detail_for(&self.row_key, &self.plugin_id) else {
            return false;
        };
        match &self.target {
            crate::BindTarget::Action(id) => detail.actions.iter().any(|(action, _)| action == id),
            crate::BindTarget::Pane(id) => detail.panes.iter().any(|(pane, _, _)| pane == id),
        }
    }
}

#[derive(Clone, Copy)]
enum LifecycleAction {
    Uninstall,
    Enable,
    Disable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileAction {
    Sync,
    Restore,
    Merge,
}

impl App {
    fn load(theme: Theme) -> App {
        let mut app = App {
            theme,
            ..App::default()
        };
        app.read_context();
        app.read_main_snapshot(ConfigLookup::Cached);
        app
    }

    fn read_context(&mut self) {
        let context = crate::context::read_context_from_env();
        self.workspace_context = context.context;
        self.last_event = self
            .workspace_context
            .as_ref()
            .and_then(crate::context::last_event_for);
        self.context_warning = context.warning;
        (self.workspace_profile, self.profile_error) =
            match crate::profile::discover(self.workspace_context.as_ref()) {
                Ok(profile) => (profile, None),
                Err(error) => (None, Some(error)),
            };
    }

    fn read_main_snapshot(&mut self, lookup: ConfigLookup) {
        let bundle = crate::observe_bundle(lookup);
        // The compatibility check is local, but the version comes from herdr itself. Read it
        // once for the whole refresh rather than once per installed plugin.
        let herdr_version = current_herdr_version();
        // Cached only: `false` never fetches. If nothing is cached the update column is
        // simply absent, which is better than making every pane open hit the network.
        let market = crate::registry::cached_entries();
        let installed = installed_plugins();
        let rows = installed
            .as_ref()
            .map(|installed| {
                rows_from_bundle(
                    bundle.as_ref().ok().map(crate::ObservedBundle::lines),
                    installed,
                    &market,
                    herdr_version,
                )
            })
            .unwrap_or_default();
        self.replace_main_snapshot(bundle, installed, rows);
    }

    fn replace_main_snapshot(
        &mut self,
        bundle: Result<crate::ObservedBundle, crate::BundleError>,
        installed: Result<Vec<Installed>, String>,
        rows: Vec<Row>,
    ) {
        self.cursor = self
            .selected()
            .and_then(|row| {
                unique_row(&self.rows, &row.key)?;
                unique_row(&rows, &row.key)
            })
            .unwrap_or_else(|| self.cursor.min(rows.len().saturating_sub(1)));
        self.rows = rows;
        self.detail_of = None;
        self.detail_cursor = 0;
        self.detail_scroll = 0;
        self.provenance_scroll = None;
        self.log_view = None;
        self.awaiting_bind = false;
        self.pending_bind = None;
        self.bundle_error = bundle.as_ref().err().map(bundle_read_error);
        self.bundle = bundle.ok();
        self.error = match &installed {
            Ok(installed) if installed.is_empty() => self.bundle_error.clone(),
            Ok(_) => None,
            Err(error) => Some(match &self.bundle_error {
                Some(bundle) => format!("{bundle}; installed registry: {error}"),
                None => error.clone(),
            }),
        };
        self.marketplace_installed = installed.ok();
    }

    fn refresh(&mut self) {
        self.read_context();
        self.read_main_snapshot(ConfigLookup::Refresh);
    }

    /// Open a machine snapshot, sharing its local observation with the ordinary pane. Remote
    /// failures stay in their own entries and cannot change local rows.
    fn open_machine_view(&mut self) {
        self.read_machine_view(ConfigLookup::Cached);
    }

    fn read_machine_view(&mut self, lookup: ConfigLookup) {
        self.machine_view = None;
        self.pending_machine = None;
        let bundle = crate::observe_bundle(lookup);
        let installed = match installed_plugins() {
            Ok(installed) => installed,
            Err(error) => {
                self.flash = Some(format!("could not read machine health: {error}"));
                self.replace_main_snapshot(bundle, Err(error), Vec::new());
                return;
            }
        };
        let market = crate::registry::cached_entries();
        let collection =
            crate::machine::collect_machine_health(&installed, current_herdr_version());
        let view = MachineView::new(
            collection,
            bundle.as_ref().map(crate::ObservedBundle::lines),
            &market,
        );
        let rows = view
            .entries
            .iter()
            .find(|entry| entry.health.profile.is_none())
            .map(|entry| entry.rows.clone())
            .unwrap_or_default();
        self.replace_main_snapshot(bundle, Ok(installed), rows);
        self.machine_view = Some(view);
        self.flash = None;
    }

    fn reload_machine_view(&mut self) {
        self.read_machine_view(ConfigLookup::Refresh);
        if self
            .machine_view
            .as_ref()
            .is_some_and(|view| view.bundle_error.is_none())
        {
            self.flash = Some("re-read local and saved-machine status".to_string());
        }
    }

    fn request_machine_action(&mut self, action: MachineAction) {
        let Some(view) = self.machine_view.as_ref() else {
            return;
        };
        let index = view.selected_index();
        let Some(entry) = view.entries.get(index) else {
            return;
        };
        if entry.health.profile.is_none() && view.bundle_error.is_some() {
            self.flash = Some("Local operation unavailable · bundle snapshot rejected".into());
            return;
        }
        match entry.health.connection {
            crate::machine::MachineConnection::Local
            | crate::machine::MachineConnection::Connected => {}
            crate::machine::MachineConnection::Disconnected => {
                self.flash = Some(format!(
                    "{} is disconnected — no operation was sent",
                    machine_target(entry)
                ));
                return;
            }
            crate::machine::MachineConnection::Incompatible => {
                self.flash = Some(format!(
                    "{} is incompatible — no operation was sent",
                    machine_target(entry)
                ));
                return;
            }
            crate::machine::MachineConnection::Disabled => {
                self.flash = Some(format!(
                    "{} is disabled — no operation was sent",
                    machine_target(entry)
                ));
                return;
            }
        }

        if entry.health.profile.is_some()
            && entry
                .health
                .installed
                .iter()
                .find(|plugin| plugin.plugin_id == crate::PLUGIN_ID)
                .is_some_and(|plugin| !plugin.enabled)
        {
            self.flash = Some(format!(
                "herdr-lazy is disabled on {} — no operation was sent",
                machine_target(entry)
            ));
            return;
        }

        if entry.health.profile.is_some()
            && crate::machine::action_for(&entry.health.action_ids, action.action_base()).is_none()
        {
            self.flash = Some(format!(
                "{} action is unavailable on {} — update herdr-lazy on that machine first",
                action.label(),
                machine_target(entry)
            ));
            return;
        }
        self.pending_machine = Some((index, action));
    }

    /// Run only the profile named by the confirmation screen. Remote actions are invoked through
    /// Herdr's machine dispatcher; they are never emulated by changing local plugin files.
    fn commit_machine_action(&mut self) -> io::Result<()> {
        let Some((index, action)) = self.pending_machine.take() else {
            return Ok(());
        };
        let Some(view) = self.machine_view.as_ref() else {
            self.flash = Some("machine view is no longer open".to_string());
            return Ok(());
        };
        let Some(entry) = view.entries.get(index) else {
            self.flash = Some("selected machine is no longer available".to_string());
            return Ok(());
        };
        let target = machine_target(entry);
        let profile = entry.health.profile.clone();
        let action_id = profile.as_ref().and_then(|_| {
            crate::machine::action_for(&entry.health.action_ids, action.action_base())
        });

        if profile.is_none() && !self.require_current_bundle() {
            return Ok(());
        }
        self.machine_view = None;
        let mut outcome: Option<Result<(), String>> = None;
        suspended(|| {
            outcome = Some(match profile {
                None => match action {
                    MachineAction::Sync => crate::cmd_sync(false, &[])
                        .map_err(|error| format!("could not sync: {}", error)),
                    MachineAction::Update => crate::cmd_update(&[])
                        .map_err(|error| format!("could not update: {}", error)),
                },
                Some(profile) => match action_id {
                    Some(action_id) => {
                        match crate::machine::invoke_machine_action(&profile.id, &action_id) {
                            Ok(output) => {
                                let output = truncate_log_output(&sanitize_log_output(&output));
                                if !output.trim().is_empty() {
                                    println!("{}", output);
                                }
                                Ok(())
                            }
                            Err(error) => Err(error),
                        }
                    }
                    None => Err("machine action is no longer available".to_string()),
                },
            });
        })?;
        let outcome = outcome.unwrap_or_else(|| Err("operation did not run".to_string()));

        // Re-read after returning to the pane. Herdr action invocation is asynchronous, so this
        // may still show `running`; the log result remains visible and can be refreshed with r.
        self.read_machine_view(ConfigLookup::Refresh);
        self.flash = Some(machine_action_notification(action, &target, outcome));
        Ok(())
    }

    fn selected(&self) -> Option<&Row> {
        self.rows.get(self.cursor)
    }

    fn listed_repositories(&mut self) -> Option<Vec<String>> {
        if !self.require_current_bundle() {
            return None;
        }
        Some(
            self.bundle
                .as_ref()?
                .lines()
                .iter()
                .map(|line| Spec::parse(line).repo)
                .collect(),
        )
    }

    /// Render workspace information when the user asks for the detailed keymap. The values were
    /// cleaned while parsing Herdr's payload, and the event name is limited to known constants,
    /// so this remains safe to write directly into the terminal.
    fn context_suffix(&self) -> String {
        let Some(context) = self.workspace_context.as_ref() else {
            return if self.context_warning.is_some() {
                " · workspace context unavailable".to_string()
            } else {
                String::new()
            };
        };
        let Some(mut summary) = context.summary() else {
            return if self.context_warning.is_some() {
                " · workspace context unavailable".to_string()
            } else {
                String::new()
            };
        };
        if let Some(event) = &self.last_event {
            summary.push_str(&format!(" · last {}", event.name));
        }
        if self.context_warning.is_some() {
            summary.push_str(" · context fallback");
        }
        format!(" · {}", summary)
    }

    fn profile_suffix(&self) -> String {
        if self.workspace_profile.is_some() {
            " · [p] project profile".to_string()
        } else if self.profile_error.is_some() {
            " · [p] invalid project profile".to_string()
        } else {
            String::new()
        }
    }

    fn recommendation_info(&self) -> Option<(crate::recommendations::Agent, usize)> {
        let agent = self
            .workspace_context
            .as_ref()?
            .focused_pane_agent
            .as_deref()?;
        let recommendations = crate::recommendations::for_agent(agent)?;
        let available = recommendations
            .items
            .iter()
            .filter(|recommendation| crate::extras::find(recommendation.extra_id).is_some())
            .count();
        (available > 0).then_some((recommendations.agent, available))
    }

    fn recommendation_suffix(&self) -> String {
        let Some((agent, count)) = self.recommendation_info() else {
            return String::new();
        };
        let noun = if count == 1 {
            "recommendation"
        } else {
            "recommendations"
        };
        format!(" · [n] {} {} for {}", count, noun, agent.label())
    }

    fn help_context(&self) -> String {
        [
            self.context_suffix(),
            self.profile_suffix(),
            self.recommendation_suffix(),
        ]
        .concat()
    }

    fn global_specs(&self) -> Vec<Spec> {
        self.rows
            .iter()
            .filter_map(|row| row.listed_as.as_deref().map(Spec::parse))
            .collect()
    }

    fn profile_diff(&self) -> Option<crate::profile::ProfileDiff> {
        let profile = self.workspace_profile.as_ref()?;
        Some(crate::profile::diff(&profile.specs, &self.global_specs()))
    }

    fn open_profile(&mut self) {
        if self.workspace_profile.is_some() || self.profile_error.is_some() {
            self.profile_open = true;
            self.pending_profile = None;
            self.flash = None;
        } else {
            self.flash = Some(
                "no workspace profile found — expected .herdr-lazy/plugins.list in the workspace"
                    .to_string(),
            );
        }
    }

    fn request_profile_action(&mut self, action: ProfileAction) {
        let Some(profile) = self.workspace_profile.as_ref() else {
            self.flash = Some(
                self.profile_error
                    .clone()
                    .unwrap_or_else(|| "no valid workspace profile to apply".to_string()),
            );
            return;
        };
        if action == ProfileAction::Restore
            && !matches!(profile.lock_status, crate::profile::LockStatus::Ready(_))
        {
            self.flash = Some(match &profile.lock_status {
                crate::profile::LockStatus::Missing => {
                    "no profile lockfile yet — sync the profile first".to_string()
                }
                crate::profile::LockStatus::Invalid(error) => {
                    format!("profile lockfile is invalid — {}", error)
                }
                crate::profile::LockStatus::Ready(_) => unreachable!(),
            });
            return;
        }
        if action == ProfileAction::Merge {
            let Some(diff) = self.profile_diff() else {
                return;
            };
            if diff.additions.is_empty() && diff.pin_changes.is_empty() {
                self.flash = Some("the profile adds nothing new to your global list".to_string());
                return;
            }
        }
        self.pending_profile = Some(action);
        self.flash = None;
    }

    /// Confirmed profile actions are the only path from discovery to an install or list edit.
    fn commit_profile_action(&mut self) -> io::Result<()> {
        let Some(action) = self.pending_profile.take() else {
            return Ok(());
        };
        let Some(profile) = self.workspace_profile.clone() else {
            self.profile_open = false;
            self.flash = Some("workspace profile is no longer available".to_string());
            return Ok(());
        };
        let profile = match crate::profile::discover_at(&profile.root) {
            Ok(Some(profile)) => profile,
            Ok(None) => {
                self.profile_open = false;
                self.flash = Some("workspace profile was removed before applying it".to_string());
                return Ok(());
            }
            Err(error) => {
                self.profile_open = false;
                self.flash = Some(format!("workspace profile is no longer valid: {}", error));
                return Ok(());
            }
        };

        match action {
            ProfileAction::Merge => {
                if !self.require_current_bundle() {
                    return Ok(());
                }
                let result = crate::merge_specs_into_global_list(&profile.specs);
                self.profile_open = false;
                self.refresh();
                self.flash = Some(match result {
                    Ok(result) => {
                        let mut changed = Vec::new();
                        if result.added > 0 {
                            changed.push(format!("{} added", result.added));
                        }
                        if result.updated > 0 {
                            changed.push(format!("{} pin(s) updated", result.updated));
                        }
                        format!("merged profile into your list ({})", changed.join(", "))
                    }
                    Err(error) => format!("could not merge profile: {}", error),
                });
            }
            ProfileAction::Sync | ProfileAction::Restore => {
                self.profile_open = false;
                let mut result = None;
                suspended(|| {
                    result = Some(match action {
                        ProfileAction::Sync => crate::cmd_sync_profile(&profile),
                        ProfileAction::Restore => crate::cmd_restore_profile(&profile),
                        ProfileAction::Merge => unreachable!(),
                    });
                })?;
                self.refresh();
                self.flash = Some(match result.expect("profile action ran") {
                    Ok(()) => match action {
                        ProfileAction::Sync => "workspace profile synced".to_string(),
                        ProfileAction::Restore => "workspace profile lock restored".to_string(),
                        ProfileAction::Merge => unreachable!(),
                    },
                    Err(error) => format!("profile action failed: {}", error),
                });
            }
        }
        Ok(())
    }

    /// Used by both Details and dispatch. Missing evidence in the original
    /// snapshot cannot be supplied by a later read.
    fn operation_record(&self, idx: usize) -> Result<&crate::operation::Record, &'static str> {
        let row = &self.rows[idx];
        if unique_row(&self.rows, &row.key) != Some(idx) {
            return Err("Read-only · multiple rows match this plugin");
        }
        row.plugin_detail()
            .and_then(|detail| detail.operation.as_ref())
            .ok_or("Read-only · Herdr did not provide a usable installation identity")
    }

    /// Reapply the normal row nomination to a fresh inventory and the same
    /// observed list. Neither the lock nor Marketplace cache is consulted here.
    fn confirmed(&self, idx: usize, target: Option<&crate::BindTarget>) -> bool {
        let Ok(bundle) = crate::observe_bundle(ConfigLookup::Probe) else {
            return false;
        };
        if self.bundle.as_ref() != Some(&bundle) {
            return false;
        }
        let Ok(installed) = installed_plugins() else {
            return false;
        };
        self.inventory_confirms(&[idx], target, &installed)
    }

    /// Compare every requested row with the same inventory before the first
    /// command. A stale selection must not leave a partially applied batch.
    fn inventory_confirms(
        &self,
        indices: &[usize],
        target: Option<&crate::BindTarget>,
        installed: &[Installed],
    ) -> bool {
        use crate::plugin_trust::{registry_identity, BundleEvidence, InstalledSnapshot};
        let Some(bundle) = &self.bundle else {
            return false;
        };
        let snapshot = InstalledSnapshot::new(installed);
        let evidence = BundleEvidence::new(bundle.lines().iter().map(String::as_str));
        indices.iter().all(|&idx| {
            let Some(origin) = self.rows.get(idx) else {
                return false;
            };
            let Some(detail) = origin.plugin_detail() else {
                return false;
            };
            let Ok(record) = self.operation_record(idx) else {
                return false;
            };
            let nominee = match &origin.key {
                RowKey::Listed(line) => {
                    // The same list and unique row were checked above, so idx
                    // still names the original request, including its ref.
                    let exact = evidence.listed_record(idx, &snapshot);
                    listed_hit(&Spec::parse(line), installed)
                        .filter(|p| evidence.allows_listed(idx, &snapshot, p, exact))
                }
                RowKey::Direct { plugin_id, scope } => installed
                    .iter()
                    .find(|p| &p.plugin_id == plugin_id)
                    .filter(|p| {
                        let identity = registry_identity(p);
                        identity.scope() == scope.as_deref()
                            && evidence.allows_direct(&snapshot, p, &identity)
                            && !bundle
                                .lines()
                                .iter()
                                .any(|line| p.matches(&Spec::parse(line)) != Match::None)
                    }),
            };
            nominee
                .filter(|p| p.plugin_id == detail.plugin_id)
                .and_then(|p| p.operation.as_ref())
                .is_some_and(|now| record.confirms(now, target))
        })
    }

    fn open_logs(&mut self) {
        self.open_logs_for(self.cursor);
    }

    fn open_logs_for(&mut self, idx: usize) {
        let row = self.rows.get(idx);
        let Some((row, detail)) =
            row.and_then(|row| row.plugin_detail().map(|detail| (row, detail)))
        else {
            let message = if self.bundle_error.is_some() {
                "Logs unavailable · bundle snapshot rejected"
            } else if row.is_some_and(|row| row.installed.is_some()) {
                "Logs unavailable · plugin identity is uncertain"
            } else {
                "logs are only available for an installed plugin"
            };
            self.flash = Some(message.to_string());
            return;
        };

        if let Err(reason) = self.operation_record(idx) {
            self.flash = Some(reason.into());
            return;
        }
        if !self.confirmed(idx, None) {
            self.flash = Some("Logs not confirmed · refresh with Ctrl+R".into());
            return;
        }
        let plugin_id = detail.plugin_id.clone();
        self.flash = None;
        let mut view = LogView::from_result(plugin_id.clone(), crate::plugin_logs(&plugin_id));
        view.row_key = Some(row.key.clone());
        self.log_view = Some(view);
    }

    fn reload_logs(&mut self) {
        let Some(view) = self.log_view.take() else {
            return;
        };
        // A full refresh clears every modal. Keep the original snapshot
        // instead so open_logs_for can compare it with the new installation.
        if let Some(idx) = view.originating_row(&self.rows) {
            self.open_logs_for(idx);
        } else {
            self.flash = Some("Logs not confirmed · refresh with Ctrl+R".into());
        }
    }

    fn scroll_logs(&mut self, amount: isize, visible: usize, width: usize) {
        if let Some(view) = self.log_view.as_mut() {
            view.scroll_by(amount, visible, width);
        }
    }

    fn seek_logs(&mut self, end: bool, visible: usize, width: usize) {
        if let Some(view) = self.log_view.as_mut() {
            view.scroll_to(end, visible, width);
        }
    }

    /// How many rows fit, and which one is at the top. Used by both drawing and clicking.
    fn list_window(&self, height: u16) -> (usize, usize) {
        let top = managed_list::list_top(height);
        let visible = usize::from(footer_start_row(height))
            .saturating_sub(top + 1)
            .max(1);
        let start = self.cursor.saturating_sub(visible - 1);
        (visible, start)
    }

    /// Which row is under this screen line, if any.
    fn row_at(&self, screen_row: u16, height: u16) -> Option<usize> {
        if self.error.is_some() || height == 0 {
            return None;
        }
        let (visible, start) = self.list_window(height);
        let offset = usize::from(screen_row).checked_sub(managed_list::list_top(height))?;
        let idx = start + offset;
        (offset < visible && idx < self.rows.len()).then_some(idx)
    }

    fn open_detail(&mut self) {
        let lock = self.detail_lock_path();
        self.open_detail_at(lock.as_deref());
    }

    fn detail_lock_path(&self) -> Option<std::path::PathBuf> {
        self.bundle
            .as_ref()
            .map(|bundle| crate::lock_beside(&bundle.path))
    }

    #[cfg(test)]
    fn open_detail_with_lock(&mut self, path: &std::path::Path) {
        self.open_detail_at(Some(path));
    }

    fn show_detail(&mut self, idx: usize, path: Option<&std::path::Path>) {
        // Lock facts are observational and never change the row's authorized payload.
        let lock = path.and_then(|path| crate::lockfile::read_text(path, false).ok());
        self.rows[idx].trust.set_lock(lock.as_deref());
        self.detail_of = Some(idx);
        self.detail_cursor = 0;
        self.detail_scroll = 0;
        self.provenance_scroll = None;
        self.flash = None;
    }

    fn open_detail_at(&mut self, path: Option<&std::path::Path>) {
        if self.selected().is_none() {
            return;
        }
        self.show_detail(self.cursor, path);
    }

    /// Bind the highlighted action to `prefix+shift+<letter>`.
    ///
    /// Shift is not negotiable here: herdr's own defaults live on `prefix+<letter>`, and this
    /// cannot see them (the CLI does not expose them), so the one thing it can do is stay out
    /// of that space entirely. Conflicts with the user's own bindings are detected.
    /// Everything in this plugin that a key could be bound to, in the order shown.
    ///
    /// Actions first, then panes. Panes are included because four of the seven plugins in the
    /// default set expose only a pane — leaving them unbindable would mean the feature does
    /// not work for most of what a new user has installed.
    fn bindable(d: &PluginDetail) -> Vec<(crate::BindTarget, String)> {
        let mut out: Vec<(crate::BindTarget, String)> = d
            .actions
            .iter()
            .map(|(id, title)| {
                (
                    crate::BindTarget::Action(id.clone()),
                    if title.is_empty() {
                        id.clone()
                    } else {
                        title.clone()
                    },
                )
            })
            .collect();
        out.extend(d.panes.iter().map(|(id, title, _)| {
            (
                crate::BindTarget::Pane(id.clone()),
                if title.is_empty() {
                    id.clone()
                } else {
                    title.clone()
                },
            )
        }));
        out
    }

    fn bind_selected(&mut self, letter: char) {
        let Some(idx) = self.detail_of else { return };
        let Some(row) = self.rows.get(idx) else {
            return;
        };
        let Some(d) = row.plugin_detail() else {
            return;
        };
        let Some((target, _)) = Self::bindable(d).into_iter().nth(self.detail_cursor) else {
            return;
        };
        if !d
            .operation
            .as_ref()
            .is_some_and(|record| record.has_target(&target))
        {
            self.flash = Some("Binding not confirmed · refresh with Ctrl+R".into());
            return;
        }
        let key = format!("prefix+shift+{}", letter.to_ascii_lowercase());
        // Check for a conflict now, so the confirmation screen is never shown for a binding
        // that would be refused anyway.
        if let Err(msg) = crate::check_bind_conflict(&key) {
            self.flash = Some(msg);
            return;
        }
        self.pending_bind = Some(PendingBind {
            row_key: row.key.clone(),
            plugin_id: d.plugin_id.clone(),
            target,
            key,
        });
    }

    /// `y` on the confirmation screen.
    fn commit_bind(&mut self) {
        let Some(bind) = self.pending_bind.take() else {
            return;
        };
        if !self.detail_of.is_some_and(|idx| {
            self.rows.get(idx).is_some_and(|row| bind.matches(row))
                && self.confirmed(idx, Some(&bind.target))
        }) {
            self.flash = Some("Binding not confirmed · refresh with Ctrl+R".into());
            return;
        }
        self.flash = Some(
            match crate::bind_action(&bind.plugin_id, &bind.target, &bind.key) {
                Ok(msg) | Err(msg) => msg,
            },
        );
    }

    fn run_detail_action(&mut self) {
        let Some(idx) = self.detail_of else { return };
        let Some(d) = self.rows.get(idx).and_then(Row::plugin_detail) else {
            return;
        };
        let Some((target, _)) = Self::bindable(d).into_iter().nth(self.detail_cursor) else {
            self.flash = Some("nothing to run".to_string());
            return;
        };
        if !self.confirmed(idx, Some(&target)) {
            self.flash = Some("Target not confirmed · refresh with Ctrl+R".into());
            return;
        }
        self.flash = Some(match &target {
            crate::BindTarget::Action(id) => crate::invoke_action(&d.plugin_id, id),
            crate::BindTarget::Pane(id) => crate::open_pane(&d.plugin_id, id),
        });
    }

    fn any_picked(&self) -> bool {
        self.rows.iter().any(|r| r.picked)
    }

    /// Rows a bulk action applies to: the ticked ones, or the cursor row when none are.
    ///
    /// This is what makes selection optional — every operation keeps working exactly as it
    /// did for someone who never touches the checkbox.
    fn targets(&self) -> Vec<usize> {
        if self.any_picked() {
            self.rows
                .iter()
                .enumerate()
                .filter(|(_, r)| r.picked)
                .map(|(i, _)| i)
                .collect()
        } else {
            vec![self.cursor]
        }
    }

    /// Tick or untick the row under the cursor, and stay there.
    ///
    /// An earlier version advanced the cursor afterwards, on the theory that ticking a run of
    /// rows should be one repeated key. That broke the thing a checkbox promises: press again
    /// and it comes back off. Pressing twice ticked two different rows instead, which is not
    /// what any checkbox anywhere does. `j` is right there for moving.
    fn toggle_pick(&mut self) {
        if let Some(r) = self.rows.get_mut(self.cursor) {
            r.picked = !r.picked;
        }
    }

    fn clear_picks(&mut self) {
        for r in self.rows.iter_mut() {
            r.picked = false;
        }
    }

    /// Local commands use the location cached when this view was loaded.
    /// Recheck both that location and the selection before allowing changes.
    fn require_current_bundle(&mut self) -> bool {
        let reason = match crate::observe_bundle(ConfigLookup::Probe) {
            Ok(current) if self.bundle.as_ref() == Some(&current) => return true,
            Ok(_) if self.adopt.is_some() || self.browser.is_some() => {
                "Plugin list changed · Esc then Ctrl+R".to_string()
            }
            Ok(_) => "Plugin list changed · refresh with Ctrl+R".to_string(),
            Err(error) => bundle_read_error(&error),
        };
        self.flash = Some(reason);
        false
    }

    /// Install every target that needs it, in one pass out of the alternate screen.
    fn install_targets(&mut self) -> io::Result<()> {
        if !self.require_current_bundle() {
            return Ok(());
        }
        let repos: Vec<String> = self
            .targets()
            .iter()
            .filter_map(|&i| self.rows.get(i))
            .filter(|r| r.listed_as.is_some())
            .filter_map(|r| r.slug.clone())
            .collect();
        if repos.is_empty() {
            self.flash = Some("nothing selected is in your list — press a to adopt".to_string());
            return Ok(());
        }
        let args: Vec<&str> = repos.iter().map(|s| s.as_str()).collect();
        suspended(|| {
            let _ = crate::cmd_sync(false, &args);
        })?;
        self.clear_picks();
        self.refresh();
        Ok(())
    }

    fn update_targets(&mut self) -> io::Result<()> {
        if !self.require_current_bundle() {
            return Ok(());
        }
        let repos: Vec<String> = self
            .targets()
            .iter()
            .filter_map(|&i| self.rows.get(i))
            .filter(|r| r.listed_as.is_some())
            .filter_map(|r| r.slug.clone())
            .collect();
        if repos.is_empty() {
            self.flash = Some("nothing selected is in your list".to_string());
            return Ok(());
        }
        let args: Vec<&str> = repos.iter().map(|s| s.as_str()).collect();
        suspended(|| {
            let _ = crate::cmd_update(&args);
        })?;
        self.clear_picks();
        self.refresh();
        Ok(())
    }

    /// Check the entire selection before issuing any command. Once a command
    /// has run, check the next installation again before using its original ID.
    fn apply_lifecycle(&mut self, action: LifecycleAction) {
        if !self.require_current_bundle() {
            return;
        }
        let indices: Vec<_> = self
            .targets()
            .into_iter()
            .filter(|&i| {
                let row = &self.rows[i];
                row.installed.is_some()
                    && match action {
                        LifecycleAction::Uninstall => true,
                        LifecycleAction::Enable => row.enabled != Some(true),
                        LifecycleAction::Disable => row.enabled != Some(false),
                    }
            })
            .collect();
        if indices.is_empty() {
            self.flash = Some(
                match action {
                    LifecycleAction::Uninstall => "nothing selected is installed",
                    LifecycleAction::Enable => "nothing selected needs enabling",
                    LifecycleAction::Disable => "nothing selected needs disabling",
                }
                .into(),
            );
            return;
        }
        if !installed_plugins().is_ok_and(|now| self.inventory_confirms(&indices, None, &now)) {
            self.flash = Some("Selection not confirmed · refresh with Ctrl+R".into());
            return;
        }

        let mut seen = std::collections::HashSet::new();
        let mut done = 0;
        let mut errors = Vec::new();
        for i in indices {
            let Some((id, kind)) = &self.rows[i].installed else {
                continue;
            };
            if !seen.insert(id) {
                continue;
            }
            if seen.len() > 1 && !self.confirmed(i, None) {
                errors.insert(0, "stopped · next installation not confirmed".into());
                break;
            }
            let result = match action {
                LifecycleAction::Uninstall => {
                    let msg = crate::uninstall_plugin(id, kind);
                    if msg.starts_with("uninstalled") {
                        Ok(())
                    } else {
                        Err(msg)
                    }
                }
                LifecycleAction::Enable => crate::set_plugin_enabled(id, true),
                LifecycleAction::Disable => crate::set_plugin_enabled(id, false),
            };
            match result {
                Ok(()) => done += 1,
                Err(msg) => errors.push(msg),
            }
        }
        let verb = match action {
            LifecycleAction::Uninstall => "uninstalled",
            LifecycleAction::Enable => "enabled",
            LifecycleAction::Disable => "disabled",
        };
        self.flash = Some(if errors.is_empty() {
            format!("{verb} {done}")
        } else {
            format!("{verb} {done} · {}", errors.join(" · "))
        });
        self.clear_picks();
        self.refresh();
    }

    /// Adopt every target that is installed but unlisted.
    fn adopt_targets(&mut self) {
        if !self.require_current_bundle() {
            return;
        }
        let names: Vec<String> = self
            .targets()
            .iter()
            .filter_map(|&i| self.rows.get(i))
            .filter(|r| r.listed_as.is_none())
            .filter_map(|r| r.slug.clone())
            .collect();
        if names.is_empty() {
            self.flash = Some("nothing selected to adopt".to_string());
            return;
        }
        let mut added = 0;
        for n in &names {
            if crate::add_to_list(n).is_ok() {
                added += 1;
            }
        }
        self.flash = Some(format!("added {} to your list", added));
        self.clear_picks();
        self.refresh();
    }

    /// `r` — put the targets back to the commits in the lockfile.
    fn restore_targets(&mut self) -> io::Result<()> {
        if !self.require_current_bundle() {
            return Ok(());
        }
        let repos: Vec<String> = self
            .targets()
            .iter()
            .filter_map(|&i| self.rows.get(i))
            .filter_map(|r| r.slug.clone())
            .collect();
        if repos.is_empty() {
            self.flash = Some("nothing selected the lock can describe".to_string());
            return Ok(());
        }
        let args: Vec<&str> = repos.iter().map(|s| s.as_str()).collect();
        suspended(|| {
            let _ = crate::cmd_restore(&args);
        })?;
        self.clear_picks();
        self.refresh();
        Ok(())
    }

    /// Mouse: click ticks a row, wheel scrolls.
    ///
    /// herdr's ecosystem leans on the mouse — the most-used plugins advertise being clickable
    /// — so a pane that only takes keys feels out of place. Everything here is additive: no
    /// keyboard behaviour changes, and nothing is only reachable by mouse.
    ///
    /// Deliberately conservative: a click only ticks a checkbox. Nothing is installed or
    /// removed until a separate key is pressed, so no misplaced click can change the machine.
    fn handle_mouse(&mut self, m: crossterm::event::MouseEvent, height: u16) -> io::Result<()> {
        use crossterm::event::{MouseButton, MouseEventKind};

        // The machine view is modal. A click can select or scroll its read-only rows, but it
        // cannot run an operation or tick a hidden local row.
        if self.pending_machine.is_some() {
            return Ok(());
        }
        if let Some(view) = self.machine_view.as_mut() {
            match m.kind {
                MouseEventKind::ScrollDown => {
                    if view.detail_of.is_some() {
                        view.move_plugin(true);
                    } else {
                        view.move_machine(true);
                    }
                }
                MouseEventKind::ScrollUp => {
                    if view.detail_of.is_some() {
                        view.move_plugin(false);
                    } else {
                        view.move_machine(false);
                    }
                }
                MouseEventKind::Down(MouseButton::Left) if view.detail_of.is_none() => {
                    let visible = (height as usize)
                        .saturating_sub(MACHINE_LIST_TOP + 4)
                        .max(1);
                    let start = if view.cursor >= visible {
                        view.cursor - visible + 1
                    } else {
                        0
                    };
                    let y = m.row as usize;
                    if y >= MACHINE_LIST_TOP {
                        let index = start + y - MACHINE_LIST_TOP;
                        if y - MACHINE_LIST_TOP < visible && index < view.entries.len() {
                            view.cursor = index;
                        }
                    }
                }
                _ => {}
            }
            return Ok(());
        }

        // The browser is a search field; scrolling it is useful, clicking rows less so, and
        // there is no safe "act" gesture while a query is being typed.
        if let Some(b) = self.browser.as_mut() {
            match m.kind {
                MouseEventKind::ScrollDown => b.move_down(),
                MouseEventKind::ScrollUp => b.move_up(),
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(index) = marketplace::Window::new(b.cursor, height).index_at(m.row)
                    {
                        if index < b.results().len() {
                            b.cursor = index;
                        }
                    }
                }
                _ => {}
            }
            b.clamp();
            return Ok(());
        }

        if let Some(a) = self.adopt.as_mut() {
            match m.kind {
                MouseEventKind::ScrollDown => a.move_cursor(true),
                MouseEventKind::ScrollUp => a.move_cursor(false),
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(i) = a.row_at(m.row, height) {
                        a.cursor = i;
                        a.toggle();
                        self.flash = None;
                    }
                }
                _ => {}
            }
            return Ok(());
        }

        // The picker is drawn over the list, so it must consume the mouse too — otherwise a
        // click lands on a row nobody can see, and the tick it leaves behind is still there
        // when the picker closes.
        if let Some(p) = self.extras.as_mut() {
            match m.kind {
                MouseEventKind::ScrollDown => p.move_cursor(true),
                MouseEventKind::ScrollUp => p.move_cursor(false),
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(line) = p.line_at(m.row, height) {
                        if p.focus(line) {
                            p.toggle();
                            self.flash = None;
                        }
                    }
                }
                _ => {}
            }
            return Ok(());
        }

        if let Some(p) = self.recommendations.as_mut() {
            match m.kind {
                MouseEventKind::ScrollDown => p.move_cursor(true),
                MouseEventKind::ScrollUp => p.move_cursor(false),
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(i) = p.row_at(m.row, height) {
                        p.cursor = i;
                        p.toggle();
                        self.flash = None;
                    }
                }
                _ => {}
            }
            return Ok(());
        }

        match m.kind {
            MouseEventKind::ScrollDown => {
                if self.cursor + 1 < self.rows.len() {
                    self.cursor += 1;
                }
            }
            MouseEventKind::ScrollUp => self.cursor = self.cursor.saturating_sub(1),
            MouseEventKind::Down(MouseButton::Left) => {
                // A click ticks the row, exactly as space does. It used to move the cursor,
                // and act on a second click — but once rows have checkboxes, "click to tick,
                // click again to untick" is the only reading anyone will expect. Running
                // something is then a deliberate second step (`i`, `u`, `x`), which also
                // means no single click can install or remove anything.
                if let Some(idx) = self.row_at(m.row, height) {
                    self.cursor = idx;
                    self.toggle_pick();
                    self.flash = None;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Open immediately from disk, refreshing in the background if needed.
    fn open_browser(&mut self, force_refresh: bool) {
        self.flash = None;
        if self.browser.is_none() {
            let Some(listed) = self.listed_repositories() else {
                return;
            };
            let (entries, note, fresh) = match crate::registry::browser_cache() {
                Some(cache) => (cache.entries, cache.note, cache.fresh),
                None => (Vec::new(), String::new(), false),
            };
            self.browser = Some(crate::browse::Browser::new(
                entries,
                note,
                listed,
                self.marketplace_installed.as_deref(),
            ));
            if fresh && !force_refresh {
                return;
            }
        }
        self.start_marketplace_refresh(move || {
            crate::registry::load(force_refresh).map(|(entries, note)| MarketplaceUpdate {
                entries,
                note,
                installed: installed_plugins().ok(),
            })
        });
    }

    fn start_marketplace_refresh(
        &mut self,
        load: impl FnOnce() -> MarketplaceResult + Send + 'static,
    ) {
        if self.marketplace_refresh.is_some() {
            return;
        }
        let (send, receive) = mpsc::channel();
        match std::thread::Builder::new()
            .name("marketplace".to_string())
            .spawn(move || {
                let _ = send.send(load());
            }) {
            Ok(_) => self.marketplace_refresh = Some(receive),
            Err(error) => self.apply_marketplace_result(Err(error.to_string())),
        }
    }

    fn poll_marketplace(&mut self) -> bool {
        let Some(receive) = self.marketplace_refresh.as_ref() else {
            return false;
        };
        let result = match receive.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("refresh worker stopped".to_string()),
        };
        self.marketplace_refresh = None;
        // Esc cancels delivery to the browser. Keep one worker slot until completion so
        // reopening or holding Ctrl+R cannot fan out more requests.
        if self.browser.is_none() {
            return false;
        }
        self.apply_marketplace_result(result);
        true
    }

    fn apply_marketplace_result(&mut self, result: MarketplaceResult) {
        let Some(browser) = self.browser.as_mut() else {
            return;
        };
        match result {
            Ok(update) => {
                self.marketplace_installed = update.installed;
                browser.replace_entries(
                    update.entries,
                    update.note,
                    self.marketplace_installed.as_deref(),
                );
            }
            Err(error) => {
                browser.source_note = format!("refresh failed: {}", sanitize_log_output(&error));
            }
        }
    }

    /// Enter, in the browser — add to the list, close the browser, and put the cursor on the
    /// new entry so the next key acts on it.
    ///
    /// Leaving the user in the browser was worse than it sounds: the list behind it was built
    /// before the addition, so closing the browser showed a list that did not contain what had
    /// just been added, and `s` would have installed whatever row the cursor happened to be
    /// on. "Added, here it is, press s" is the only version of this that is safe to follow.
    fn add_and_return(&mut self) {
        let Some(name) = self.add_selected_from_browser() else {
            return;
        };
        self.browser = None;
        self.refresh();
        let found = self.rows.iter().position(|r| {
            r.listed_as.as_deref() == Some(name.as_str())
                || r.slug.as_deref() == Some(name.as_str())
        });
        if let Some(i) = found {
            self.cursor = i;
        }
        // Do not tell someone to install what they already have. A plugin can be installed and
        // simply absent from the list, in which case adopting it from the marketplace is only
        // bookkeeping — saying "press s to install" there makes the pane look like it does not
        // know its own state.
        let already_installed = found
            .and_then(|i| self.rows.get(i))
            .map(|r| r.installed.is_some())
            .unwrap_or(false);
        // One request, on an explicit action, for the one install failure that can be predicted
        // — and only when installing is the next step. Adding is never blocked by it: the
        // manifest may be unreadable, and a warning is not a veto.
        let warning = if already_installed {
            crate::BuildCheck::Fine
        } else {
            crate::build_check(&name)
        };
        self.flash = Some(match (already_installed, warning) {
            (true, _) => format!("added {} to your list — it is already installed", name),
            (false, crate::BuildCheck::NeedsCargoOnPath) => format!(
                "added {} — WARNING: its build is a bare `cargo build`, which herdr's build \
                 PATH cannot run. Installing it will fail.",
                name
            ),
            (false, _) => format!("added {} — press i to install it", name),
        });
    }

    /// Write the selection into the list. Returns the name added, or None if nothing was.
    fn add_selected_from_browser(&mut self) -> Option<String> {
        let b = self.browser.as_ref()?;
        let Some(entry) = b.selected() else {
            self.flash = Some("nothing selected".to_string());
            return None;
        };
        let name = entry.full_name.clone();
        if b.is_listed(entry) {
            self.flash = Some(format!("{name} is already in your list"));
            return None;
        }
        if !self.require_current_bundle() {
            return None;
        }
        if let Err(e) = crate::add_to_list(&name) {
            self.flash = Some(format!("could not write the list: {}", e));
            return None;
        }
        Some(name)
    }

    /// `o`, in the browser — open the selected repository in a browser.
    ///
    /// Without this the browser can install a stranger's code but not show it to you first,
    /// which is the wrong way round. It is also the only thing here that sends traffic to the
    /// plugin's author.
    fn open_selected_url(&mut self) {
        let Some(b) = self.browser.as_ref() else {
            return;
        };
        let Some(entry) = b.selected() else {
            return;
        };
        if !valid_repository_url(entry) {
            self.flash = Some(format!(
                "{} has an invalid repository URL",
                sanitize_log_output(&entry.full_name)
            ));
            return;
        }
        let url = entry.url.clone();
        // macOS then Linux. Failing to find a browser is a shrug, not an error.
        let opened = std::process::Command::new("open")
            .arg(&url)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
            || std::process::Command::new("xdg-open")
                .arg(&url)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        self.flash = Some(if opened {
            format!("opened {}", url)
        } else {
            format!("could not open a browser — {}", url)
        });
    }

    /// `e` — open the extras picker.
    fn open_extras(&mut self) {
        let Some(listed) = self.listed_repositories() else {
            return;
        };
        match ExtrasPicker::new(&listed) {
            Some(p) => {
                self.extras = Some(p);
                self.flash = None;
            }
            None => self.flash = Some("no extras are defined".to_string()),
        }
    }

    /// `n` — show the curated recommendations for the currently focused agent.
    fn open_recommendations(&mut self) {
        let Some(agent) = self
            .workspace_context
            .as_ref()
            .and_then(|context| context.focused_pane_agent.clone())
        else {
            self.flash = Some(
                "no focused agent context — recommendations stay hidden until Herdr provides one"
                    .to_string(),
            );
            return;
        };
        let Some(listed) = self.listed_repositories() else {
            return;
        };
        match RecommendationsPicker::new(&agent, &listed) {
            Some(picker) => {
                self.recommendations = Some(picker);
                self.flash = None;
            }
            None => {
                self.flash = Some(format!(
                    "no curated recommendations for focused agent {}",
                    agent
                ));
            }
        }
    }

    /// Add recommended extras to the existing list review path. This never installs anything.
    fn apply_recommendations(&mut self) {
        let Some(picker) = self.recommendations.as_ref() else {
            return;
        };
        let agent = picker.agent.label().to_string();
        let ids: Vec<String> = picker
            .targets()
            .iter()
            .map(|item| item.extra.id.clone())
            .collect();
        self.recommendations = None;
        self.apply_extra_ids(ids, &format!("from {} recommendations", agent));
    }

    /// Enter, in the picker — write the chosen extras into the list, then show what arrived.
    ///
    /// Nothing is installed here. The rows that were just added come back ticked, so `i`
    /// installs exactly them and no more — the one install path the pane already has, rather
    /// than a second one that could drift from it.
    fn apply_extras(&mut self) {
        // Ids first, so the picker is no longer borrowed while the list is written.
        let ids: Vec<String> = match self.extras.as_ref() {
            Some(p) => p
                .targets()
                .iter()
                .map(|it| it.extra.id.to_string())
                .collect(),
            None => return,
        };
        if ids.is_empty() {
            return;
        }
        self.extras = None;
        self.apply_extra_ids(ids, "from extras");
    }

    fn apply_extra_ids(&mut self, ids: Vec<String>, source: &str) {
        if ids.is_empty() || !self.require_current_bundle() {
            return;
        }
        let mut added: Vec<String> = Vec::new();
        for id in &ids {
            let Some(e) = crate::extras::find(id) else {
                continue;
            };
            match crate::add_extra_to_list(&e) {
                Ok(fresh) => added.extend(fresh),
                Err(err) => {
                    self.flash = Some(format!("could not write the list: {}", err));
                    return;
                }
            }
        }

        self.refresh();
        let arrived: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                added.iter().any(|name| {
                    r.listed_as.as_deref() == Some(name.as_str())
                        || r.slug.as_deref() == Some(name.as_str())
                })
            })
            .map(|(i, _)| i)
            .collect();
        if let Some(&first) = arrived.first() {
            self.cursor = first;
        }
        for i in arrived {
            self.rows[i].picked = true;
        }
        self.flash = Some(if added.is_empty() {
            format!("{} — already in your list", ids.join(", "))
        } else {
            format!("added {} {} — press i to install", added.join(", "), source)
        });
    }

    /// `f` — open the view that reads someone else's list.
    fn open_adopt(&mut self) {
        self.adopt = Some(AdoptPicker::new());
        self.flash = None;
    }

    /// Enter, at the prompt — fetch the list and show what it holds.
    fn load_adopt(&mut self) {
        let Some(listed) = self.listed_repositories() else {
            return;
        };
        let installed: Vec<String> = self.rows.iter().filter_map(|r| r.slug.clone()).collect();
        if let Some(a) = self.adopt.as_mut() {
            a.load(&listed, &installed);
        }
    }

    /// Enter, on the rows — take the ticked entries into your list.
    ///
    /// Adds only. Nothing is installed here and nothing is removed: the rows come back ticked
    /// in the list behind, so `i` installs exactly what was taken, which is the same two-step
    /// the marketplace browser uses.
    fn apply_adopt(&mut self) {
        let Some(a) = self.adopt.as_ref() else { return };
        let (from, taken) = (a.from.clone(), a.taken());
        if taken.is_empty() {
            self.flash = Some("nothing ticked".to_string());
            return;
        }
        if !self.require_current_bundle() {
            return;
        }
        let added = match crate::add_adopted_to_list(&from, &taken) {
            Ok(v) => v,
            Err(e) => {
                self.flash = Some(format!("could not write the list: {}", e));
                return;
            }
        };
        self.adopt = None;
        self.refresh();
        let arrived: Vec<usize> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                added.iter().any(|name| {
                    r.listed_as.as_deref() == Some(name.as_str())
                        || r.slug.as_deref() == Some(name.as_str())
                })
            })
            .map(|(i, _)| i)
            .collect();
        if let Some(&first) = arrived.first() {
            self.cursor = first;
        }
        for i in arrived {
            self.rows[i].picked = true;
        }
        self.flash = Some(if added.is_empty() {
            format!("your list already has everything ticked from {}", from)
        } else {
            format!(
                "took {} from {} — press i to install",
                added.join(", "),
                from
            )
        });
    }

    /// `d` — stop managing an entry. Never uninstalls; that is `x`.
    fn drop_selected(&mut self) {
        if !self.require_current_bundle() {
            return;
        }
        let Some(row) = self.selected() else { return };
        let Some(line) = row.listed_as.clone() else {
            self.flash = Some(format!("{} is not in your list", row.label));
            return;
        };
        self.flash = Some(match crate::remove_from_list(&line) {
            Ok(msg) => msg,
            Err(e) => format!("could not write the list: {}", e),
        });
        self.refresh();
    }

    fn run_manage_command(&mut self, command: ManageCommand) {
        match command {
            ManageCommand::Browse => self.open_browser(false),
            ManageCommand::Detail => self.open_detail(),
            ManageCommand::Logs => self.open_logs(),
            ManageCommand::Extras => self.open_extras(),
            ManageCommand::Recommendations => self.open_recommendations(),
            ManageCommand::Profile => self.open_profile(),
            ManageCommand::Machines => self.open_machine_view(),
            ManageCommand::SharedBundle => self.open_adopt(),
            ManageCommand::Starter => self.flash = Some(crate::open_starter_pane()),
            ManageCommand::Refresh => {
                self.refresh();
                self.flash = self
                    .bundle_error
                    .is_none()
                    .then(|| "re-read your list and what is installed".to_string());
            }
            ManageCommand::Help => self.help = Some(0),
        }
    }

    fn draw(&self, out: &mut impl Write, width: u16, height: u16) -> io::Result<()> {
        if let Some(palette) = &self.palette {
            return palette.draw(out, width, height, self.theme);
        }
        if let Some(picker) = &self.theme_picker {
            return picker.draw(out, width, height);
        }
        if let Some(offset) = self.help {
            return draw_help(out, width, height, offset, &self.help_context());
        }
        if self.pending_bind.is_some() {
            return self.draw_bind_confirm(out, width, height);
        }
        if self.pending_profile.is_some() {
            return self.draw_profile_confirm(out, width, height);
        }
        if self.pending_machine.is_some() {
            return self.draw_machine_confirm(out, width, height);
        }
        if self.log_view.is_some() {
            return self.draw_logs(out, width, height);
        }
        if self.detail_of.is_some() {
            return plugin_detail::draw(self, out, width, height);
        }
        if self.browser.is_some() {
            return self.draw_browser(out, width, height);
        }
        if self.extras.is_some() {
            return self.draw_extras(out, width, height);
        }
        if self.recommendations.is_some() {
            return self.draw_recommendations(out, width, height);
        }
        if self.adopt.is_some() {
            return self.draw_adopt(out, width, height);
        }
        if self.profile_open {
            return self.draw_profile(out, width, height);
        }
        if self.machine_view.is_some() {
            return self.draw_machines(out, width, height);
        }
        self.draw_list(out, width, height)
    }

    /// Show the exact change before making it.
    fn draw_bind_confirm(&self, out: &mut impl Write, width: u16, height: u16) -> io::Result<()> {
        let bind = self.pending_bind.as_ref().expect("checked by caller");
        let success = self.theme.color(Role::Success);
        let rule = rule_line(width);
        let PendingBind {
            plugin_id,
            target,
            key,
            ..
        } = bind;
        let path = crate::herdr_config_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(herdr's config.toml — location unknown)".to_string());

        write!(out, "\x1b[H\x1b[2J")?;
        writeln!(out, "\x1b[1m bind {}.{}\x1b[0m\r", plugin_id, target.id())?;
        writeln!(out, "\x1b[2m{}\x1b[0m\r", rule)?;
        writeln!(out, " This appends to \x1b[1m{}\x1b[0m:\r", path)?;
        writeln!(out, "\r")?;
        let (kind, command) = crate::bind_toml_fields(target, plugin_id);
        for line in [
            "# added by herdr-lazy".to_string(),
            "[[keys.command]]".to_string(),
            format!("key = \"{}\"", key),
            format!("type = \"{}\"", kind),
            format!("command = \"{}\"", command),
        ] {
            writeln!(out, "   {success}{}\x1b[0m\r", line)?;
        }
        writeln!(out, "\r")?;
        writeln!(
            out,
            " \x1b[2mYour current config is copied to config.toml.herdr-lazy-backup first.\x1b[0m\r"
        )?;
        writeln!(
            out,
            " \x1b[2mThis is your real herdr config — the pane is launched by herdr, so there \
             is no copy to test against.\x1b[0m\r"
        )?;

        write!(
            out,
            "\x1b[{};1H\x1b[2m{}\r\n \x1b[0m\x1b[1m[y]\x1b[0m write it  \
             \x1b[1m[n / esc]\x1b[0m cancel\r\n",
            footer_start_row(height),
            rule
        )?;
        out.flush()
    }

    /// Review a project profile before an explicit operation changes files or installed state.
    fn draw_profile_confirm(
        &self,
        out: &mut impl Write,
        width: u16,
        height: u16,
    ) -> io::Result<()> {
        let warning = self.theme.color(Role::Warning);
        let rule = rule_line(width);
        let action = self.pending_profile.expect("checked by caller");
        let profile_path = self
            .workspace_profile
            .as_ref()
            .map(|profile| profile.list_path.display().to_string())
            .unwrap_or_else(|| "(workspace profile)".to_string());

        write!(out, "\x1b[H\x1b[2J")?;
        writeln!(
            out,
            "\x1b[1m workspace profile\x1b[0m  {warning}confirm\x1b[0m\r"
        )?;
        writeln!(out, "\x1b[2m{}\x1b[0m\r", rule)?;
        writeln!(
            out,
            " profile: \x1b[1m{}\x1b[0m\r",
            truncate(&profile_path, width as usize)
        )?;
        writeln!(out, "\r")?;

        match action {
            ProfileAction::Sync => {
                writeln!(
                    out,
                    " This will install missing profile plugins and repair drifted pins."
                )?;
                writeln!(
                    out,
                    " It writes the lock beside the profile and leaves the global list unchanged."
                )?;
                writeln!(
                    out,
                    " Plugins outside the profile remain installed; no prune is performed."
                )?;
            }
            ProfileAction::Restore => {
                writeln!(
                    out,
                    " This will install the exact versions recorded in the profile lock."
                )?;
                writeln!(
                    out,
                    " It leaves both the global list and the global lockfile unchanged."
                )?;
            }
            ProfileAction::Merge => {
                writeln!(
                    out,
                    " This will merge the profile entries into the global plugins.list."
                )?;
                writeln!(
                    out,
                    " Same-repository pins in the global list will be replaced by the profile pin."
                )?;
                writeln!(
                    out,
                    " It does not install or uninstall anything; the global lock is not rewritten."
                )?;
            }
        }

        write!(
            out,
            "\x1b[{};1H\x1b[2m{}\r\n \x1b[0m\x1b[1m[y]\x1b[0m apply  \
             \x1b[1m[n / esc]\x1b[0m cancel\r\n",
            footer_start_row(height),
            rule
        )?;
        out.flush()
    }

    /// Show the project-scoped diff and its safe, explicit actions.
    fn draw_profile(&self, out: &mut impl Write, width: u16, height: u16) -> io::Result<()> {
        let danger = self.theme.color(Role::Danger);
        let accent = self.theme.color(Role::Accent);
        let rule = rule_line(width);
        write!(out, "\x1b[H\x1b[2J")?;
        writeln!(
            out,
            "\x1b[1m workspace profile\x1b[0m  {accent}project-scoped\x1b[0m\r"
        )?;
        writeln!(out, "\x1b[2m{}\x1b[0m\r", rule)?;

        let Some(profile) = self.workspace_profile.as_ref() else {
            writeln!(out, " {danger}profile is unavailable:\x1b[0m\r")?;
            writeln!(
                out,
                "   {}\r",
                self.profile_error
                    .as_deref()
                    .unwrap_or("no valid workspace profile was found")
            )?;
            writeln!(
                out,
                "\r no action was taken; the global list is unchanged.\r"
            )?;
            return self.draw_profile_footer(out, width, height, &rule);
        };

        writeln!(
            out,
            " root: {}\r",
            truncate(&profile.root.display().to_string(), width as usize)
        )?;
        writeln!(
            out,
            " list: {}\r",
            truncate(&profile.list_path.display().to_string(), width as usize)
        )?;
        let lock = match &profile.lock_status {
            crate::profile::LockStatus::Missing => "missing — sync writes it".to_string(),
            crate::profile::LockStatus::Ready(count) => format!("ready ({} entries)", count),
            crate::profile::LockStatus::Invalid(error) => {
                format!(
                    "invalid — {}",
                    truncate(error, width.saturating_sub(9) as usize)
                )
            }
        };
        writeln!(
            out,
            " lock: {}\r",
            truncate(
                &format!("{} ({})", profile.lock_path.display(), lock),
                width as usize
            )
        )?;
        writeln!(out, "\r")?;

        let diff = self.profile_diff().unwrap_or_default();
        let mut lines = Vec::new();
        if diff.is_empty() {
            lines.push(" = profile selection matches your global list".to_string());
        } else {
            if !diff.additions.is_empty() {
                lines.push(format!(
                    " + add to project selection ({})",
                    diff.additions.len()
                ));
                lines.extend(
                    diff.additions
                        .iter()
                        .map(|spec| format!("   + {}", spec.display())),
                );
            }
            if !diff.pin_changes.is_empty() {
                lines.push(format!(" ~ pin changes ({})", diff.pin_changes.len()));
                lines.extend(diff.pin_changes.iter().map(|(global, wanted)| {
                    format!("   ~ {} -> {}", global.display(), wanted.display())
                }));
            }
            if !diff.global_only.is_empty() {
                lines.push(format!(
                    " - global-only entries ({})",
                    diff.global_only.len()
                ));
                lines.extend(diff.global_only.iter().map(|spec| {
                    format!(
                        "   - {}  (kept; profile sync does not prune)",
                        spec.display()
                    )
                }));
            }
            if diff.unchanged > 0 {
                lines.push(format!(" = {} shared unchanged", diff.unchanged));
            }
        }

        writeln!(out, " \x1b[1mdiff\x1b[0m\r")?;
        let visible = (height as usize).saturating_sub(14).max(1);
        for line in lines.iter().take(visible) {
            writeln!(
                out,
                "{}\r",
                truncate(line, width.saturating_sub(1) as usize)
            )?;
        }
        if lines.len() > visible {
            writeln!(out, "   … {} more entries\r", lines.len() - visible)?;
        }
        writeln!(
            out,
            "\r \x1b[2msync writes only the project lock; merge is the only action that edits the global list.\x1b[0m\r"
        )?;
        self.draw_profile_footer(out, width, height, &rule)
    }

    fn draw_profile_footer(
        &self,
        out: &mut impl Write,
        _width: u16,
        height: u16,
        rule: &str,
    ) -> io::Result<()> {
        let accent = self.theme.color(Role::Accent);
        let footer = match &self.flash {
            Some(message) => format!("{accent}{}\x1b[0m", message),
            None => "\x1b[1m[s]\x1b[0m sync  \x1b[1m[r]\x1b[0m restore lock  \
                     \x1b[1m[m]\x1b[0m merge into global  \x1b[1m[esc/q]\x1b[0m back"
                .to_string(),
        };
        write!(
            out,
            "\x1b[{};1H\x1b[2m{}\r\n \x1b[0m{}\r\n",
            footer_start_row(height),
            rule,
            footer
        )?;
        out.flush()
    }

    /// Show the native herdr log response without leaving the manage pane.
    fn draw_logs(&self, out: &mut impl Write, width: u16, height: u16) -> io::Result<()> {
        let danger = self.theme.color(Role::Danger);
        let view = self.log_view.as_ref().expect("checked by caller");
        let rule = rule_line(width);
        let content_width = (width as usize).saturating_sub(2).max(1);
        let visible = log_visible_lines(height, view.error.is_some());
        let lines = view.display_lines(content_width);
        let max_scroll = lines.len().saturating_sub(visible);
        let start = view.scroll.min(max_scroll);

        write!(out, "\x1b[H\x1b[2J")?;
        writeln!(
            out,
            "\x1b[1m logs\x1b[0m  \x1b[2m{} · latest {} records\x1b[0m\r",
            sanitize_log_output(&view.plugin_id),
            crate::PLUGIN_LOG_LIMIT
        )?;
        writeln!(out, "\x1b[2m{}\x1b[0m\r", rule)?;

        if view.error.is_some() {
            writeln!(out, " {danger}could not read plugin logs:\x1b[0m\r")?;
            for line in lines.iter().skip(start).take(visible) {
                writeln!(out, "   {}\r", line)?;
            }
        } else if lines.is_empty() {
            writeln!(out, " \x1b[2mno command logs recorded yet\x1b[0m\r")?;
        } else {
            for line in lines.iter().skip(start).take(visible) {
                writeln!(out, " {}\r", line)?;
            }
        }

        let position = if lines.is_empty() {
            String::new()
        } else {
            format!(
                "\x1b[2mshowing {}–{} of {} lines\x1b[0m  ",
                start + 1,
                (start + visible).min(lines.len()),
                lines.len()
            )
        };
        let footer = format!(
            "{}\x1b[1m[j/k]\x1b[0m scroll  \x1b[1m[r]\x1b[0m reload  \
             \x1b[1m[esc/q]\x1b[0m back",
            position
        );
        write!(
            out,
            "\x1b[{};1H\x1b[2m{}\r\n \x1b[0m{}\r\n",
            footer_start_row(height),
            rule,
            footer
        )?;
        out.flush()
    }

    fn draw_browser(&self, out: &mut impl Write, width: u16, height: u16) -> io::Result<()> {
        marketplace::draw(self, out, width, height, self.marketplace_refresh.is_some())
    }

    fn draw_extras(&self, out: &mut impl Write, width: u16, height: u16) -> io::Result<()> {
        let success = self.theme.color(Role::Success);
        let accent = self.theme.color(Role::Accent);
        let p = self.extras.as_ref().expect("checked by caller");
        let rule = rule_line(width);

        write!(out, "\x1b[H\x1b[2J")?;
        writeln!(
            out,
            "\x1b[1m extras\x1b[0m  \x1b[2m{} opt-in picks{} · space ticks, enter adds to your \
             list\x1b[0m\r",
            p.count(),
            if p.items()
                .any(|(_, it)| it.extra.source == crate::extras::Source::Local)
            {
                " · * is yours"
            } else {
                ""
            }
        )?;
        writeln!(out, "\x1b[2m{}\x1b[0m\r", rule)?;

        let (visible, start) = p.window(height);
        for (i, line) in p.lines.iter().enumerate().skip(start).take(visible) {
            match line {
                PickerLine::Category(c) => writeln!(out, "   \x1b[2m{}\x1b[0m\r", c)?,
                PickerLine::Item(it) => {
                    let pointer = if i == p.cursor {
                        "\x1b[7m>\x1b[0m"
                    } else {
                        " "
                    };
                    // Ticked is what enter will add; ✔ is what the list already has. Both are
                    // needed at once — otherwise "add" on something you have looks like a
                    // no-op you cannot explain.
                    let tick = if it.picked {
                        "\x1b[1m[x]\x1b[0m"
                    } else {
                        "[ ]"
                    };
                    let (listed_color, mark) = if it.listed {
                        (success, "✔")
                    } else {
                        (Color::Plain, " ")
                    };
                    // One of yours reads differently from one that shipped with the tool.
                    let id = if it.extra.source == crate::extras::Source::Local {
                        format!("{}*", truncate(&it.extra.id, 11))
                    } else {
                        truncate(&it.extra.id, 12)
                    };
                    writeln!(
                        out,
                        "{pointer} {tick} {listed_color}{mark}\x1b[0m {:<12} \x1b[2m{}\x1b[0m\r",
                        id,
                        truncate(&it.extra.description, width.saturating_sub(24) as usize)
                    )?;
                }
            }
        }

        let footer = match &self.flash {
            Some(msg) => format!("{accent}{}\x1b[0m", msg),
            None => "\x1b[1m[space]\x1b[0m tick  \x1b[1m[enter]\x1b[0m add to your list  \
                     \x1b[1m[↑↓]\x1b[0m move  \x1b[1m[esc]\x1b[0m back"
                .to_string(),
        };
        write!(
            out,
            "\x1b[{};1H\x1b[2m{}\r\n \x1b[0m{}\r\n",
            footer_start_row(height),
            rule,
            footer
        )?;
        out.flush()
    }

    fn draw_recommendations(
        &self,
        out: &mut impl Write,
        width: u16,
        height: u16,
    ) -> io::Result<()> {
        let success = self.theme.color(Role::Success);
        let accent = self.theme.color(Role::Accent);
        let p = self.recommendations.as_ref().expect("checked by caller");
        let rule = rule_line(width);

        write!(out, "\x1b[H\x1b[2J")?;
        writeln!(
            out,
            "\x1b[1m agent recommendations\x1b[0m  \x1b[2mfor {} · {} available · add to your list for review\x1b[0m\r",
            p.agent.label(),
            p.count()
        )?;
        writeln!(
            out,
            " \x1b[2mThese are curated presentation hints. Nothing installs until you use [i].\x1b[0m\r"
        )?;
        writeln!(out, "\x1b[2m{}\x1b[0m\r", rule)?;

        let (visible, start) = p.window(height);
        let details_width = (width as usize).saturating_sub(24);
        let description_width = details_width / 2;
        let reason_width = details_width.saturating_sub(description_width + 3);
        for (i, item) in p.items.iter().enumerate().skip(start).take(visible) {
            let pointer = if i == p.cursor {
                "\x1b[7m>\x1b[0m"
            } else {
                " "
            };
            let tick = if item.picked {
                "\x1b[1m[x]\x1b[0m"
            } else {
                "[ ]"
            };
            let (listed_color, mark) = if item.listed {
                (success, "✔")
            } else {
                (Color::Plain, " ")
            };
            writeln!(
                out,
                "{} {} {listed_color}{}\x1b[0m {:<14} \x1b[2m{} — {}\x1b[0m\r",
                pointer,
                tick,
                mark,
                truncate(&item.extra.id, 14),
                truncate(&item.extra.description, description_width),
                truncate(item.reason, reason_width)
            )?;
        }

        let footer = match &self.flash {
            Some(msg) => format!("{accent}{}\x1b[0m", msg),
            None => "\x1b[1m[space]\x1b[0m tick  \x1b[1m[enter]\x1b[0m add to review list  \
                     \x1b[1m[d]\x1b[0m dismiss  \x1b[1m[↑↓]\x1b[0m move  \
                     \x1b[1m[esc]\x1b[0m back"
                .to_string(),
        };
        write!(
            out,
            "\x1b[{};1H\x1b[2m{}\r\n \x1b[0m{}\r\n",
            footer_start_row(height),
            rule,
            footer
        )?;
        out.flush()
    }

    fn draw_adopt(&self, out: &mut impl Write, width: u16, height: u16) -> io::Result<()> {
        let danger = self.theme.color(Role::Danger);
        let success = self.theme.color(Role::Success);
        let warning = self.theme.color(Role::Warning);
        let accent = self.theme.color(Role::Accent);
        let a = self.adopt.as_ref().expect("checked by caller");
        let rule = rule_line(width);

        write!(out, "\x1b[H\x1b[2J")?;
        if a.asking() {
            writeln!(
                out,
                "\x1b[1m start from someone else's list\x1b[0m  \x1b[2mowner/repo, or \
                 owner/repo@ref\x1b[0m\r"
            )?;
            writeln!(out, " from: \x1b[1m{}\x1b[0m\x1b[7m \x1b[0m\r", a.spec)?;
            writeln!(out, "\x1b[2m{}\x1b[0m\r", rule)?;
            if let Some(e) = &a.error {
                writeln!(out, " {danger}{}\x1b[0m\r", e)?;
            } else {
                writeln!(
                    out,
                    " \x1b[2mit reads plugins.list from the root of that repository\x1b[0m\r"
                )?;
            }
        } else {
            let taking = a.rows.iter().filter(|r| r.picked).count();
            writeln!(
                out,
                "\x1b[1m {}\x1b[0m  \x1b[2m{} entries · taking {} · space ticks, enter adds to \
                 your list\x1b[0m\r",
                a.from,
                a.rows.len(),
                taking
            )?;
            writeln!(out, "\x1b[2m{}\x1b[0m\r", rule)?;

            let (visible, start) = a.window(height);
            for (i, r) in a.rows.iter().enumerate().skip(start).take(visible) {
                let pointer = if i == a.cursor {
                    "\x1b[7m>\x1b[0m"
                } else {
                    " "
                };
                let tick = if r.picked { "\x1b[1m[x]\x1b[0m" } else { "[ ]" };
                // What your machine already says about it, so "taking" means something.
                let (listed_color, mark, note) = match r.held {
                    Held::Listed => (success, "✔", "already in your list"),
                    Held::Installed => (warning, "·", "installed, not in your list"),
                    Held::Fresh => (Color::Plain, " ", ""),
                };
                writeln!(
                    out,
                    "{pointer} {tick} {listed_color}{mark}\x1b[0m {:<44} \x1b[2m{note}\x1b[0m\r",
                    truncate(&r.entry, 44),
                )?;
            }
        }

        let footer = match &self.flash {
            Some(msg) => format!("{accent}{}\x1b[0m", msg),
            None if a.asking() => {
                "\x1b[1m[enter]\x1b[0m read it  \x1b[1m[esc]\x1b[0m back".to_string()
            }
            None => "\x1b[1m[space]\x1b[0m tick  \x1b[1m[enter]\x1b[0m add to your list  \
                     \x1b[1m[↑↓]\x1b[0m move  \x1b[1m[esc]\x1b[0m back"
                .to_string(),
        };
        write!(
            out,
            "\x1b[{};1H\x1b[2m{}\r\n \x1b[0m{}\r\n",
            footer_start_row(height),
            rule,
            footer
        )?;
        out.flush()
    }

    /// Show the machine picker or the selected machine's plugin health snapshot.
    fn draw_machines(&self, out: &mut impl Write, width: u16, height: u16) -> io::Result<()> {
        let warning = self.theme.color(Role::Warning);
        let accent = self.theme.color(Role::Accent);
        let view = self.machine_view.as_ref().expect("checked by caller");
        if view.detail_of.is_some() {
            return self.draw_machine_detail(out, width, height);
        }

        let rule = rule_line(width);
        let selected = view
            .entries
            .get(view.cursor)
            .map(machine_target)
            .unwrap_or_else(|| "none".to_string());
        write!(out, "\x1b[H\x1b[2J")?;
        writeln!(
            out,
            "\x1b[1m machine health\x1b[0m  \x1b[2m{} target(s) · selected: {}\x1b[0m\r",
            view.entries.len(),
            truncate(&selected, width.saturating_sub(32) as usize)
        )?;
        writeln!(out, "\x1b[2m{}\x1b[0m\r", rule)?;
        writeln!(
            out,
            " {}\r",
            view.bundle_error
                .as_deref()
                .or(view.notice.as_deref())
                .map(|notice| {
                    let (text, _) = clip(notice, width.saturating_sub(2) as usize);
                    format!("{warning}{text}\x1b[0m")
                })
                .unwrap_or_else(|| {
                    "\x1b[2mread-only status; Enter inspects the selected target\x1b[0m".to_string()
                })
        )?;

        let visible = (height as usize)
            .saturating_sub(MACHINE_LIST_TOP + 4)
            .max(1);
        let start = if view.cursor >= visible {
            view.cursor - visible + 1
        } else {
            0
        };
        for (index, entry) in view.entries.iter().enumerate().skip(start).take(visible) {
            let pointer = if index == view.cursor {
                "\x1b[7m>"
            } else {
                " "
            };
            let (state, colour) = machine_connection_label(entry.health.connection);
            let version = entry
                .health
                .herdr_version
                .map(|version| version.to_string())
                .unwrap_or_else(|| "?".to_string());
            let compatibility = match entry.health.compatible {
                Some(true) => "compat ok",
                Some(false) => "incompatible",
                None => "compat ?",
            };
            let summary = machine_summary(entry, view.bundle_error.is_none());
            let label = machine_target(entry);
            writeln!(
                out,
                "{}\x1b[0m {:<30} \x1b[{}m{:<13}\x1b[0m herdr {:<7} {:<12} \x1b[2m{}\x1b[0m\r",
                pointer,
                truncate(&label, 30),
                colour,
                state,
                version,
                compatibility,
                truncate(&summary, width.saturating_sub(78) as usize)
            )?;
        }

        let footer = match &self.flash {
            Some(message) => format!("{accent}{}\x1b[0m", message),
            None => "\x1b[1m[enter]\x1b[0m inspect  \x1b[1m[j/k]\x1b[0m target  \
                     \x1b[1m[r]\x1b[0m refresh  \x1b[1m[esc/q]\x1b[0m back"
                .to_string(),
        };
        write!(
            out,
            "\x1b[{};1H\x1b[2m{}\r\n \x1b[0m{}\r\n",
            footer_start_row(height),
            rule,
            footer
        )?;
        out.flush()
    }

    fn draw_machine_detail(&self, out: &mut impl Write, width: u16, height: u16) -> io::Result<()> {
        let danger = self.theme.color(Role::Danger);
        let warning = self.theme.color(Role::Warning);
        let accent = self.theme.color(Role::Accent);
        let view = self.machine_view.as_ref().expect("checked by caller");
        let index = view.detail_of.expect("detail view has a target");
        let Some(entry) = view.entries.get(index) else {
            return Ok(());
        };
        let rule = rule_line(width);
        let (state, colour) = machine_connection_label(entry.health.connection);
        let version = entry
            .health
            .herdr_version
            .map(|version| version.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let compatibility = match entry.health.compatible {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        };

        write!(out, "\x1b[H\x1b[2J")?;
        writeln!(
            out,
            "\x1b[1m machine / {}\x1b[0m  \x1b[{}m{}\x1b[0m\r",
            truncate(&machine_target(entry), width.saturating_sub(28) as usize),
            colour,
            state
        )?;
        if let Some(profile) = entry.health.profile.as_ref() {
            writeln!(
                out,
                " target: {}  · session: {}  · id: {}\r",
                truncate(&profile.target, width.saturating_sub(45) as usize),
                truncate(&profile.session, 20),
                truncate(&profile.id, 36)
            )?;
        } else {
            writeln!(out, " target: local machine\r")?;
        }
        writeln!(
            out,
            " Herdr: {}  · compatible: {}\r",
            version, compatibility
        )?;
        writeln!(
            out,
            " last sync: {}\r",
            sync_result_text(entry.health.last_sync.as_ref())
        )?;
        if let Some(error) = view
            .bundle_error
            .as_deref()
            .or(entry.health.error.as_deref())
        {
            writeln!(
                out,
                " {warning}note:\x1b[0m {}\r",
                clip(error, width.saturating_sub(10) as usize).0
            )?;
        } else {
            writeln!(out, "\r")?;
        }
        writeln!(out, "\x1b[2m{}\x1b[0m\r", rule)?;
        writeln!(
            out,
            " \x1b[1mplugin health\x1b[0m  \x1b[2m{}\x1b[0m\r",
            machine_summary(entry, view.bundle_error.is_none())
        )?;

        if !entry.health.plugin_list_available {
            writeln!(
                out,
                " {danger}plugin state unavailable for this target\x1b[0m\r"
            )?;
            writeln!(
                out,
                " \x1b[2mNo missing-plugin conclusions or local changes were made.\x1b[0m\r"
            )?;
        } else if entry.rows.is_empty() {
            writeln!(out, " \x1b[2mno plugin entries reported\x1b[0m\r")?;
        } else {
            let (visible, start) = view.plugin_window(height);
            for (row_index, row) in entry.rows.iter().enumerate().skip(start).take(visible) {
                let pointer = if row_index == view.plugin_cursor {
                    "\x1b[7m>"
                } else {
                    " "
                };
                let commit = row
                    .commit
                    .as_deref()
                    .map(crate::short)
                    .unwrap_or_else(|| "-".to_string());
                let note = row.trailing_text();
                let trailing_width = (width as usize).saturating_sub(66);
                writeln!(
                    out,
                    "{}\x1b[0m {}{}\x1b[0m {:<44} \x1b[2m{:<12}\x1b[0m {}\r",
                    pointer,
                    row.color(self.theme),
                    row.marker(),
                    truncate(&row.label, 44),
                    commit,
                    truncate(&note, trailing_width)
                )?;
            }
        }

        let footer = match &self.flash {
            Some(message) => format!("{accent}{}\x1b[0m", message),
            None if entry.health.profile.is_none() && view.bundle_error.is_some() => {
                "\x1b[1m[r]\x1b[0m refresh  \x1b[1m[esc/q]\x1b[0m back".to_string()
            }
            None => "\x1b[1m[i]\x1b[0m sync this target  \x1b[1m[u]\x1b[0m update this target  \
                     \x1b[1m[r]\x1b[0m refresh  \x1b[1m[esc/q]\x1b[0m back"
                .to_string(),
        };
        write!(
            out,
            "\x1b[{};1H\x1b[2m{}\r\n \x1b[0m{}\r\n",
            footer_start_row(height),
            rule,
            footer
        )?;
        out.flush()
    }

    fn draw_machine_confirm(
        &self,
        out: &mut impl Write,
        width: u16,
        height: u16,
    ) -> io::Result<()> {
        let warning = self.theme.color(Role::Warning);
        let view = self
            .machine_view
            .as_ref()
            .expect("machine action has a view");
        let (index, action) = self.pending_machine.expect("checked by caller");
        let Some(entry) = view.entries.get(index) else {
            return Ok(());
        };
        let rule = rule_line(width);
        let preview = machine_summary(entry, view.bundle_error.is_none());

        write!(out, "\x1b[H\x1b[2J")?;
        writeln!(
            out,
            "\x1b[1m machine {}\x1b[0m  {warning}confirm\x1b[0m\r",
            action.label()
        )?;
        writeln!(out, "\x1b[2m{}\x1b[0m\r", rule)?;
        writeln!(
            out,
            " target: \x1b[1m{}\x1b[0m\r",
            truncate(&machine_target(entry), width.saturating_sub(10) as usize)
        )?;
        if let Some(profile) = entry.health.profile.as_ref() {
            writeln!(
                out,
                " ssh target: {}  · session: {}\r",
                truncate(&profile.target, width.saturating_sub(28) as usize),
                truncate(&profile.session, 20)
            )?;
        }
        writeln!(out, "\r")?;
        writeln!(
            out,
            " This will {} the declared plugin set on exactly this target.",
            action.label()
        )?;
        writeln!(
            out,
            " Preview: {}.",
            truncate(&preview, width.saturating_sub(11) as usize)
        )?;
        writeln!(out, " No other machine will be contacted or changed.")?;
        if action == MachineAction::Update {
            writeln!(
                out,
                " Update skips entries pinned to a commit, tag, or branch."
            )?;
        }
        writeln!(out, "\r")?;
        writeln!(
            out,
            " \x1b[2mDisconnected or incompatible targets cannot reach this screen.\x1b[0m\r"
        )?;
        write!(
            out,
            "\x1b[{};1H\x1b[2m{}\r\n \x1b[0m\x1b[1m[y]\x1b[0m run on this target  \
             \x1b[1m[n / esc]\x1b[0m cancel\r\n",
            footer_start_row(height),
            rule
        )?;
        out.flush()
    }

    fn draw_list(&self, out: &mut impl Write, width: u16, height: u16) -> io::Result<()> {
        managed_list::draw(self, out, width, height)?;
        if let Some(error) = self
            .bundle_error
            .as_deref()
            .filter(|_| width > 1 && height > 0 && !self.rows.is_empty())
        {
            // Keep independent rows and the transient footer; replace the divider with
            // the persistent diagnostic. Empty views already show an error in the body.
            let line = footer_start_row(height).max(2).min(height);
            let (message, _) = clip(error, width.saturating_sub(1) as usize);
            let danger = self.theme.color(Role::Danger);
            write!(out, "\x1b[{line};1H\x1b[2K{danger}{message}\x1b[0m")?;
            out.flush()?;
        }
        Ok(())
    }
}

fn add_help_line(lines: &mut Vec<(bool, String)>, bold: bool, text: &str, columns: usize) {
    lines.extend(
        wrap_words(text, columns)
            .into_iter()
            .map(|line| (bold, line)),
    );
}

fn help_lines(columns: usize, context: &str) -> Vec<(bool, String)> {
    let mut lines = Vec::new();
    add_help_line(
        &mut lines,
        false,
        "Lowercase acts on the selected row. UPPERCASE means bulk or special actions.",
        columns,
    );
    if !context.is_empty() {
        // Workspace labels can contain full-width characters.
        let columns = (columns / 2).max(1);
        add_help_line(
            &mut lines,
            false,
            &format!("Optional context{context}"),
            columns,
        );
    }
    let mut section = |title: &str, keys: &[(&str, &str)]| {
        add_help_line(&mut lines, true, title, columns);
        for (key, description) in keys {
            if key.is_empty() {
                add_help_line(&mut lines, false, description, columns);
            } else {
                add_help_line(&mut lines, false, &format!("{key}  {description}"), columns);
            }
        }
    };
    section(
        "choosing what to act on",
        &[
            ("space", "tick or untick this row (click does the same)"),
            ("esc", "clear the selection"),
            ("ctrl+p", "find Manage commands by name"),
            (
                "",
                "with nothing ticked, every action below uses the cursor row",
            ),
        ],
    );
    section(
        "acting on it",
        &[
            (
                "i / I",
                "install what is missing, and put drifted pins back",
            ),
            (
                "u / U",
                "update to the latest commit (pinned entries are skipped)",
            ),
            ("x / X", "uninstall — X removes everything not in your list"),
            ("r / R", "restore to the commits recorded in the lockfile"),
            ("E", "enable selected installed plugin(s)"),
            (
                "D",
                "disable selected installed plugin(s) — herdr-lazy is protected",
            ),
        ],
    );
    section(
        "optional tools and your list",
        &[
            ("a", "add the selected installed plugin(s) to your list"),
            ("d", "remove this entry (does not uninstall)"),
            (
                "/",
                "search the marketplace — enter adds, ctrl+o opens the repo",
            ),
            (
                "e",
                "extras — opt-in picks, ticked with space and added with enter",
            ),
            (
                "f",
                "read someone else's list — tick what you want, enter takes it",
            ),
            (
                "p",
                "review the workspace profile — sync, restore its lock, or merge explicitly",
            ),
            (
                "w",
                "open the workspace starter — preview, sync, then launch declared targets",
            ),
            (
                "n",
                "show recommendations for the focused agent — add to the review list only",
            ),
            (
                "m",
                "inspect plugin health on the local and saved SSH machines",
            ),
        ],
    );
    section(
        "finding your way",
        &[
            (
                "l / →",
                "inspect actions and panes, then press p for provenance and lock status",
            ),
            ("^", "cached Marketplace activity since install"),
            (
                "L",
                "open the selected plugin's logs; j/k scroll and r reloads",
            ),
            ("j / k", "down / up  (arrows and the wheel work too)"),
            ("g / G", "first / last row"),
            (
                "A",
                "toggle auto-sync: install missing plugins when herdr starts",
            ),
            ("ctrl+r", "re-read the list and what is installed"),
            ("T", "preview and save a terminal theme"),
            ("q", "quit from the plugin list"),
        ],
    );

    lines
}

fn help_viewport(width: u16, height: u16) -> (usize, usize, u16) {
    let columns = usize::from(width.saturating_sub(1)).max(1);
    let footer = footer_start_row(height);
    let first_row = if footer >= 3 { 2 } else { 1 };
    let visible = usize::from(footer.saturating_sub(first_row)).max(1);
    (columns, visible, first_row)
}

fn draw_help(
    out: &mut impl Write,
    width: u16,
    height: u16,
    offset: usize,
    context: &str,
) -> io::Result<()> {
    write!(out, "\x1b[H\x1b[2J")?;
    if width < 2 || height == 0 {
        return out.flush();
    }
    let (columns, visible, first_row) = help_viewport(width, height);
    let lines = help_lines(columns, context);
    let start = offset.min(lines.len().saturating_sub(visible));
    if first_row == 2 {
        write!(
            out,
            "\x1b[1m{}\x1b[0m",
            clip("Keyboard shortcuts", columns).0
        )?;
    }
    for (index, (bold, line)) in lines.iter().skip(start).take(visible).enumerate() {
        let row = index + usize::from(first_row);
        if *bold {
            write!(out, "\x1b[{row};1H\x1b[1m{line}\x1b[0m")?;
        } else {
            write!(out, "\x1b[{row};1H{line}")?;
        }
    }
    let footer = footer_start_row(height);
    if footer > first_row {
        let end = (start + visible).min(lines.len());
        let full = "Esc Back · ↑↓ PgUp/PgDn Scroll";
        let compact = "Esc Back · ↑↓ Scroll";
        let arrows = "Esc Back · ↑↓";
        let controls = if terminal_text::display_width(full) <= columns {
            full
        } else if terminal_text::display_width(compact) <= columns {
            compact
        } else if terminal_text::display_width(arrows) <= columns {
            arrows
        } else {
            "Esc Back"
        };
        let progress = format!(" · {end}/{}", lines.len());
        write!(out, "\x1b[{footer};1H{}", clip(controls, columns).0)?;
        if terminal_text::display_width(controls) + terminal_text::display_width(&progress)
            <= columns
        {
            write!(out, "{progress}")?;
        }
    }
    out.flush()
}

fn help_scroll(offset: usize, key: KeyCode, width: u16, height: u16, context: &str) -> usize {
    let (columns, visible, _) = help_viewport(width, height);
    let last = help_lines(columns, context).len().saturating_sub(visible);
    let offset = offset.min(last);
    match key {
        KeyCode::Up | KeyCode::Char('k') => offset.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => offset.saturating_add(1).min(last),
        KeyCode::PageUp => offset.saturating_sub(visible),
        KeyCode::PageDown => offset.saturating_add(visible).min(last),
        KeyCode::Home | KeyCode::Char('g') => 0,
        KeyCode::End | KeyCode::Char('G') => last,
        _ => offset,
    }
}

/// Cut a label to `max` *characters*.
///
/// This character limit is used for panes that do not align on terminal display columns.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let keep: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", keep)
    }
}

/// Drop out of the TUI, run something noisy, and wait for the user before going back.
///
/// The alternate screen is left entirely so the command's own output scrolls normally and
/// stays scrollable in the terminal's history afterwards.
pub(crate) fn suspended<F: FnOnce()>(f: F) -> io::Result<()> {
    terminal::disable_raw_mode()?;
    let mut out = io::stdout();
    write!(out, "\x1b[?1049l")?;
    out.flush()?;

    f();

    println!("\n\x1b[2m-- press any key to return --\x1b[0m");
    io::stdout().flush()?;
    terminal::enable_raw_mode()?;
    // Swallow one key press, ignoring release/repeat events so the pane does not flash past.
    loop {
        if let Ok(Event::Key(k)) = event::read() {
            if k.kind == KeyEventKind::Press {
                break;
            }
        }
    }
    write!(io::stdout(), "\x1b[?1049h")?;
    io::stdout().flush()
}

/// What a keypress means, once modifiers are taken into account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Quit,
    /// A plain, unmodified character key.
    Command(char),
    /// A modifier chord we deliberately do nothing with.
    Ignore,
}

/// Decide before dispatch, so the "no modifiers" rule lives in one testable place.
fn classify(key: &KeyEvent) -> Action {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return if key.code == KeyCode::Char('c') {
            Action::Quit
        } else {
            Action::Ignore
        };
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        return Action::Ignore;
    }
    match key.code {
        KeyCode::Char(c) => Action::Command(c),
        _ => Action::Ignore,
    }
}

pub(crate) fn run() -> io::Result<()> {
    let mut out = io::stdout();

    // Without a terminal this fails as "Device not configured (os error 6)", which tells the
    // reader nothing. It happens for a specific, recurring reason: herdr runs plugin *actions*
    // with no PTY, so `ui` invoked as an action — or from a keybinding wired straight to one —
    // cannot work. Only a pane gets a terminal. Say that instead.
    if let Err(e) = terminal::enable_raw_mode() {
        eprintln!(
            "herdr-lazy ui needs a terminal, and does not have one ({}).",
            e
        );
        eprintln!();
        eprintln!("If you ran this as a herdr plugin action or keybinding: actions get no PTY.");
        eprintln!("Open the pane instead:");
        eprintln!("  {}", crate::manage_pane_hint());
        return Ok(());
    }
    // Alternate screen, hide cursor, and capture mouse. Mouse is opt-out at the terminal
    // level: with capture on, the terminal stops doing its own selection, so anyone who wants
    // to copy text with the mouse would be blocked. SGR mode (1006) is enabled alongside 1000
    // so clicks past column 95 still report correctly.
    let result = write!(out, "\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1006h")
        .and_then(|()| out.flush())
        .and_then(|()| event_loop(&mut out));

    // Restore both the screen and raw mode even if writing to the terminal fails.
    let restore_screen =
        write!(out, "\x1b[0m\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[?1049l").and_then(|()| out.flush());
    let restore_mode = terminal::disable_raw_mode();
    result.and(restore_screen).and(restore_mode)
}

fn event_loop(out: &mut impl Write) -> io::Result<()> {
    let (theme, theme_error) = Theme::configured();
    let mut app = App::load(theme);
    if let Some(error) = theme_error {
        app.flash = Some(format!("Using terminal theme: {error}"));
    }
    let mut last_size = None;
    let mut redraw = true;
    let mut startup_redraws = STARTUP_REDRAWS;

    loop {
        redraw |= app.poll_marketplace();
        let (width, height) = terminal::size().unwrap_or((80, 24));
        let size = (width, height);
        if redraw || last_size != Some(size) || startup_redraws > 0 {
            app.draw(out, width, height)?;
            last_size = Some(size);
            redraw = false;
            startup_redraws = startup_redraws.saturating_sub(1);
        }

        // Terminal input wakes the poll immediately. Only a visible refresh result
        // needs a shorter timeout so its completion reaches the screen sooner.
        let poll_timeout = if app.browser.is_some() && app.marketplace_refresh.is_some() {
            Duration::from_millis(25)
        } else {
            Duration::from_millis(100)
        };
        let key = match event::poll(poll_timeout)? {
            false => continue,
            true => match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    redraw = true;
                    k
                }
                Event::Mouse(m) => {
                    use crossterm::event::MouseEventKind;
                    if let Some(palette) = app.palette.as_mut() {
                        match m.kind {
                            MouseEventKind::ScrollDown => palette.move_cursor(true),
                            MouseEventKind::ScrollUp => palette.move_cursor(false),
                            _ => {}
                        }
                    } else if let Some(picker) = &mut app.theme_picker {
                        match m.kind {
                            MouseEventKind::ScrollDown => picker.move_to(true),
                            MouseEventKind::ScrollUp => picker.move_to(false),
                            _ => {}
                        }
                    } else if let Some(offset) = app.help {
                        let key = match m.kind {
                            MouseEventKind::ScrollUp => Some(KeyCode::Up),
                            MouseEventKind::ScrollDown => Some(KeyCode::Down),
                            _ => None,
                        };
                        if let Some(key) = key {
                            app.help =
                                Some(help_scroll(offset, key, width, height, &app.help_context()));
                        }
                    } else if app.log_view.is_some() {
                        let visible = app
                            .log_view
                            .as_ref()
                            .map(|view| log_visible_lines(height, view.error.is_some()))
                            .unwrap_or(1);
                        let width = (width as usize).saturating_sub(2).max(1);
                        match m.kind {
                            MouseEventKind::ScrollDown => app.scroll_logs(1, visible, width),
                            MouseEventKind::ScrollUp => app.scroll_logs(-1, visible, width),
                            _ => {}
                        }
                    } else if app.detail_of.is_some() {
                        use crossterm::event::MouseEventKind;
                        if !app.awaiting_bind && app.pending_bind.is_none() {
                            match m.kind {
                                MouseEventKind::ScrollDown => {
                                    plugin_detail::scroll_rows(&mut app, width, height, 1);
                                }
                                MouseEventKind::ScrollUp => {
                                    plugin_detail::scroll_rows(&mut app, width, height, -1);
                                }
                                _ => {}
                            }
                        }
                    } else {
                        app.handle_mouse(m, height)?;
                    }
                    redraw = true;
                    continue;
                }
                Event::Resize(..) => {
                    redraw = true;
                    continue;
                }
                _ => continue,
            },
        };

        if let Some(picker) = &mut app.theme_picker {
            if classify(&key) == Action::Quit {
                return Ok(());
            }
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                match picker.key(key.code, width, height) {
                    theme_picker::Action::Continue => {}
                    theme_picker::Action::Cancel => app.theme_picker = None,
                    theme_picker::Action::Apply { value, theme } => {
                        match crate::theme::save(&value) {
                            Ok(()) => {
                                app.theme = theme;
                                app.theme_picker = None;
                                app.flash = Some("Theme saved".to_string());
                            }
                            Err(error) => picker.save_error(error),
                        }
                    }
                }
            }
            continue;
        }

        // Any keypress retires the previous result line.
        app.flash = None;

        // Ctrl+C quits; everything else is a plain, unmodified key.
        //
        // Matching on `KeyCode::Char(c)` alone would also fire for the modified forms, and a
        // pty sends Ctrl+D at end of input — which silently ran "drop from list" on whatever
        // the cursor happened to be on. Destructive actions must not be reachable by a
        // modifier chord the user did not intend.
        if let Some(palette) = app.palette.as_mut() {
            match palette.handle_key(key, width, height) {
                PaletteAction::Continue => {}
                PaletteAction::Close => app.palette = None,
                PaletteAction::Quit => return Ok(()),
                PaletteAction::Run(command) => {
                    app.palette = None;
                    app.run_manage_command(command);
                }
            }
            continue;
        }
        if let Some(offset) = app.help {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                return Ok(());
            }
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                app.help = match key.code {
                    KeyCode::Esc | KeyCode::Char('?' | 'q') => None,
                    key => Some(help_scroll(offset, key, width, height, &app.help_context())),
                };
            }
            continue;
        }

        // Details view: a short list of runnable actions.
        // Confirmation is modal: only an unmodified y can write.
        if app.pending_bind.is_some() {
            match classify(&key) {
                Action::Quit => return Ok(()),
                Action::Command('y' | 'Y') => app.commit_bind(),
                Action::Ignore
                    if key.code == KeyCode::Char('r')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    app.refresh();
                    app.flash = Some("not bound · local snapshot refreshed".into());
                }
                _ => {
                    app.pending_bind = None;
                    app.flash = Some("not bound".to_string());
                }
            }
            continue;
        }

        // Profile operations are confirmation-first: discovery only opens a review, and the
        // actual sync/restore/merge cannot be reached by a single accidental keypress.
        if app.pending_profile.is_some() {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                return Ok(());
            }
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => app.commit_profile_action()?,
                _ => {
                    app.pending_profile = None;
                    app.flash = Some("profile action cancelled".to_string());
                }
            }
            continue;
        }

        // Machine operations are confirmation-first too. The target index is captured when the
        // request is made, so the confirmation cannot drift to another profile.
        if app.pending_machine.is_some() {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                return Ok(());
            }
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => app.commit_machine_action()?,
                _ => {
                    app.pending_machine = None;
                    app.flash = Some("machine action cancelled".to_string());
                }
            }
            continue;
        }

        if app.log_view.is_some() {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                match key.code {
                    KeyCode::Char('c') => return Ok(()),
                    KeyCode::Char('r') => app.refresh(),
                    _ => {}
                }
                continue;
            }
            if key.modifiers.contains(KeyModifiers::ALT) {
                continue;
            }

            let visible = app
                .log_view
                .as_ref()
                .map(|view| log_visible_lines(height, view.error.is_some()))
                .unwrap_or(1);
            let width = (width as usize).saturating_sub(2).max(1);
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.log_view = None;
                    app.flash = None;
                }
                KeyCode::Char('j') | KeyCode::Down => app.scroll_logs(1, visible, width),
                KeyCode::Char('k') | KeyCode::Up => app.scroll_logs(-1, visible, width),
                KeyCode::PageDown => app.scroll_logs(visible as isize, visible, width),
                KeyCode::PageUp => app.scroll_logs(-(visible as isize), visible, width),
                KeyCode::Char('g') | KeyCode::Home => app.seek_logs(false, visible, width),
                KeyCode::Char('G') | KeyCode::End => app.seek_logs(true, visible, width),
                KeyCode::Char('r') => app.reload_logs(),
                _ => {}
            }
            continue;
        }

        if app.machine_view.is_some() {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                match key.code {
                    KeyCode::Char('c') => return Ok(()),
                    KeyCode::Char('r') => app.reload_machine_view(),
                    _ => {}
                }
                continue;
            }
            if key.modifiers.contains(KeyModifiers::ALT) {
                continue;
            }

            let detail = app
                .machine_view
                .as_ref()
                .and_then(|view| view.detail_of)
                .is_some();
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    if detail {
                        if let Some(view) = app.machine_view.as_mut() {
                            view.detail_of = None;
                            view.plugin_cursor = 0;
                        }
                        app.flash = None;
                    } else {
                        app.machine_view = None;
                        app.flash = None;
                    }
                }
                KeyCode::Enter if !detail => {
                    app.machine_view.as_mut().unwrap().open_selected();
                    app.flash = None;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    if detail {
                        app.machine_view.as_mut().unwrap().move_plugin(true);
                    } else {
                        app.machine_view.as_mut().unwrap().move_machine(true);
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if detail {
                        app.machine_view.as_mut().unwrap().move_plugin(false);
                    } else {
                        app.machine_view.as_mut().unwrap().move_machine(false);
                    }
                }
                KeyCode::Char('g') | KeyCode::Home => {
                    if detail {
                        app.machine_view.as_mut().unwrap().plugin_cursor = 0;
                    } else {
                        app.machine_view.as_mut().unwrap().cursor = 0;
                    }
                }
                KeyCode::Char('G') | KeyCode::End => {
                    if let Some(view) = app.machine_view.as_mut() {
                        if detail {
                            view.plugin_cursor = view
                                .entries
                                .get(view.selected_index())
                                .map(|entry| entry.rows.len().saturating_sub(1))
                                .unwrap_or(0);
                        } else {
                            view.cursor = view.entries.len().saturating_sub(1);
                        }
                    }
                }
                KeyCode::Char('i') if detail => app.request_machine_action(MachineAction::Sync),
                KeyCode::Char('u') if detail => app.request_machine_action(MachineAction::Update),
                KeyCode::Char('r') => app.reload_machine_view(),
                KeyCode::Char('?') => app.help = Some(0),
                _ => {}
            }
            continue;
        }

        if let Some(idx) = app.detail_of {
            if app.provenance_scroll.is_some() {
                match key.code {
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        return Ok(())
                    }
                    KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        app.refresh()
                    }
                    KeyCode::Esc | KeyCode::Char('p' | 'q') => app.provenance_scroll = None,
                    KeyCode::Char('j') | KeyCode::Down => {
                        plugin_detail::scroll_rows(&mut app, width, height, 1)
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        plugin_detail::scroll_rows(&mut app, width, height, -1)
                    }
                    KeyCode::PageDown => plugin_detail::scroll_page(&mut app, width, height, true),
                    KeyCode::PageUp => plugin_detail::scroll_page(&mut app, width, height, false),
                    _ => {}
                }
                continue;
            }
            let n = app
                .rows
                .get(idx)
                .and_then(Row::plugin_detail)
                .map(|d| App::bindable(d).len())
                .unwrap_or(0);
            // Ctrl-chords first: a plain `j` moves, but Ctrl+J is a pty's Enter, and a
            // later arm would never see it.
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                match key.code {
                    KeyCode::Char('j') | KeyCode::Char('m') if !app.awaiting_bind => {
                        if plugin_detail::confirm_selection_visible(&mut app, width, height) {
                            app.run_detail_action();
                        }
                    }
                    KeyCode::Char('c') => return Ok(()),
                    KeyCode::Char('r') => app.refresh(),
                    _ => {}
                }
                continue;
            }
            // Waiting for the letter to bind to: take it and nothing else.
            if app.awaiting_bind {
                app.awaiting_bind = false;
                match key.code {
                    KeyCode::Char(c) if c.is_ascii_alphabetic() => {
                        if plugin_detail::confirm_selection_visible(&mut app, width, height) {
                            app.bind_selected(c);
                        }
                    }
                    KeyCode::Esc => app.flash = Some("not bound".to_string()),
                    _ => app.flash = Some("that is not a letter — nothing bound".to_string()),
                }
                continue;
            }

            match key.code {
                KeyCode::Char('b') => {
                    if plugin_detail::confirm_selection_visible(&mut app, width, height) {
                        app.awaiting_bind = true;
                        app.flash = None;
                    }
                }
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.detail_of = None;
                    app.flash = None;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    if app.detail_cursor + 1 < n {
                        app.detail_cursor += 1;
                        plugin_detail::reveal_selection(&mut app, width, height);
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    app.detail_cursor = app.detail_cursor.saturating_sub(1);
                    plugin_detail::reveal_selection(&mut app, width, height);
                }
                KeyCode::PageDown => plugin_detail::scroll_page(&mut app, width, height, true),
                KeyCode::PageUp => plugin_detail::scroll_page(&mut app, width, height, false),
                KeyCode::Enter => {
                    if plugin_detail::confirm_selection_visible(&mut app, width, height) {
                        app.run_detail_action();
                    }
                }
                KeyCode::Char('p') if app.rows[idx].plugin_detail().is_some() => {
                    app.provenance_scroll = Some(0);
                    app.flash = None;
                }
                KeyCode::Char('L') => app.open_logs_for(idx),
                _ => {}
            }
            continue;
        }

        // Reading someone else's list: a text field while the repository is being typed, a
        // menu once there are rows. Printable keys belong to the field in the first half, so
        // the two halves cannot share a keymap.
        if app.adopt.is_some() {
            let asking = app.adopt.as_ref().is_some_and(|a| a.asking());
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') if !asking => {
                    app.adopt = None;
                    app.flash = None;
                }
                KeyCode::Esc => {
                    app.adopt = None;
                    app.flash = None;
                }
                KeyCode::Enter if asking => app.load_adopt(),
                KeyCode::Enter => app.apply_adopt(),
                KeyCode::Char('j') | KeyCode::Char('m')
                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    if asking {
                        app.load_adopt()
                    } else {
                        app.apply_adopt()
                    }
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(())
                }
                KeyCode::Backspace if asking => {
                    app.flash = None;
                    if let Some(a) = app.adopt.as_mut() {
                        a.spec.pop();
                    }
                }
                // A repository name is typed, so nothing here may bind a plain letter — the
                // same rule the marketplace browser needed after `a` and `o` ate search terms.
                KeyCode::Char(c) if asking && !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    app.flash = None;
                    if let Some(a) = app.adopt.as_mut() {
                        a.spec.push(c);
                    }
                }
                KeyCode::Char(' ') => {
                    if let Some(a) = app.adopt.as_mut() {
                        a.toggle()
                    }
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    if let Some(a) = app.adopt.as_mut() {
                        a.move_cursor(true)
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if let Some(a) = app.adopt.as_mut() {
                        a.move_cursor(false)
                    }
                }
                _ => {}
            }
            continue;
        }

        // Agent recommendations are a modal, presentation-only picker. Adding a recommendation
        // uses the same list-writing path as extras, while dismissing it changes only this view.
        if app.recommendations.is_some() {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                return Ok(());
            }
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.recommendations = None;
                    app.flash = None;
                }
                KeyCode::Char(' ') => app.recommendations.as_mut().unwrap().toggle(),
                KeyCode::Enter => app.apply_recommendations(),
                KeyCode::Char('j') | KeyCode::Char('m')
                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    app.apply_recommendations()
                }
                KeyCode::Char('d') => {
                    let remaining = app.recommendations.as_mut().unwrap().dismiss();
                    app.flash = Some("recommendation dismissed for this view".to_string());
                    if !remaining {
                        app.recommendations = None;
                    }
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    app.recommendations.as_mut().unwrap().move_cursor(true)
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    app.recommendations.as_mut().unwrap().move_cursor(false)
                }
                _ => {}
            }
            continue;
        }

        // The picker is a menu, not a text field, so plain letters can stay commands here —
        // but it is still modal: nothing below may act on the list hidden behind it.
        if app.extras.is_some() {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.extras = None;
                    app.flash = None;
                }
                KeyCode::Char(' ') => app.extras.as_mut().unwrap().toggle(),
                // Enter, plus the raw bytes a pty may send instead of it — the same pair the
                // browser handles, for the same reason.
                KeyCode::Enter => app.apply_extras(),
                KeyCode::Char('j') | KeyCode::Char('m')
                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    app.apply_extras()
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(())
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    app.extras.as_mut().unwrap().move_cursor(true)
                }
                KeyCode::Char('k') | KeyCode::Up => app.extras.as_mut().unwrap().move_cursor(false),
                _ => {}
            }
            continue;
        }

        // The browser is a text field: printable keys type into it rather than acting as
        // commands, so its input is handled before the list's keymap is consulted.
        if app.browser.is_some() {
            match key.code {
                KeyCode::Esc => {
                    // Rebuild the list, not just hide the browser. Opening the browser
                    // refreshes the marketplace cache, and the `↑` markers are computed from
                    // that cache when the rows are built — so without this, the one action
                    // that fetches fresh information is also the one whose result you cannot
                    // see until something else happens to reload.
                    app.browser = None;
                    app.flash = None;
                    app.refresh();
                }
                // Enter, plus the raw bytes some terminals deliver instead of it: Ctrl+J is
                // LF and Ctrl+M is CR. A pty that translates CR to LF would otherwise leave
                // Enter doing nothing at all, with no hint as to why.
                KeyCode::Enter => app.add_and_return(),
                KeyCode::Char('j') | KeyCode::Char('m')
                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    app.add_and_return()
                }
                // NOTHING here may bind a plain letter. The query is a text field, so `a`
                // and `o` must type an "a" and an "o" — binding them to add and open made
                // "worktree" search for "wrktree", and typing any word containing an "a"
                // silently wrote to the user's list. Commands in this view take a modifier.
                KeyCode::Char('o') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    app.open_selected_url()
                }
                KeyCode::Down => app.browser.as_mut().unwrap().move_down(),
                KeyCode::Up => app.browser.as_mut().unwrap().move_up(),
                // Tab, because every printable key belongs to the query here.
                KeyCode::Tab => app.browser.as_mut().unwrap().cycle_category(true),
                KeyCode::BackTab => app.browser.as_mut().unwrap().cycle_category(false),
                KeyCode::Backspace => {
                    app.flash = None;
                    app.browser.as_mut().unwrap().backspace();
                }
                KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    app.open_browser(true)
                }
                KeyCode::Char('f') if key.modifiers == KeyModifiers::CONTROL => {
                    app.browser.as_mut().unwrap().cycle_install_filter();
                }
                KeyCode::Char('n') if key.modifiers == KeyModifiers::CONTROL => {
                    app.browser.as_mut().unwrap().toggle_sort();
                }
                KeyCode::Char('l') if key.modifiers == KeyModifiers::CONTROL => {
                    app.browser.as_mut().unwrap().reset();
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(())
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    app.flash = None;
                    app.browser.as_mut().unwrap().push(c);
                }
                _ => {}
            }
            continue;
        }

        if app.profile_open {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                return Ok(());
            }
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.profile_open = false;
                    app.flash = None;
                }
                KeyCode::Char('s') => app.request_profile_action(ProfileAction::Sync),
                KeyCode::Char('m') => app.request_profile_action(ProfileAction::Merge),
                KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    app.refresh();
                    app.flash = Some("re-read workspace profile".to_string());
                }
                KeyCode::Char('r') => app.request_profile_action(ProfileAction::Restore),
                _ => {}
            }
            continue;
        }

        if command_palette::is_open_key(key) {
            app.palette = Some(Palette::new(&app));
            continue;
        }

        if let Some(command) = ManageCommand::for_key(key) {
            app.run_manage_command(command);
            continue;
        }

        match classify(&key) {
            Action::Quit => return Ok(()),
            Action::Ignore if !matches!(key.code, KeyCode::Char(_)) => {}
            Action::Ignore => continue,
            Action::Command(_) => {}
        }

        match key.code {
            KeyCode::Char('q') => return Ok(()),
            // Esc clears a selection first; only an unselected Esc quits. Quitting while
            // rows are ticked would silently discard work the user was midway through.
            KeyCode::Esc => {
                if app.any_picked() {
                    app.clear_picks();
                    app.flash = Some("selection cleared".to_string());
                } else {
                    return Ok(());
                }
            }

            KeyCode::Char('j') | KeyCode::Down => {
                if app.cursor + 1 < app.rows.len() {
                    app.cursor += 1;
                }
            }
            KeyCode::Char('k') | KeyCode::Up => app.cursor = app.cursor.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => app.cursor = 0,
            KeyCode::Char('G') | KeyCode::End => app.cursor = app.rows.len().saturating_sub(1),

            // One rule: lowercase acts on the row under the cursor, uppercase on everything.
            //
            // The letters follow lazy.nvim (i/I install, u/U update, x/X clean, r/R restore),
            // because most people arriving here already have those in their fingers. lazy's
            // `S` (sync = install + clean + update) is deliberately NOT copied: it sits
            // outside that rule, and a key that quietly uninstalls things under a gentle name
            // is the wrong thing to inherit. See the `S` arm below.
            // Space / Enter tick the row; every bulk action then applies to what is ticked.
            KeyCode::Char(' ') | KeyCode::Enter => app.toggle_pick(),
            KeyCode::Char('I' | 'U' | 'X' | 'R') if !app.require_current_bundle() => continue,
            KeyCode::Char('i') => app.install_targets()?,
            KeyCode::Char('I') => {
                suspended(|| {
                    let _ = crate::cmd_sync(false, &[]);
                })?;
                app.refresh();
            }
            KeyCode::Char('u') => app.update_targets()?,
            KeyCode::Char('U') => {
                suspended(|| {
                    let _ = crate::cmd_update(&[]);
                })?;
                app.refresh();
            }
            KeyCode::Char('x') => app.apply_lifecycle(LifecycleAction::Uninstall),
            KeyCode::Char('X') => {
                suspended(|| {
                    let _ = crate::cmd_sync(true, &[]);
                })?;
                app.refresh();
            }
            KeyCode::Char('r') => app.restore_targets()?,
            KeyCode::Char('R') => {
                suspended(|| {
                    let _ = crate::cmd_restore(&[]);
                })?;
                app.refresh();
            }
            KeyCode::Char('E') => app.apply_lifecycle(LifecycleAction::Enable),
            KeyCode::Char('D') => app.apply_lifecycle(LifecycleAction::Disable),
            KeyCode::Char('a') => app.adopt_targets(),
            KeyCode::Char('A') => {
                app.flash = Some(match crate::toggle_auto_sync() {
                    Ok((_, msg)) => msg,
                    Err(e) => format!("could not change auto-sync: {}", e),
                })
            }
            KeyCode::Char('d') => app.drop_selected(),
            KeyCode::Char('T') => {
                app.theme_picker = Some(theme_picker::Picker::new(
                    app.theme,
                    std::env::var_os(crate::theme::ENV_KEY).is_some(),
                ));
            }

            // Keys lazy.nvim has that this does not. Rather than doing nothing — which reads
            // as "the pane is broken" to someone whose fingers know lazy — say where the
            // equivalent lives.
            KeyCode::Char('S') => {
                app.flash = Some(
                    "no single sync key here — [I] install all · [U] update all · \
                     [X] remove what is not in your list"
                        .to_string(),
                )
            }
            KeyCode::Char('C') | KeyCode::Char('c') => {
                app.flash = Some("no check yet — [U] updates and reports what moved".to_string())
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marketplace_entry(name: &str) -> crate::registry::Entry {
        crate::registry::Entry {
            full_name: name.to_string(),
            ..Default::default()
        }
    }

    fn draw_list_frame(app: &App, width: u16) -> String {
        let mut output = Vec::new();
        app.draw(&mut output, width, 14).unwrap();
        String::from_utf8(output).unwrap()
    }

    fn list_frame_row(frame: &str, row: usize) -> &str {
        let (_, row) = frame.split_once(&format!("\x1b[{row};1H")).unwrap();
        let end = row
            .match_indices("\x1b[")
            .find_map(|(start, _)| {
                let command = row[start + 2..].chars().find(|ch| ('@'..='~').contains(ch));
                (command == Some('H')).then_some(start)
            })
            .unwrap_or(row.len());
        &row[..end]
    }

    pub(super) fn list_row_text(row: &str) -> String {
        let mut segments = row.split("\x1b[");
        let mut text = segments.next().unwrap().to_string();
        for segment in segments {
            let end = segment.find(|ch| ('@'..='~').contains(&ch)).unwrap();
            text.push_str(&segment[end + 1..]);
        }
        text
    }

    #[test]
    fn manage_supporting_information_uses_the_row_foreground() {
        for preset in crate::theme::PRESETS {
            let mut app = App {
                rows: rows(&[Spec::parse("owner/a"), Spec::parse("owner/b")], &[]),
                theme: preset.palette,
                ..App::default()
            };
            for row in &mut app.rows {
                row.commit = Some("af06d0ad3fd99dc06027de187f1369328bf2d455".into());
            }

            let frame = draw_list_frame(&app, 120);
            let selection = app.theme.selection();
            for (offset, fg) in [selection.foreground(), crate::theme::Color::Ansi(39)]
                .into_iter()
                .enumerate()
            {
                let row = list_frame_row(&frame, LIST_TOP + 1 + offset);
                let (name, tail) = row.split_once("\x1b[22m").unwrap();
                assert!(name.contains(&format!("{fg} ")), "{row:?}");
                assert!(tail.contains("af06d0ad3fd9") && tail.contains("in your list"));
                assert!(!tail.contains("\x1b[2m"), "{row:?}");
                assert_eq!(row.starts_with(&selection.to_string()), offset == 0);
            }
            let header = frame.split("\x1b[2;1H").next().unwrap();
            assert!(!header.contains("\x1b[2m"), "{header:?}");
            assert!(list_frame_row(&frame, 2).starts_with("\x1b[2m─"));
        }
    }

    #[test]
    fn selection_surface_keeps_custom_status_and_metadata_readable() {
        use crate::browse::Browser;
        use crate::theme::Color;

        let colors = std::env::var("COLORFGBG").unwrap_or_default();
        let light = matches!(colors.rsplit_once(';'), Some((_, "7" | "15")));
        let (low_contrast, foreground, distinct) = if light {
            (0xffffff, 0x000000, 0x206b37)
        } else {
            (0x000000, 0xffffff, 0xa6e3a1)
        };
        let theme = Theme::parse_custom(&format!(
            "warning=#{low_contrast:06x},success=#{distinct:06x}"
        ))
        .unwrap();
        let mut app = App {
            rows: rows(&[Spec::parse("owner/a"), Spec::parse("owner/b")], &[]),
            theme,
            ..App::default()
        };
        app.rows[0].commit = Some("af06d0ad3fd9".into());
        let frame = draw_list_frame(&app, 120);
        let managed = list_frame_row(&frame, LIST_TOP + 1);
        let foreground = Color::Rgb(foreground);
        assert!(
            managed.contains(&format!("{foreground}Missing")),
            "{managed:?}"
        );
        assert!(managed.contains("af06d0ad3fd9") && !managed.contains("\x1b[2m"));
        assert!(list_frame_row(&frame, LIST_TOP + 2)
            .contains(&format!("{}Missing", Color::Rgb(low_contrast))));

        app.browser = Some(Browser::new(
            vec![marketplace_entry("owner/a")],
            "cached".into(),
            vec!["owner/a".into()],
            Some(&[]),
        ));
        let frame = draw_list_frame(&app, 120);
        let marketplace = list_frame_row(&frame, 4);
        assert!(marketplace.contains(&format!("{}Listed", Color::Rgb(distinct))));
        assert!(!marketplace.contains("\x1b[2m"));
    }

    #[test]
    fn selection_surface_reserves_the_last_column_of_picked_manage_rows() {
        let mut app = App {
            rows: rows(&[Spec::parse("owner/a"), Spec::parse("owner/b")], &[]),
            ..App::default()
        };
        app.rows[0].picked = true;
        for width in 12..=15 {
            let frame = draw_list_frame(&app, width);
            for index in 0..=1 {
                let row = list_frame_row(&frame, LIST_TOP + 1 + index);
                for pass in row.split("\x1b[1G") {
                    let text = list_row_text(pass);
                    let cells = terminal_text::display_width(&text);
                    assert!(cells < usize::from(width), "width {width}: {text:?}");
                }
            }
        }
    }

    #[test]
    fn selection_surface_reaches_the_last_usable_cell_with_joined_emoji() {
        use unicode_width::UnicodeWidthStr;

        let mut entry = marketplace_entry("owner/editor");
        entry.description = "👩‍💻".into();
        let app = App {
            browser: Some(crate::browse::Browser::new(
                vec![entry],
                "cached".into(),
                Vec::new(),
                Some(&[]),
            )),
            ..App::default()
        };
        let frame = draw_list_frame(&app, 120);
        let row = list_frame_row(&frame, 4);
        assert!(row.contains("👩‍💻"));
        let painted = row
            .split("\x1b[1G")
            .map(|pass| list_row_text(pass).width())
            .max()
            .unwrap();
        assert_eq!(painted, 119, "{row:?}");
    }

    #[test]
    fn focused_list_rows_keep_the_background_through_status_and_padding() {
        use crate::browse::Browser;
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let terminal_background = match std::env::var("COLORFGBG")
            .unwrap_or_default()
            .rsplit_once(';')
        {
            Some((_, "7")) => "\x1b[107m",
            Some((_, "15")) => "\x1b[47m",
            _ => "\x1b[100m",
        };
        let (custom_colors, custom_background) = if terminal_background == "\x1b[100m" {
            ("warning=#f9e2af,success=#a6e3a1", "\x1b[48;2;48;48;48m")
        } else {
            ("warning=#825400,success=#206b37", "\x1b[48;2;238;238;238m")
        };
        for (theme, background) in [
            (Theme::default(), terminal_background),
            (crate::theme::PRESETS[1].palette, "\x1b[48;2;49;50;68m"),
            (
                Theme::parse_custom(custom_colors).unwrap(),
                custom_background,
            ),
        ] {
            for browser_open in [false, true] {
                let mut app = App {
                    rows: rows(&[Spec::parse("owner/a"), Spec::parse("owner/二")], &[]),
                    browser: browser_open.then(|| {
                        Browser::new(
                            vec![marketplace_entry("owner/a"), marketplace_entry("owner/b")],
                            "cached".into(),
                            vec!["owner/a".into(), "owner/b".into()],
                            Some(&[]),
                        )
                    }),
                    theme,
                    ..App::default()
                };
                let top = if browser_open { 3 } else { LIST_TOP } as u16;
                let (role, status) = if browser_open {
                    (Role::Success, "Listed")
                } else {
                    (Role::Warning, "Missing")
                };
                for offset in 0..=1 {
                    if offset == 1 {
                        app.handle_mouse(
                            MouseEvent {
                                kind: MouseEventKind::Down(MouseButton::Left),
                                column: 0,
                                row: top + offset,
                                modifiers: KeyModifiers::NONE,
                            },
                            14,
                        )
                        .unwrap();
                    }
                    for width in [2, 40, 80, 120] {
                        let mut output = Vec::new();
                        app.draw(&mut output, width, 14).unwrap();
                        let frame = String::from_utf8(output).unwrap();
                        assert_eq!(frame.matches(background).count(), 1);
                        let (before, highlighted) = frame.split_once(background).unwrap();
                        assert!(before.ends_with(&format!("\x1b[{};1H", top + offset + 1)));
                        let (fill, highlighted) = highlighted.split_once("\x1b[1G").unwrap();
                        assert_eq!(fill, " ".repeat(usize::from(width - 1)));
                        let (row, after) = highlighted.split_once("\x1b[49m").unwrap();
                        let pointer = if !browser_open && offset == 1 && width == 2 {
                            '+'
                        } else {
                            '>'
                        };
                        let text = list_row_text(row);
                        assert!(text.starts_with(pointer));
                        if width >= 40 {
                            assert!(row.contains(&format!("{}{status}", theme.color(role))));
                        }
                        assert!(!row.contains("\x1b[0m"));
                        assert!(after.starts_with("\x1b[") && !after.contains("\x1b[49m"));
                        let cells = terminal_text::display_width(&text);
                        assert!(cells <= usize::from(width - 1));
                    }
                }
            }
        }
    }

    #[test]
    fn marketplace_completion_keeps_query_and_selected_plugin() {
        let (send, receive) = mpsc::channel();
        let installed = [
            installed_at("OWNER", "worktree-one", 0),
            installed_at("owner", "worktree-two", 0),
        ];
        let mut app = App {
            browser: Some(crate::browse::Browser::new(
                vec![
                    marketplace_entry("owner/worktree-one"),
                    marketplace_entry("owner/worktree-two"),
                    marketplace_entry("owner/worktree-three"),
                ],
                "cached".to_string(),
                vec!["owner/worktree-three".to_string()],
                Some(&installed),
            )),
            marketplace_refresh: Some(receive),
            ..Default::default()
        };
        let browser = app.browser.as_mut().unwrap();
        browser.query = "WoRkTrEe".to_string();
        browser.category = Some("worktree");
        browser.cycle_install_filter();
        browser.toggle_sort();
        assert_eq!(browser.results().len(), 2);
        browser.move_down();

        assert!(!app.poll_marketplace());
        send.send(Ok(MarketplaceUpdate {
            entries: vec![
                marketplace_entry("OWNER/WORKTREE-TWO"),
                marketplace_entry("owner/worktree-one"),
                marketplace_entry("owner/note"),
                marketplace_entry("owner/worktree-three"),
            ],
            note: "just refreshed".to_string(),
            installed: Some(vec![
                installed_at("owner", "worktree-two", 0),
                installed_at("owner", "worktree-three", 0),
            ]),
        }))
        .unwrap();
        assert!(app.poll_marketplace());
        let browser = app.browser.as_ref().unwrap();
        assert_eq!(browser.query, "WoRkTrEe");
        assert_eq!(browser.category, Some("worktree"));
        assert_eq!(browser.install_filter_label(), "installed");
        assert_eq!(browser.sort_label(), "name");
        assert_eq!(
            browser
                .results()
                .iter()
                .map(|entry| entry.full_name.as_str())
                .collect::<Vec<_>>(),
            ["owner/worktree-three", "OWNER/WORKTREE-TWO"],
        );
        assert_eq!(browser.cursor, 1);
        assert_eq!(browser.selected().unwrap().full_name, "OWNER/WORKTREE-TWO");
        assert_eq!(browser.source_note, "just refreshed");
        assert!(!app.poll_marketplace());
    }

    #[test]
    fn marketplace_ignores_duplicate_requests_and_completion_after_close() {
        let (send, receive) = mpsc::channel();
        let mut app = App {
            marketplace_refresh: Some(receive),
            ..Default::default()
        };
        app.start_marketplace_refresh(|| unreachable!("another request is already running"));
        send.send(Ok(MarketplaceUpdate {
            entries: Vec::new(),
            note: "just refreshed".to_string(),
            installed: Some(Vec::new()),
        }))
        .unwrap();

        assert!(!app.poll_marketplace());
        assert!(app.browser.is_none());
        assert!(app.marketplace_refresh.is_none());
    }

    #[test]
    fn marketplace_inventory_failure_invalidates_filters_and_recovers_selection() {
        let installed = vec![
            installed_at("owner", "worktree-one", 0),
            installed_at("owner", "worktree-two", 0),
        ];
        let entries = || {
            vec![
                marketplace_entry("owner/worktree-one"),
                marketplace_entry("owner/worktree-two"),
                marketplace_entry("owner/worktree-three"),
            ]
        };
        let mut app = App {
            browser: Some(crate::browse::Browser::new(
                entries(),
                "cached".to_string(),
                Vec::new(),
                Some(&installed),
            )),
            marketplace_installed: Some(installed.clone()),
            ..Default::default()
        };
        let browser = app.browser.as_mut().unwrap();
        browser.cycle_install_filter();
        browser.move_down();
        assert_eq!(browser.selected().unwrap().full_name, "owner/worktree-two");

        for _ in 0..2 {
            app.apply_marketplace_result(Ok(MarketplaceUpdate {
                entries: entries(),
                note: "just refreshed".to_string(),
                installed: None,
            }));
            let mut failed = Vec::new();
            app.draw_browser(&mut failed, 40, 12).unwrap();
            let failed = String::from_utf8(failed).unwrap();
            assert!(failed.contains("Install state unavailable"), "{failed:?}");
            assert!(!failed.contains("2/3"), "{failed:?}");
            assert!(app.browser.as_ref().unwrap().selected().is_none());
            assert!(app.marketplace_installed.is_none());
        }

        app.apply_marketplace_result(Ok(MarketplaceUpdate {
            entries: entries(),
            note: "just refreshed".to_string(),
            installed: Some(installed),
        }));
        let browser = app.browser.as_mut().unwrap();
        assert_eq!(browser.install_filter_label(), "installed");
        assert_eq!(browser.selected().unwrap().full_name, "owner/worktree-two");

        app.apply_marketplace_result(Ok(MarketplaceUpdate {
            entries: entries(),
            note: "just refreshed".to_string(),
            installed: None,
        }));
        let browser = app.browser.as_mut().unwrap();
        browser.cycle_install_filter();
        assert_eq!(browser.install_filter_label(), "not installed");
        assert!(browser.results().is_empty());
        browser.cycle_install_filter();
        assert_eq!(browser.results().len(), 3);
        assert!(browser
            .results()
            .iter()
            .all(|entry| !browser.is_installed(entry)));
        let mut unfiltered = Vec::new();
        app.draw_browser(&mut unfiltered, 40, 12).unwrap();
        assert!(String::from_utf8(unfiltered)
            .unwrap()
            .contains("Install state unavailable"));
    }

    #[test]
    fn marketplace_distinguishes_loading_and_refresh_failure_from_no_match() {
        let (send, receive) = mpsc::channel();
        let mut app = App {
            browser: Some(crate::browse::Browser::new(
                Vec::new(),
                String::new(),
                Vec::new(),
                Some(&[]),
            )),
            marketplace_refresh: Some(receive),
            ..Default::default()
        };
        let mut loading = Vec::new();
        app.draw_browser(&mut loading, 80, 24).unwrap();
        assert!(String::from_utf8(loading)
            .unwrap()
            .contains("Loading marketplace"));

        send.send(Err("offline".to_string())).unwrap();
        assert!(app.poll_marketplace());
        let mut failed = Vec::new();
        app.draw_browser(&mut failed, 80, 24).unwrap();
        let failed = String::from_utf8(failed).unwrap();
        assert!(failed.contains("refresh failed: offline"));
        assert!(failed.contains("Ctrl+R retries"));
        assert!(!failed.contains("No matches"));
    }

    #[test]
    fn footer_leaves_the_host_owned_terminal_row_visible() {
        assert_eq!(footer_start_row(50), 47);
        assert_eq!(footer_start_row(1), 0);
    }

    #[test]
    fn rule_leaves_a_terminal_margin_for_crlf() {
        assert_eq!(rule_line(80).chars().count(), 79);
        assert_eq!(rule_line(200).chars().count(), 199);
        assert_eq!(rule_line(240).chars().count(), 200);
        assert!(rule_line(80).chars().count() < 80);
    }

    #[test]
    fn help_layout_fits_short_panes_and_reaches_the_final_shortcut() {
        for (width, height) in [(40, 9), (40, 11), (80, 24), (100, 30), (160, 48)] {
            let (columns, visible, _) = help_viewport(width, height);
            let lines = help_lines(columns, "");
            let total = lines.len();
            assert!(lines
                .iter()
                .all(|(_, line)| terminal_text::display_width(line) <= columns));

            let footer_row = footer_start_row(height);
            let footer_position = format!("\x1b[{footer_row};1H");
            let frame = |offset| {
                let app = App {
                    help: Some(offset),
                    ..App::default()
                };
                let mut output = Vec::new();
                app.draw(&mut output, width, height).unwrap();
                let output = String::from_utf8(output).unwrap();
                assert!(!output.contains('\n'));
                for movement in output
                    .split("\x1b[")
                    .filter(|part| part.starts_with(|c: char| c.is_ascii_digit()))
                {
                    if let Some((row, _)) = movement.split_once(";1H") {
                        assert!(row.parse::<u16>().unwrap() <= footer_row);
                    }
                }
                output
            };
            let controls = "Esc Back · ↑↓ PgUp/PgDn Scroll";
            let first = frame(0);
            assert!(first.contains("Keyboard shortcuts"));
            assert!(first.contains("Lowercase acts"));
            let end = visible.min(total);
            if end < total {
                assert!(!first.contains("quit from the plugin list"));
            }
            assert!(first.ends_with(&format!("{footer_position}{controls} · {end}/{total}")));
            let last = help_scroll(0, KeyCode::End, width, height, "");
            let final_frame = frame(last);
            assert!(final_frame.contains("quit from the plugin list"));
            assert!(
                final_frame.ends_with(&format!("{footer_position}{controls} · {total}/{total}"))
            );
            assert_eq!(frame(usize::MAX), final_frame);
        }
    }

    #[test]
    fn help_navigation_clamps_after_page_and_terminal_resize() {
        let (width, height) = (24, 10);
        let (_, visible, _) = help_viewport(width, height);
        let page = help_scroll(0, KeyCode::PageDown, width, height, "");
        assert_eq!(page, visible);
        assert_eq!(help_scroll(page, KeyCode::PageUp, width, height, ""), 0);
        assert_eq!(help_scroll(0, KeyCode::Up, width, height, ""), 0);

        let app = App {
            help: Some(0),
            ..App::default()
        };
        for (width, controls) in [(24, "Esc Back · ↑↓ Scroll"), (20, "Esc Back · ↑↓")] {
            let mut output = Vec::new();
            app.draw(&mut output, width, height).unwrap();
            assert!(String::from_utf8(output)
                .unwrap()
                .ends_with(&format!("\x1b[7;1H{controls}")));
        }

        let narrow_end = help_scroll(0, KeyCode::End, width, height, "");
        let wide_end = help_scroll(0, KeyCode::End, 80, 24, "");
        assert!(narrow_end > wide_end);
        assert_eq!(
            help_scroll(narrow_end, KeyCode::Up, 80, 24, ""),
            wide_end - 1
        );
        assert_eq!(help_scroll(narrow_end, KeyCode::Home, 80, 24, ""), 0);
    }

    fn github(owner: &str, repo: &str, commit: &str, enabled: bool) -> Installed {
        Installed {
            plugin_id: repo.to_string(),
            name: repo.to_string(),
            enabled,
            source_kind: "github".to_string(),
            slug: Some(format!("{}/{}", owner, repo)),
            source_scope: crate::plugin_trust::SourceScope::from_fields(
                "github",
                Some(&crate::json::Value::Str(owner.to_owned())),
                Some(&crate::json::Value::Str(repo.to_owned())),
                None,
            ),
            resolved_commit: Some(commit.to_string()),
            source_values: vec![owner.to_string(), repo.to_string()],
            ..Default::default()
        }
    }

    fn local(id: &str) -> Installed {
        Installed {
            plugin_id: id.to_string(),
            name: id.to_string(),
            enabled: true,
            source_kind: "local".to_string(),
            slug: None,
            resolved_commit: None,
            source_values: vec!["local".to_string()],
            ..Default::default()
        }
    }

    const SHA: &str = "f32b0825f12543c1d03e54fb10d1741c40d66cdc";
    const OTHER: &str = "a8f86ec4103bc367b52e547b492483f3b792a952";

    fn profile(
        entries: &[&str],
        lock_status: crate::profile::LockStatus,
    ) -> crate::profile::WorkspaceProfile {
        let root = std::path::PathBuf::from("/repo/project");
        let directory = root.join(crate::profile::PROFILE_DIRECTORY);
        crate::profile::WorkspaceProfile {
            root,
            list_path: directory.join(crate::profile::PROFILE_LIST_NAME),
            lock_path: directory.join(crate::profile::PROFILE_LOCK_NAME),
            specs: entries.iter().map(|entry| Spec::parse(entry)).collect(),
            lock_status,
        }
    }

    fn version(s: &str) -> HerdrVersion {
        HerdrVersion::parse(s).expect("test version should parse")
    }

    #[test]
    fn bundle_entries_report_their_state() {
        let desired: Vec<Spec> = ["o/installed", "o/absent", &format!("o/pinned@{}", OTHER)]
            .iter()
            .map(|l| Spec::parse(l))
            .collect();
        let installed = vec![
            github("o", "installed", SHA, true),
            github("o", "pinned", SHA, true), // pinned to OTHER, sitting at SHA
        ];

        let r = rows(&desired, &installed);
        assert_eq!(r[0].status, Status::Ok);
        assert_eq!(r[1].status, Status::Missing);
        assert_eq!(
            r[2].status,
            Status::Drifted {
                have: SHA.to_string()
            }
        );
    }

    #[test]
    fn bundle_provenance_does_not_use_the_operational_tie_breaker() {
        let desired = [Spec::parse("owner/plugin/Tools")];
        let mut exact = github("OWNER", "PLUGIN/Tools", SHA, true);
        exact.plugin_id = "exact".into();
        let mut duplicate = github("owner", "plugin/Tools", OTHER, false);
        duplicate.plugin_id = "duplicate".into();
        let mut sibling = github("owner", "plugin/tools", OTHER, false);
        sibling.plugin_id = "sibling".into();
        let root = github("owner", "plugin", OTHER, true);

        for candidates in [
            [exact.clone(), duplicate.clone()],
            [duplicate, exact.clone()],
        ] {
            let r = rows(&desired, &candidates);
            let winner = &candidates[1];
            assert_eq!(
                r[0].installed.as_ref().map(|(id, _)| id),
                Some(&winner.plugin_id)
            );
            assert_eq!(r[0].enabled, Some(winner.enabled));
            assert_eq!(r[0].commit, winner.resolved_commit);
            assert!(r[0].plugin_detail().is_none());
            assert_eq!(
                r[0].status,
                if winner.enabled {
                    Status::Ok
                } else {
                    Status::Disabled
                }
            );
            for line in [
                "Resolved revision · Unknown",
                "Provenance · Unknown",
                "Installation recorded · Unknown",
            ] {
                assert!(r[0].trust.lines().iter().any(|fact| fact == line));
            }
        }

        for candidates in [
            [exact.clone(), root.clone(), sibling.clone()],
            [sibling, root, exact],
        ] {
            let r = rows(&desired, &candidates);
            assert!(r[0]
                .trust
                .lines()
                .contains(&"Resolved revision · Unknown".to_string()));
            assert!(r[0].plugin_detail().is_none());
        }
    }

    #[test]
    fn row_payload_ids_are_unique_across_the_snapshot_and_case_sensitive() {
        let desired = [Spec::parse("owner/plugin")];
        let exact = github("owner", "plugin", SHA, true);
        for (id, unique) in [("plugin", false), ("Plugin", true)] {
            let mut malformed = local(id);
            malformed.name = "unrelated".into();
            malformed.source_scope = crate::plugin_trust::SourceScope::Invalid(None);
            for candidates in [
                [exact.clone(), malformed.clone()],
                [malformed, exact.clone()],
            ] {
                for specs in [&[][..], &desired[..]] {
                    let r = rows(specs, &candidates);
                    let row = r
                        .iter()
                        .find(|row| row.slug.as_deref() == Some("owner/plugin"))
                        .unwrap();
                    assert_eq!(row.plugin_detail().is_some(), unique, "{id}, {specs:?}");
                }
            }
        }
    }

    #[test]
    fn bundle_ref_competition_is_order_independent_and_exact_scope_only() {
        let roots = [github("owner", "plugin", SHA, true)];
        let ambiguous = "Requested ref · Ambiguous request (bundle list)".to_owned();
        let resolved = format!("Resolved revision · {SHA} (installed registry)");
        for second in ["git@github.com:OWNER/PLUGIN.git@v2", "OWNER/PLUGIN"] {
            for specs in [["owner/plugin@v1", second], [second, "owner/plugin@v1"]] {
                let desired = specs.map(Spec::parse);
                let r = rows(&desired, &roots);
                assert_eq!(r.len(), 2);
                for row in &r {
                    assert!(row.plugin_detail().is_none());
                    let facts = row.trust.lines();
                    assert!(facts.contains(&ambiguous));
                    assert!(facts.contains(&resolved));
                }
            }
        }

        for specs in [
            ["owner/plugin@v1", "https://github.com/OWNER/PLUGIN.git@v1"],
            ["owner/plugin@v1", "owner/plugin@v1"],
            ["owner/plugin", "git@github.com:OWNER/PLUGIN.git"],
        ] {
            let r = rows(&specs.map(Spec::parse), &roots);
            assert!(r[0].plugin_detail().is_some(), "{specs:?}");
            assert!(r.iter().all(|row| row.trust.bundle_problem().is_none()));
        }

        let mut child = github("owner", "plugin/Tools", SHA, true);
        child.plugin_id = "upper-tools".into();
        let desired = ["owner/plugin/Tools@v1", "OWNER/PLUGIN/tools@v2"].map(Spec::parse);
        let r = rows(&desired, &[child]);
        assert!(r[0].plugin_detail().is_some());
        assert!(r[1].plugin_detail().is_none());
        assert!(r.iter().all(|row| row.trust.bundle_problem().is_none()));
    }

    #[test]
    fn observed_transport_whitespace_cannot_fabricate_a_competing_request() {
        let installed = [github("owner", "plugin", SHA, true)];
        let wanted = "owner/plugin@v1";
        let normalized = "git@github.com:owner/plugin.git@v2";
        let malformed = "git @github.com:owner/plugin.git@v2";
        for lines in [[malformed, wanted], [wanted, malformed]] {
            let desired = lines.map(str::to_string);
            let rows = rows_from_bundle(Some(&desired), &installed, &[], None);
            assert_eq!(rows.len(), 2);
            for (line, row) in lines.into_iter().zip(&rows) {
                if line == wanted {
                    assert!(row.plugin_detail().is_some());
                    assert_eq!(row.trust.bundle_problem(), None);
                    assert!(row
                        .trust
                        .lines()
                        .contains(&"Requested ref · v1 (bundle list)".into()));
                } else {
                    assert_eq!(row.label, normalized);
                    assert_eq!(row.status, Status::Missing);
                    assert!(row.plugin_detail().is_none());
                    assert!(row
                        .trust
                        .lines()
                        .contains(&"Requested ref · Unknown".into()));
                }
            }
        }
        let genuine = [wanted.into(), normalized.into()];
        let rows = rows_from_bundle(Some(&genuine), &installed, &[], None);
        assert!(rows.iter().all(|row| row.plugin_detail().is_none()));
        assert!(rows[0]
            .trust
            .lines()
            .contains(&"Requested ref · Ambiguous request (bundle list)".into()));
    }

    #[test]
    fn retained_intent_requires_the_originating_row_and_exact_typed_target() {
        let mut plugin = github("owner", "plugin", SHA, true);
        plugin.actions.push(("entry".into(), "Action".into()));
        plugin
            .panes
            .push(("entry".into(), "Pane".into(), String::new()));
        let installed = [plugin];
        let listed = [Spec::parse("owner/plugin@v1")];
        let original = rows(&listed, &installed);
        let id = original[0].plugin_detail().unwrap().plugin_id.clone();
        let mut log = LogView::from_result(id.clone(), Ok(String::new()));
        log.row_key = Some(original[0].key.clone());
        let bind = PendingBind {
            row_key: original[0].key.clone(),
            plugin_id: id.clone(),
            target: crate::BindTarget::Action("entry".into()),
            key: "prefix+shift+k".into(),
        };
        assert!(bind.matches(&original[0]));
        assert_eq!(log.originating_row(&original), Some(0));

        let direct = rows(&[], &installed);
        assert_eq!(direct[0].plugin_detail().unwrap().plugin_id, id);
        assert!(!bind.matches(&direct[0]));
        assert_eq!(log.originating_row(&direct), None);

        let duplicated = rows(&[listed[0].clone(), listed[0].clone()], &installed);
        assert!(duplicated.iter().all(|row| row.plugin_detail().is_some()));
        assert_eq!(log.originating_row(&duplicated), None);

        let mut pane_only = installed.clone();
        pane_only[0].actions.clear();
        let pane_only = rows(&listed, &pane_only);
        assert_eq!(log.originating_row(&pane_only), Some(0));
        assert!(!bind.matches(&pane_only[0]));
    }

    #[test]
    fn malformed_bundle_ref_blocks_only_its_own_bundle_payload() {
        let installed = [github("owner", "plugin", SHA, true)];
        for malformed in ["owner/plugin@v1@{1}", "OWNER/PLUGIN@"] {
            for specs in [
                [malformed, "owner/plugin@stable@rc"],
                ["owner/plugin@stable@rc", malformed],
            ] {
                let r = rows(&specs.map(Spec::parse), &installed);
                assert_eq!(r.len(), 2);
                for (row, spec) in r.iter().zip(specs) {
                    assert_eq!(row.plugin_detail().is_none(), spec == malformed);
                    assert_eq!(row.trust.bundle_problem().is_some(), spec == malformed);
                }
            }
        }
    }

    #[test]
    fn rejected_bundle_refs_close_only_exact_direct_fallbacks() {
        let mut installed = [
            github("alias", "root", SHA, true),
            github("owner", "plugin/Tools", SHA, true),
            github("owner", "plugin/tools", SHA, true),
            github("other", "unrelated", SHA, true),
            local("local-plugin"),
        ];
        installed[1].plugin_id = "upper-tools".into();
        installed[2].plugin_id = "lower-tools".into();
        for (specs, blocked) in [
            (vec!["OWNER/PLUGIN/Tools@"], "owner/plugin/Tools"),
            (
                vec![
                    "git@github.com:ALIAS/ROOT.git@v1",
                    "ssh://git@github.com/alias/root@v2",
                ],
                "alias/root",
            ),
        ] {
            let desired: Vec<_> = specs.iter().map(|spec| Spec::parse(spec)).collect();
            let r = rows(&desired, &installed);
            assert_eq!(r.len(), specs.len() + installed.len());
            for row in &r[..specs.len()] {
                assert_eq!(row.status, Status::Missing);
                assert!(row.plugin_detail().is_none());
            }
            for row in &r[specs.len()..] {
                let reject = row.label == blocked;
                assert_eq!(row.plugin_detail().is_none(), reject, "{}", row.label);
                assert_eq!(row.trust.bundle_problem().is_some(), reject);
                assert_eq!(
                    row.status,
                    if row.label == "local-plugin" {
                        Status::ExtraLocal
                    } else {
                        Status::Extra
                    }
                );
                if reject {
                    assert!(row
                        .trust
                        .lines()
                        .contains(&format!("Repository · {blocked} (installed registry)")));
                }
            }
        }
        let identical = [
            "git@github.com:ALIAS/ROOT.git@v1",
            "ssh://git@github.com/alias/root@v1",
        ]
        .map(Spec::parse);
        let r = rows(&identical, &installed);
        assert_eq!(r[2].label, "alias/root");
        assert!(r[2].plugin_detail().is_some());
    }

    /// A local link must never be shown as prunable: `--prune` protects it, and a UI that
    /// suggests otherwise invites the user to try to remove the tool running the pane.
    #[test]
    fn extras_distinguish_local_links_from_prunable_plugins() {
        let desired = vec![Spec::parse("o/wanted")];
        let installed = vec![
            github("o", "wanted", SHA, true),
            github("someone", "unwanted", SHA, true),
            local("someone.local-plugin"),
        ];

        let r = rows(&desired, &installed);
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].status, Status::Ok);
        assert_eq!(r[1].status, Status::Extra);
        assert_eq!(r[1].label, "someone/unwanted");
        assert_eq!(r[2].status, Status::ExtraLocal);
    }

    #[test]
    fn a_disabled_plugin_is_not_reported_as_ok() {
        let desired = vec![Spec::parse("o/repo")];
        let installed = vec![github("o", "repo", SHA, false)];
        let row = &rows(&desired, &installed)[0];
        assert_eq!(row.status, Status::Disabled);
        assert_eq!(row.enabled, Some(false));
        assert_eq!(
            row.trailing_text(),
            "installed but disabled — herdr will not run it"
        );
    }

    #[test]
    fn a_disabled_extra_still_explains_why_it_is_not_running() {
        let installed = vec![github("o", "extra", SHA, false)];
        let row = &rows(&[], &installed)[0];
        assert_eq!(row.status, Status::Extra);
        assert_eq!(row.enabled, Some(false));
        assert!(row
            .trailing_text()
            .contains("installed but disabled — herdr will not run it"));
    }

    #[test]
    fn an_old_herdr_is_reported_without_erasing_the_row_state() {
        let desired = vec![Spec::parse("o/repo")];
        let mut p = github("o", "repo", SHA, true);
        p.min_herdr_version = Some(version("0.8.0"));

        let r = rows_with_herdr_version(&desired, &[p], &[], Some(version("0.7.4")));
        assert_eq!(r[0].status, Status::Ok);
        assert_eq!(r[0].marker(), "⚠");
        assert_eq!(r[0].color(Theme::default()).to_string(), "\x1b[33m");
        assert_eq!(r[0].trailing_text(), "needs herdr 0.8.0, running 0.7.4");
    }

    #[test]
    fn a_satisfied_or_unparseable_herdr_version_is_silent() {
        let desired = vec![Spec::parse("o/repo")];
        for running in [Some(version("0.8.0")), Some(version("0.9.0")), None] {
            let mut p = github("o", "repo", SHA, true);
            p.min_herdr_version = Some(version("0.8.0"));
            let r = rows_with_herdr_version(&desired, &[p], &[], running);
            assert!(r[0].herdr_warning.is_none());
            assert_eq!(r[0].marker(), "✔");
        }
    }

    #[test]
    fn an_unlisted_plugin_keeps_its_list_note_with_a_version_warning() {
        let mut p = github("someone", "extra", SHA, true);
        p.min_herdr_version = Some(version("0.8.0"));
        let r = rows_with_herdr_version(&[], &[p], &[], Some(version("0.7.4")));

        assert_eq!(r[0].status, Status::Extra);
        assert!(r[0].trailing_text().contains("needs herdr 0.8.0"));
        assert!(r[0].trailing_text().contains("not in your list"));
    }

    #[test]
    fn tag_pins_are_shown_as_unverifiable() {
        let desired = vec![Spec::parse("o/repo@v1.2.0")];
        let installed = vec![github("o", "repo", SHA, true)];
        assert_eq!(rows(&desired, &installed)[0].status, Status::Unverifiable);
    }

    #[test]
    fn labels_are_truncated_by_char_not_byte() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdefghij", 5), "abcd…");
        // Japanese on purpose: each glyph is 3 bytes AND 2 display columns. The byte width
        // catches a byte-indexed slice (`&s[..max]`), which panics mid-character; the display
        // width is the case the doc comment above warns about, where the trailing columns of
        // such a row drift right.
        assert_eq!(truncate("ありがとうございます", 4), "ありが…");
    }

    /// The two states that sit adjacent in the list and mean opposite things must each say
    /// whether the plugin is installed — reading one as the other is the mistake to prevent.
    #[test]
    fn missing_and_extra_notes_both_state_installed_status() {
        let missing = Status::Missing.note();
        let extra = Status::Extra.note();
        assert!(missing.contains("not installed"), "{}", missing);
        assert!(extra.starts_with("installed,"), "{}", extra);
        assert!(missing.contains("in your list"), "{}", missing);
        assert!(extra.contains("not in your list"), "{}", extra);
    }

    #[test]
    fn no_note_uses_the_word_bundle() {
        for s in [
            Status::Missing,
            Status::Drifted { have: SHA.into() },
            Status::Unverifiable,
            Status::Disabled,
            Status::Extra,
            Status::ExtraLocal,
        ] {
            assert!(
                !s.note().to_lowercase().contains("bundle"),
                "jargon leaked into the UI: {}",
                s.note()
            );
        }
    }

    /// `a` needs an owner/repo to write into the list. A local link has none, so the row must
    /// carry no slug — otherwise the pane would offer to adopt something it cannot express.
    #[test]
    fn a_local_link_row_carries_no_slug_to_adopt() {
        let installed = vec![
            local("someone.local-plugin"),
            github("someone", "unlisted", SHA, true),
        ];
        let r = rows(&[], &installed);

        let link = r.iter().find(|x| x.status == Status::ExtraLocal).unwrap();
        assert_eq!(link.slug, None, "a local link cannot be adopted");
        assert_eq!(link.listed_as, None);

        let extra = r.iter().find(|x| x.status == Status::Extra).unwrap();
        assert_eq!(extra.slug.as_deref(), Some("someone/unlisted"));
        assert_eq!(
            extra.listed_as, None,
            "an extra is by definition not listed"
        );
    }

    /// `d` rewrites plugins.list by exact line, so a pinned row must report the line as
    /// written — dropping `owner/repo` when the file says `owner/repo@sha` would silently
    /// fail to remove anything.
    #[test]
    fn a_listed_row_reports_its_exact_line_including_any_pin() {
        let desired = vec![
            Spec::parse("o/plain"),
            Spec::parse(&format!("o/pinned@{}", SHA)),
        ];
        let installed = vec![
            github("o", "plain", SHA, true),
            github("o", "pinned", SHA, true),
        ];
        let r = rows(&desired, &installed);

        assert_eq!(r[0].listed_as.as_deref(), Some("o/plain"));
        assert_eq!(
            r[1].listed_as.as_deref(),
            Some(format!("o/pinned@{}", SHA).as_str())
        );
        // `a` uses the repo alone, without the pin.
        assert_eq!(r[1].slug.as_deref(), Some("o/pinned"));
    }

    /// Regression: installed normally (not as a local link), herdr-lazy is an ordinary github
    /// plugin that is absent from the user's list — precisely what prune removes. It must be
    /// recognised as itself, or `X` deletes the running tool's own directory.
    #[test]
    fn herdr_lazy_is_never_shown_as_prunable() {
        let mut me = github("natori-hrj", "herdr-lazy", SHA, true);
        me.plugin_id = "herdr-lazy".to_string();
        let r = rows(&[], &[me]);
        assert_eq!(r[0].status, Status::SelfEntry);
        assert_ne!(r[0].status, Status::Extra);

        // Also while developing, where it is a local link — same protection, clearer reason.
        let dev = local("herdr-lazy");
        assert_eq!(rows(&[], &[dev])[0].status, Status::SelfEntry);
    }

    /// Regression: destructive keys must be unreachable via a modifier chord.
    ///
    /// The event loop matched `KeyCode::Char('d')` without inspecting modifiers, so Ctrl+D —
    /// which a pty sends at end of input, and which users press to mean "end"/"quit" — ran
    /// "drop from list" on whatever the cursor was on. Two entries were silently deleted from
    /// a real list before this was noticed.
    /// lazy.nvim users arrive with `i`/`u`/`x`/`r` in their fingers, and `S` too. The first
    /// four must act; `S` must explain itself rather than doing nothing or, worse, doing
    /// something destructive under a gentle name.
    #[test]
    fn the_keymap_follows_lazy_nvim_where_it_can() {
        let plain = |c| classify(&KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        for c in ['i', 'u', 'x', 'r', 'a', 'd', '/', '?'] {
            assert_eq!(plain(c), Action::Command(c), "{} should be a command", c);
        }
        for c in ['I', 'U', 'X', 'R', 'E', 'D', 'L'] {
            assert_eq!(
                classify(&KeyEvent::new(KeyCode::Char(c), KeyModifiers::SHIFT)),
                Action::Command(c),
                "{} should be a command",
                c
            );
        }
        // `s` no longer does anything: it used to install, and silently re-binding a key that
        // people may have learned is worse than leaving it inert.
        assert_eq!(plain('s'), Action::Command('s'));
    }

    #[test]
    fn log_output_is_sanitized_and_wrapped() {
        let view = LogView::from_result(
            "example".to_string(),
            Ok("\x1b[31mabcdef\x1b[0m\nnext\tline".to_string()),
        );

        assert_eq!(
            view.display_lines(4),
            ["abcd", "ef", "next", "    ", "line"]
        );
    }

    #[test]
    fn log_rendering_wraps_graphemes_and_preserves_log_sanitization() {
        let app = App {
            log_view: Some(LogView::from_result(
                "example".into(),
                Ok("x\x1b[31m👩‍💻\x1b[0me\u{301}界\n\n🇯🇵".into()),
            )),
            ..Default::default()
        };
        let mut out = Vec::new();
        app.draw_logs(&mut out, 5, 20).unwrap();
        let frame = String::from_utf8(out).unwrap();
        assert!(
            frame.contains(" x👩‍💻\r\n e\u{301}界\r\n \r\n 🇯🇵\r\n"),
            "{frame:?}"
        );
        assert!(!frame.contains("\x1b[31m"));
    }

    #[test]
    fn log_rendering_fits_contextual_widths_on_one_cell_lines() {
        let app = App {
            log_view: Some(LogView::from_result("example".into(), Ok("xلاⵏ⵿ⴾy".into()))),
            ..Default::default()
        };
        let mut out = Vec::new();
        app.draw_logs(&mut out, 3, 20).unwrap();
        let frame = String::from_utf8(out).unwrap();
        assert!(frame.contains(" x\r\n لا\r\n ⵏ⵿ⴾ\r\n y\r\n"), "{frame:?}");
    }

    #[test]
    fn help_context_wraps_graphemes_within_its_columns() {
        let mut out = Vec::new();
        draw_help(&mut out, 9, 80, 0, " e\u{301}👩‍💻界 WXYZ \u{301}X").unwrap();
        let frame = String::from_utf8(out).unwrap();
        assert!(frame.contains("He\u{301}👩‍💻"), "{frame:?}");
        assert!(frame.contains("H界"), "{frame:?}");
        assert!(frame.contains("H \u{301}X"), "{frame:?}");
    }

    #[test]
    fn log_view_handles_empty_and_failed_results() {
        let empty = LogView::from_result("empty".to_string(), Ok("\n  \n".to_string()));
        assert!(empty.output.is_none(), "whitespace-only output is empty");
        assert!(empty.error.is_none());
        assert!(empty.display_lines(80).is_empty());

        let native_empty = LogView::from_result(
            "empty".to_string(),
            Ok("{\"result\":{\"logs\":[]}}".to_string()),
        );
        assert!(
            native_empty.output.is_none(),
            "an empty native log array is an empty view"
        );

        let failed = LogView::from_result(
            "broken".to_string(),
            Err("\x1b[31mserver unavailable\x1b[0m".to_string()),
        );
        assert!(failed.output.is_none());
        assert_eq!(failed.display_lines(80), ["server unavailable"]);
    }

    #[test]
    fn log_output_is_bounded_for_huge_records_and_many_lines() {
        let huge =
            LogView::from_result("huge".to_string(), Ok("x".repeat(MAX_LOG_OUTPUT_BYTES + 1)));
        let stored = huge
            .output
            .as_deref()
            .expect("huge output is retained in bounded form");
        assert!(stored.len() <= MAX_LOG_OUTPUT_BYTES + 1 + LOG_TRUNCATION_MARKER.len());
        assert!(stored.ends_with(LOG_TRUNCATION_MARKER));

        let many_lines = (0..MAX_LOG_DISPLAY_LINES + 1)
            .map(|_| "one line")
            .collect::<Vec<_>>()
            .join("\n");
        let many = LogView::from_result("many".to_string(), Ok(many_lines));
        let lines = many.display_lines(80);
        assert_eq!(lines.len(), MAX_LOG_DISPLAY_LINES);
        assert_eq!(
            lines.last().map(String::as_str),
            Some(LOG_TRUNCATION_MARKER)
        );
    }

    #[test]
    fn log_view_keeps_raw_plugin_id_for_reload_and_sanitizes_title() {
        let raw_id = "\x1b[31mexample\x1b[0m".to_string();
        let view = LogView::from_result(raw_id.clone(), Ok("log".to_string()));
        assert_eq!(view.plugin_id, raw_id);

        let app = App {
            log_view: Some(view),
            ..Default::default()
        };
        let mut buf = Vec::new();
        app.draw_logs(&mut buf, 80, 24).unwrap();
        let rendered = String::from_utf8(buf).unwrap();
        assert!(rendered.contains("example"));
        assert!(!rendered.contains(&raw_id));
    }

    #[test]
    fn log_view_scroll_is_bounded_and_resets_on_reload() {
        let output = (0..10)
            .map(|n| format!("log-{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut view = LogView::from_result("example".to_string(), Ok(output));

        view.scroll_by(100, 3, 80);
        assert_eq!(view.scroll, 7, "scroll cannot pass the last visible page");
        view.scroll_by(-100, 3, 80);
        assert_eq!(view.scroll, 0, "scroll cannot pass the first line");
        view.scroll_to(true, 3, 80);
        assert_eq!(view.scroll, 7);

        view.set_result(Ok("fresh".to_string()));
        assert_eq!(view.scroll, 0, "reloading starts at the newest response");
        assert_eq!(view.display_lines(80), ["fresh"]);
    }

    #[test]
    fn log_overlay_draws_native_output_and_empty_state() {
        let app = App {
            log_view: Some(LogView::from_result(
                "example".to_string(),
                Ok("{\"result\":{\"logs\":[{\"status\":\"failed\"}]}}".to_string()),
            )),
            ..Default::default()
        };
        let mut buf = Vec::new();
        app.draw_logs(&mut buf, 80, 24).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("example"));
        assert!(out.contains("{\"result\":{\"logs\":[{\"status\":\"failed\"}]}}"));
        assert!(out.contains("[r]"));

        let empty = App {
            log_view: Some(LogView::from_result(
                "empty".to_string(),
                Ok("{\"result\":{\"logs\":[]}}".to_string()),
            )),
            ..Default::default()
        };
        let mut buf = Vec::new();
        empty.draw_logs(&mut buf, 80, 24).unwrap();
        assert!(String::from_utf8(buf)
            .unwrap()
            .contains("no command logs recorded yet"));
    }

    #[test]
    fn logs_cannot_open_for_a_missing_plugin() {
        let mut app = App {
            rows: rows(&[Spec::parse("owner/missing")], &[]),
            ..Default::default()
        };

        app.open_logs();
        assert!(app.log_view.is_none());
        assert_eq!(
            app.flash.as_deref(),
            Some("logs are only available for an installed plugin")
        );
    }

    #[test]
    fn modified_keys_are_not_treated_as_commands() {
        let plain = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let alt = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT);

        for c in ['d', 'a', 'x', 's', 'u'] {
            assert_eq!(
                classify(&plain(c)),
                Action::Command(c),
                "plain {} should act",
                c
            );
            assert_eq!(
                classify(&ctrl(c)),
                Action::Ignore,
                "ctrl+{} must not act",
                c
            );
            assert_eq!(classify(&alt(c)), Action::Ignore, "alt+{} must not act", c);
        }
        // Ctrl+C remains the one honoured chord.
        assert_eq!(classify(&ctrl('c')), Action::Quit);
        assert_eq!(classify(&plain('q')), Action::Command('q'));
    }

    /// Uppercase must reach the dispatcher as its own command, not be folded into the
    /// lowercase one — `S` means "the whole list" and `s` means "this row".
    #[test]
    fn shifted_letters_are_distinct_commands() {
        let shifted = KeyEvent::new(KeyCode::Char('S'), KeyModifiers::SHIFT);
        assert_eq!(classify(&shifted), Action::Command('S'));
        let plain = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE);
        assert_eq!(classify(&plain), Action::Command('s'));
    }

    #[test]
    fn lifecycle_batch_requires_every_original_installation() {
        let inventory = |second_repo: &str, timestamp: u64| {
            crate::parse_plugin_list(&format!(
                r#"{{"result":{{"plugins":[
                    {{"plugin_id":"a","source":{{"kind":"github","owner":"org","repo":"alpha",
                        "resolved_commit":"{SHA}","installed_unix_ms":1}}}},
                    {{"plugin_id":"b","source":{{"kind":"github","owner":"org","repo":"{second_repo}",
                        "resolved_commit":"{SHA}","installed_unix_ms":{timestamp}}}}}
                ]}}}}"#
            )).unwrap()
        };
        let original = inventory("beta", 2);
        let app = App {
            rows: rows(&[Spec::parse("org/alpha")], &original),
            bundle: Some(crate::ObservedBundle {
                path: "plugins.list".into(),
                from_legacy: false,
                contents: Some(vec!["org/alpha".into()]),
            }),
            ..App::default()
        };
        let batch = &[0, 1];
        assert!(app.inventory_confirms(batch, None, &original));
        for changed in [inventory("other", 2), inventory("beta", 3)] {
            assert!(app.inventory_confirms(&[0], None, &changed));
            assert!(!app.inventory_confirms(batch, None, &changed));
        }
        assert!(!app.inventory_confirms(batch, None, &original[..1]));
        let mut reordered = original;
        reordered.reverse();
        assert!(app.inventory_confirms(batch, None, &reordered));
    }

    /// `x` uninstalls by herdr's plugin id, so every row that is actually installed must
    /// carry it — including listed rows, which are the ones a user is most likely to remove.
    #[test]
    fn installed_rows_carry_the_id_needed_to_uninstall() {
        let desired = vec![Spec::parse("o/listed"), Spec::parse("o/absent")];
        let installed = vec![
            github("o", "listed", SHA, true),
            local("someone.local-plugin"),
        ];
        let r = rows(&desired, &installed);

        assert_eq!(r[0].installed, Some(("listed".into(), "github".into())));
        assert_eq!(
            r[1].installed, None,
            "a missing entry cannot be uninstalled"
        );
        let link = r.iter().find(|x| x.status == Status::ExtraLocal).unwrap();
        assert_eq!(
            link.installed,
            Some(("someone.local-plugin".into(), "local".into()))
        );
    }

    /// Clicking maps screen lines to rows; being off by one means clicking a row acts on its
    /// neighbour, which for an "act on second click" gesture is exactly the wrong failure.
    #[test]
    fn clicks_land_on_the_row_that_was_clicked() {
        let desired: Vec<Spec> = (0..5)
            .map(|i| Spec::parse(&format!("owner/p{}", i)))
            .collect();
        let mut app = App {
            rows: rows(&desired, &[]),
            ..Default::default()
        };
        let height = 20; // 5 chrome lines -> 15 visible, more than our 5 rows

        // The first list line sits directly under the header.
        assert_eq!(app.row_at(LIST_TOP as u16, height), Some(0));
        assert_eq!(app.row_at(LIST_TOP as u16 + 3, height), Some(3));
        // Header and beyond-the-last-row are not rows.
        assert_eq!(app.row_at(0, height), None);
        assert_eq!(app.row_at(1, height), None);
        assert_eq!(app.row_at(LIST_TOP as u16 + 5, height), None);

        // Once scrolled, the top line is the first visible row, not row 0.
        app.cursor = 4;
        let (visible, start) = app.list_window(4); // tiny pane: 1 visible row
        assert_eq!(visible, 1);
        assert_eq!(start, 4);
        assert_eq!(app.row_at(0, 4), Some(4));
    }

    /// A single click must never install or remove anything — it only moves the cursor. The
    /// act-on-second-click rule is what makes an accidental click harmless.
    #[test]
    fn a_click_action_is_only_offered_where_it_is_safe() {
        // These are the two states where a click does something, and both are additive.
        for s in [Status::Missing, Status::Extra] {
            assert!(
                matches!(s, Status::Missing | Status::Extra),
                "click acts on missing (install) and extra (adopt) only"
            );
        }
        // Uninstalling is never reachable by mouse: no status maps a click to `x`.
        for s in [
            Status::Ok,
            Status::ExtraLocal,
            Status::SelfEntry,
            Status::Disabled,
        ] {
            assert!(
                !matches!(s, Status::Missing | Status::Extra),
                "{:?} must not have a click action",
                s
            );
        }
    }

    /// A checkbox toggles in place: press once to tick, press again to untick, cursor
    /// unmoved. An earlier version advanced the cursor after ticking, which meant pressing
    /// twice ticked two rows and there was no way to change your mind without navigating
    /// back — the one thing a checkbox is supposed to make easy.
    #[test]
    fn ticking_toggles_in_place() {
        let desired: Vec<Spec> = (0..4)
            .map(|i| Spec::parse(&format!("owner/p{}", i)))
            .collect();
        let mut app = App {
            rows: rows(&desired, &[]),
            ..Default::default()
        };

        app.cursor = 1;
        app.toggle_pick();
        assert!(app.rows[1].picked, "first press ticks");
        assert_eq!(app.cursor, 1, "cursor must not move");

        app.toggle_pick();
        assert!(!app.rows[1].picked, "second press unticks");
        assert_eq!(app.cursor, 1);
        assert!(!app.any_picked());
    }

    /// Bulk actions follow the ticks; with none, they fall back to the cursor row, so someone
    /// who never touches a checkbox sees no change in behaviour.
    #[test]
    fn bulk_actions_target_ticks_or_the_cursor() {
        let desired: Vec<Spec> = (0..4)
            .map(|i| Spec::parse(&format!("owner/p{}", i)))
            .collect();
        let mut app = App {
            rows: rows(&desired, &[]),
            ..Default::default()
        };

        app.cursor = 2;
        assert_eq!(app.targets(), vec![2], "no ticks: the cursor row");

        app.cursor = 0;
        app.toggle_pick();
        app.cursor = 2;
        app.toggle_pick();
        assert_eq!(app.targets(), vec![0, 2], "ticks win over the cursor");

        app.clear_picks();
        assert_eq!(app.targets(), vec![app.cursor]);
    }

    /// The bug this pins down: `b` only ever offered actions, and four of the seven plugins
    /// in the default set expose a pane and no actions at all. Pressing `b` on those said
    /// "no actions to bind" — so for most of what a new user has installed, the feature did
    /// nothing.
    #[test]
    fn panes_are_bindable_not_just_actions() {
        let pane_only = PluginDetail {
            plugin_id: "triage".into(),
            panes: vec![("list".into(), "Triage".into(), "split".into())],
            ..Default::default()
        };
        let items = App::bindable(&pane_only);
        assert_eq!(items.len(), 1, "a pane-only plugin must still be bindable");
        assert_eq!(items[0].0, crate::BindTarget::Pane("list".into()));
        assert_eq!(items[0].1, "Triage");

        let neither = PluginDetail {
            plugin_id: "x".into(),
            ..Default::default()
        };
        assert!(App::bindable(&neither).is_empty());
    }

    /// Actions come first, then panes, and the order must match what is drawn — the cursor
    /// indexes into this list, so a mismatch binds the wrong thing.
    #[test]
    fn bindable_lists_actions_before_panes() {
        let both = PluginDetail {
            plugin_id: "p".into(),
            actions: vec![("run".into(), "Run it".into())],
            panes: vec![("side".into(), "Sidebar".into(), "split".into())],
            ..Default::default()
        };
        let items = App::bindable(&both);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].0, crate::BindTarget::Action("run".into()));
        assert_eq!(items[1].0, crate::BindTarget::Pane("side".into()));
    }

    /// A missing title falls back to the id, so a row is never blank.
    #[test]
    fn an_untitled_entry_shows_its_id() {
        let d = PluginDetail {
            plugin_id: "p".into(),
            actions: vec![("bare".into(), String::new())],
            ..Default::default()
        };
        assert_eq!(App::bindable(&d)[0].1, "bare");
    }

    fn market(name: &str, pushed_at: &str) -> crate::registry::Entry {
        crate::registry::Entry {
            full_name: name.to_string(),
            pushed_at: pushed_at.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn marketplace_text_cannot_write_terminal_controls() {
        assert_eq!(sanitize_log_output("safe\x1b[2Jname"), "safename");
        assert_eq!(
            sanitize_log_output("safe\x1b]8;;https://evil.example\x07name"),
            "safename"
        );
    }

    #[test]
    fn repository_urls_must_match_the_selected_github_repository() {
        let mut entry = market("owner/repo", "");
        entry.url = "https://github.com/owner/repo".to_string();
        assert!(valid_repository_url(&entry));
        entry.url.push_str(".git");
        assert!(valid_repository_url(&entry));

        for url in [
            "http://github.com/owner/repo",
            "https://evil.example/owner/repo",
            "--help",
            "file:///tmp/repo",
        ] {
            entry.url = url.to_string();
            assert!(!valid_repository_url(&entry), "accepted {url}");
        }
    }

    fn installed_at(owner: &str, repo: &str, ms: u64) -> Installed {
        let mut p = github(owner, repo, SHA, true);
        p.installed_unix_ms = Some(ms);
        p
    }

    /// Day 20000 of the epoch, in ms — a fixed point so the test does not drift with the clock.
    const DAY_MS: u64 = 86_400_000;

    #[test]
    fn a_repo_pushed_after_install_is_flagged() {
        let desired = vec![Spec::parse("o/moved"), Spec::parse("o/still")];
        let installed = vec![
            installed_at("o", "moved", 20_000 * DAY_MS),
            installed_at("o", "still", 20_010 * DAY_MS),
        ];
        let market = vec![
            market("o/moved", "2024-10-05T00:00:00Z"), // long after day 20000
            market("o/still", "1970-01-05T00:00:00Z"), // long before
        ];
        let r = rows_with_updates(&desired, &installed, &market);
        assert!(r[0].maybe_stale, "a later push must be reported");
        assert!(!r[1].maybe_stale, "an older push must not be");
    }

    #[test]
    fn a_quiet_repository_is_visible_without_being_called_unhealthy() {
        let desired = vec![Spec::parse("owner/quiet")];
        let installed = vec![installed_at("owner", "quiet", 20_000 * DAY_MS)];
        let market = vec![market("owner/quiet", "1970-01-01T00:00:00Z")];

        let rows = rows_with_updates(&desired, &installed, &market);
        assert!(rows[0]
            .maintenance
            .as_ref()
            .is_some_and(crate::registry::MaintenanceStatus::is_quiet));
        assert!(
            !rows[0].trailing_text().contains("quiet"),
            "maintenance facts belong in the detail view, not the main action list"
        );
        assert_eq!(rows[0].status, Status::Ok);
    }

    #[test]
    fn managed_maintenance_uses_the_desired_root_not_a_weak_hit() {
        let installed = [installed_at("other", "plugin", 0)];
        let desired = [Spec::parse("owner/plugin")];
        assert_eq!(installed[0].matches(&desired[0]), Match::Weak);
        let unrelated = market("other/plugin", "1970-01-01T00:00:00Z");
        let rows = rows_with_updates(&desired, &installed, std::slice::from_ref(&unrelated));
        assert!(rows[0].maintenance.is_none());
        assert!(!rows[0].maybe_stale);

        let market = [unrelated, market("OWNER/PLUGIN", "2024-10-05T00:00:00Z")];
        let rows = rows_with_updates(&desired, &installed, &market);
        assert_eq!(
            rows[0].maintenance,
            Some(crate::registry::maintenance_status(
                &market[1].pushed_at,
                crate::registry::today_days()
            ))
        );
        // The cache supplies repository facts, not facts about the weakly matched install.
        assert!(!rows[0].maybe_stale);

        let invalid = [Spec::parse("../plugin")];
        let rows = rows_with_updates(&invalid, &installed, &market);
        assert!(rows[0].maintenance.is_none());
    }

    #[test]
    fn parsed_child_uses_root_for_cache_but_keeps_scoped_report() {
        for repo in ["REPO", "REPO/Tools"] {
            let installed = crate::parse_plugin_list(&format!(
                r#"{{"result":{{"plugins":[{{"plugin_id":"example.plugin","source":{{
                    "kind":"github","owner":"Owner","repo":"{repo}","subdir":"Tools",
                    "resolved_commit":"{SHA}","installed_unix_ms":1
                }}}}]}}}}"#
            ))
            .unwrap();
            let desired = [Spec::parse("owner/repo/Tools")];
            let market = [market("OWNER/REPO", "2024-10-05T00:00:00Z")];
            for desired in [desired.as_slice(), &[]] {
                let rows = rows_with_updates(desired, &installed, &market);
                assert!(rows[0].maintenance.is_some());
                assert!(rows[0].maybe_stale);
                assert!(rows[0]
                    .trust
                    .lines()
                    .iter()
                    .any(|line| line.starts_with("Repository · owner/repo/Tools (")));
            }
        }
    }

    #[test]
    fn the_main_list_surfaces_only_common_actions() {
        let app = App {
            rows: rows(&[Spec::parse("owner/missing")], &[]),
            ..Default::default()
        };
        let mut buf = Vec::new();
        app.draw_list(&mut buf, 100, 24).unwrap();
        let out = String::from_utf8(buf).unwrap();

        assert!(out.contains("0 installed · 1 to sync · 0 updates"));
        for hint in [
            "[i] Install",
            "[u] Update",
            "[x] Remove",
            "[/] Browse",
            "[?] Help",
            "[l] Detail",
        ] {
            assert!(out.contains(hint), "missing {hint}");
        }
        assert!(!out.contains("[m] machines"));
        assert!(!out.contains("[p] profile"));
    }

    /// A pin says "this commit, deliberately". Reporting it as out of date would train people
    /// to ignore the marker.
    #[test]
    fn a_pinned_entry_is_never_flagged() {
        let sha = "10e93033263549600e75119c5617dac48137d011";
        let desired = vec![Spec::parse(&format!("o/pinned@{}", sha))];
        let installed = vec![installed_at("o", "pinned", 20_000 * DAY_MS)];
        let market = vec![market("o/pinned", "2024-10-05T00:00:00Z")];
        assert!(!rows_with_updates(&desired, &installed, &market)[0].maybe_stale);
    }

    /// With no cached index — a fresh install that has never opened the browser — the column
    /// is simply absent. It must never become a reason to reach for the network.
    #[test]
    fn without_a_cached_index_nothing_is_flagged() {
        let desired = vec![Spec::parse("o/x")];
        let installed = vec![installed_at("o", "x", 0)];
        assert!(!rows_with_updates(&desired, &installed, &[])[0].maybe_stale);
    }

    /// An unlisted plugin can be stale too — it is installed, and `u` would update it.
    #[test]
    fn unlisted_plugins_are_checked_as_well() {
        let installed = vec![installed_at("someone", "extra", 20_000 * DAY_MS)];
        let market = vec![market("someone/extra", "2024-10-05T00:00:00Z")];
        let r = rows_with_updates(&[], &installed, &market);
        assert_eq!(r.len(), 1);
        assert!(r[0].maybe_stale);
    }

    /// The description fills the trailing column only when the row is healthy — a status note
    /// or an update hint always wins, because what to do beats what the plugin is.
    #[test]
    fn a_healthy_row_shows_its_description() {
        let mut p = github("owner", "thing", SHA, true);
        p.description = "does a useful thing".into();
        let r = rows(&[Spec::parse("owner/thing")], &[p]);
        assert_eq!(r[0].status, Status::Ok);
        assert_eq!(r[0].trailing_text(), "does a useful thing");
    }

    #[test]
    fn workspace_context_is_available_as_an_optional_summary() {
        let mut app = App::default();
        app.workspace_context = Some(crate::context::PluginContext {
            workspace_id: Some("w1".to_string()),
            workspace_label: Some("demo".to_string()),
            workspace_cwd: Some("/repo/demo".to_string()),
            ..Default::default()
        });
        app.last_event = Some(crate::context::PluginEvent {
            name: "worktree.opened".to_string(),
            context: app.workspace_context.clone().unwrap(),
        });

        assert_eq!(
            app.context_suffix(),
            " · workspace demo (w1) · cwd /repo/demo · last worktree.opened"
        );
    }

    #[test]
    fn profile_view_shows_a_reviewable_diff_and_safe_actions() {
        let app = App {
            rows: rows(
                &[Spec::parse("owner/global"), Spec::parse("owner/shared")],
                &[],
            ),
            workspace_profile: Some(profile(
                &["owner/profile", "owner/shared"],
                crate::profile::LockStatus::Missing,
            )),
            profile_open: true,
            ..Default::default()
        };
        let mut buf = Vec::new();
        app.draw_profile(&mut buf, 100, 24).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("project-scoped"));
        assert!(out.contains("owner/profile"));
        assert!(out.contains("owner/global"));
        assert!(out.contains("profile sync does not prune"));
        assert!(out.contains("[s]"));
        assert!(out.contains("[m]"));
    }

    #[test]
    fn profile_actions_are_confirmation_first_and_restore_requires_a_lock() {
        let mut app = App {
            workspace_profile: Some(profile(
                &["owner/profile"],
                crate::profile::LockStatus::Missing,
            )),
            ..Default::default()
        };

        app.request_profile_action(ProfileAction::Sync);
        assert_eq!(app.pending_profile, Some(ProfileAction::Sync));

        app.pending_profile = None;
        app.request_profile_action(ProfileAction::Restore);
        assert_eq!(app.pending_profile, None);
        assert_eq!(
            app.flash.as_deref(),
            Some("no profile lockfile yet — sync the profile first")
        );
    }

    #[test]
    fn absent_or_malformed_context_stays_out_of_the_default_list() {
        let empty = App::default();
        assert_eq!(empty.context_suffix(), "");

        let malformed = App {
            context_warning: Some("bad payload".to_string()),
            ..Default::default()
        };
        assert_eq!(
            malformed.context_suffix(),
            " · workspace context unavailable"
        );
    }

    #[test]
    fn focused_agent_recommendations_use_the_curated_extra() {
        let picker = RecommendationsPicker::new("openai-codex", &[]).expect("Codex is known");
        assert_eq!(picker.agent.label(), "Codex");
        assert_eq!(picker.count(), 1);
        assert_eq!(picker.items[0].extra.id, "worktrunk");
        assert_eq!(
            picker.items[0].reason,
            "Keep each Codex task in an isolated git worktree."
        );
        assert!(!picker.items[0].picked);
    }

    #[test]
    fn listed_recommendations_are_marked_but_not_selected() {
        let listed = crate::extras::find("worktrunk")
            .expect("worktrunk is registered")
            .plugins;
        let picker = RecommendationsPicker::new("codex", &listed).expect("Codex is known");
        assert!(picker.items[0].listed);
        assert!(
            !picker.items[0].picked,
            "listed does not mean install-selected"
        );
    }

    #[test]
    fn dismissing_a_recommendation_is_bounded_and_session_local() {
        let mut picker = RecommendationsPicker::new("muse", &[]).expect("Muse is known");
        assert!(!picker.dismiss());
        assert_eq!(picker.count(), 0);
        assert_eq!(picker.cursor, 0);
    }

    #[test]
    fn recommendation_view_explains_the_reason_and_explicit_install_step() {
        let app = App {
            recommendations: RecommendationsPicker::new("codex", &[]),
            ..Default::default()
        };
        let mut buf = Vec::new();
        app.draw_recommendations(&mut buf, 100, 24).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("agent recommendations"));
        assert!(out.contains("Codex"));
        assert!(out.contains("worktrunk"));
        assert!(out.contains("Keep each Codex task"));
        assert!(out.contains("Nothing installs until you use [i]."));
    }

    #[test]
    fn recommendations_require_known_focused_agent_context() {
        let mut app = App::default();
        assert_eq!(app.recommendation_suffix(), "");

        app.workspace_context = Some(crate::context::PluginContext {
            focused_pane_agent: Some("third-party-agent".to_string()),
            ..Default::default()
        });
        assert_eq!(app.recommendation_suffix(), "");

        app.workspace_context = Some(crate::context::PluginContext {
            focused_pane_agent: Some("claude-code".to_string()),
            ..Default::default()
        });
        assert!(app.recommendation_suffix().contains("[n] 1 recommendation"));
        assert!(app.recommendation_suffix().contains("Claude Code"));
    }

    #[test]
    fn a_status_note_wins_over_the_description() {
        // Missing: not installed, so there is no description anyway, and the note must show.
        let r = rows(&[Spec::parse("owner/absent")], &[]);
        assert_eq!(r[0].status, Status::Missing);
        assert!(r[0].trailing_text().contains("not installed"));
    }

    #[test]
    fn the_update_hint_wins_over_the_description() {
        let mut p = github("owner", "thing", SHA, true);
        p.description = "does a thing".into();
        p.installed_unix_ms = Some(20_000 * 86_400_000);
        let market = vec![crate::registry::Entry {
            full_name: "owner/thing".into(),
            pushed_at: "2024-10-05T00:00:00Z".into(),
            ..Default::default()
        }];
        let r = rows_with_updates(&[Spec::parse("owner/thing")], &[p], &market);
        assert!(r[0].maybe_stale);
        assert!(r[0].trailing_text().contains("press l"));
    }

    #[test]
    fn a_plugin_with_no_description_trails_nothing() {
        let p = github("owner", "bare", SHA, true); // description defaults empty
        let r = rows(&[Spec::parse("owner/bare")], &[p]);
        assert_eq!(r[0].trailing_text(), "");
    }

    /// The picker is built from the real registry, so these exercise the shipped extras. They
    /// assert shape, not membership — an extras/*.list added tomorrow must not fail them.
    #[test]
    fn the_picker_opens_on_an_extra_never_on_a_heading() {
        let p = ExtrasPicker::new(&[]).expect("extras are registered");
        assert!(matches!(p.lines.get(p.cursor), Some(PickerLine::Item(_))));
        assert!(matches!(p.lines.first(), Some(PickerLine::Category(_))));
        assert_eq!(p.count(), crate::extras::all().len());
    }

    /// Headings are drawn but not landed on, and the ends of the menu hold.
    #[test]
    fn the_cursor_steps_over_headings_and_stops_at_the_ends() {
        let mut p = ExtrasPicker::new(&[]).expect("extras are registered");
        let first = p.cursor;
        p.move_cursor(false);
        assert_eq!(p.cursor, first, "up at the top must stay put");
        for _ in 0..p.lines.len() + 2 {
            p.move_cursor(true);
            assert!(matches!(p.lines.get(p.cursor), Some(PickerLine::Item(_))));
        }
        let last = p.cursor;
        p.move_cursor(true);
        assert_eq!(p.cursor, last, "down at the bottom must stay put");
    }

    /// Same rule as the list view: ticks if there are any, otherwise the cursor row.
    #[test]
    fn enter_applies_the_ticks_or_the_cursor() {
        let mut p = ExtrasPicker::new(&[]).expect("extras are registered");
        assert_eq!(p.targets().len(), 1);
        let under_cursor = p.targets()[0].extra.id.clone();
        p.move_cursor(true);
        p.toggle();
        let ticked: Vec<String> = p.targets().iter().map(|it| it.extra.id.clone()).collect();
        assert_eq!(ticked.len(), 1);
        assert_ne!(ticked[0], under_cursor, "the tick wins, not the cursor");
        // Untick and the cursor is back in charge — this one is still under it.
        p.toggle();
        assert_eq!(p.targets()[0].extra.id, ticked[0]);
    }

    /// A click on a category line must do nothing at all — not move the cursor, not tick the
    /// extra that happens to follow it.
    #[test]
    fn clicking_a_heading_neither_moves_nor_ticks() {
        let mut p = ExtrasPicker::new(&[]).expect("extras are registered");
        let heading = p
            .lines
            .iter()
            .position(|l| matches!(l, PickerLine::Category(_)))
            .expect("a heading exists");
        let before = p.cursor;
        assert!(!p.focus(heading));
        assert_eq!(p.cursor, before);
        assert!(p.items().all(|(_, it)| !it.picked));
    }

    /// Drawing it: every extra appears, under its category, with a box to tick. Narrow panes
    /// are checked too, because the description column is sized by subtraction.
    #[test]
    fn the_picker_draws_every_extra_under_its_category() {
        let app = App {
            extras: ExtrasPicker::new(&[]),
            ..Default::default()
        };
        for width in [100, 20] {
            let mut buf = Vec::new();
            app.draw_extras(&mut buf, width, 24).unwrap();
            let out = String::from_utf8(buf).unwrap();
            for e in crate::extras::all() {
                assert!(out.contains(&e.id), "{} missing at width {}", e.id, width);
                assert!(out.contains(&e.category), "category missing at {}", width);
            }
            assert!(out.contains("[ ]"), "no tick box at width {}", width);
        }
    }

    fn adopt_with(entries: &[&str], listed: &[&str], installed: &[&str]) -> AdoptPicker {
        let mut a = AdoptPicker::new();
        let listed: Vec<String> = listed.iter().map(|s| s.to_string()).collect();
        let installed: Vec<String> = installed.iter().map(|s| s.to_string()).collect();
        a.from = "someone/herd".to_string();
        a.rows = entries
            .iter()
            .map(|e| {
                let repo = crate::Spec::parse(e).repo;
                let held = if listed.contains(&repo) {
                    Held::Listed
                } else if installed.contains(&repo) {
                    Held::Installed
                } else {
                    Held::Fresh
                };
                AdoptRow {
                    entry: e.to_string(),
                    held,
                    picked: held != Held::Listed,
                }
            })
            .collect();
        a
    }

    /// Enter straight away should take what you do not have, and nothing you already do —
    /// which is what the ticks say before anyone touches them.
    #[test]
    fn what_you_already_have_starts_unticked() {
        let a = adopt_with(
            &["a/have", "b/installed", "c/new"],
            &["a/have"],
            &["b/installed"],
        );
        assert_eq!(
            a.taken(),
            vec!["b/installed".to_string(), "c/new".to_string()]
        );
        assert_eq!(a.rows[0].held, Held::Listed);
        assert_eq!(a.rows[1].held, Held::Installed);
        assert_eq!(a.rows[2].held, Held::Fresh);
    }

    /// Partial adoption is the whole point: three of someone's five.
    #[test]
    fn ticking_decides_what_is_taken() {
        let mut a = adopt_with(&["a/one", "b/two", "c/three"], &[], &[]);
        assert_eq!(a.taken().len(), 3);
        a.cursor = 1;
        a.toggle();
        assert_eq!(a.taken(), vec!["a/one".to_string(), "c/three".to_string()]);
    }

    /// A pin is part of the entry and has to survive being taken, or adopting a list silently
    /// unpins it.
    #[test]
    fn a_pinned_entry_is_taken_with_its_pin() {
        let a = adopt_with(&["a/one@v1.2.0"], &[], &[]);
        assert_eq!(a.taken(), vec!["a/one@v1.2.0".to_string()]);
        assert_eq!(
            a.rows[0].held,
            Held::Fresh,
            "the pin is not part of identity"
        );
    }

    /// The same repo pinned differently is still the same plugin, and must not be offered as
    /// something you do not have.
    #[test]
    fn a_pin_does_not_hide_that_you_already_have_it() {
        let a = adopt_with(&["a/one@v2"], &["a/one"], &[]);
        assert_eq!(a.rows[0].held, Held::Listed);
        assert!(a.taken().is_empty());
    }

    #[test]
    fn the_cursor_stops_at_both_ends() {
        let mut a = adopt_with(&["a/one", "b/two"], &[], &[]);
        a.move_cursor(false);
        assert_eq!(a.cursor, 0);
        a.move_cursor(true);
        a.move_cursor(true);
        assert_eq!(a.cursor, 1);
    }

    /// An extra you already have says so, so "add" on it is not a mystery no-op.
    #[test]
    fn an_extra_whose_plugins_are_all_listed_is_marked() {
        let all = crate::extras::all();
        let first = all.first().expect("extras are registered");
        let p = ExtrasPicker::new(&first.plugins).expect("extras are registered");
        let it = p
            .items()
            .map(|(_, it)| it)
            .find(|it| it.extra.id == first.id)
            .expect("the extra is in the menu");
        assert!(it.listed);
    }

    #[test]
    fn every_status_has_a_marker_and_colour() {
        for s in [
            Status::Ok,
            Status::Missing,
            Status::Drifted { have: SHA.into() },
            Status::Unverifiable,
            Status::Disabled,
            Status::Extra,
            Status::ExtraLocal,
        ] {
            assert!(!s.marker().is_empty());
            assert!(Theme::default()
                .color(s.role())
                .to_string()
                .starts_with("\x1b["));
        }
    }

    fn saved_machine_profile() -> crate::machine::MachineProfile {
        crate::machine::MachineProfile {
            id: "0123456789abcdef0123456789abcdef".to_string(),
            label: "Build machine".to_string(),
            target: "dev@example.com".to_string(),
            session: "default".to_string(),
            enabled: true,
        }
    }

    fn machine_health(
        profile: Option<crate::machine::MachineProfile>,
        connection: crate::machine::MachineConnection,
        plugin_list_available: bool,
        installed: Vec<Installed>,
    ) -> crate::machine::MachineHealth {
        crate::machine::MachineHealth {
            profile,
            connection,
            herdr_version: Some(version("0.9.0")),
            compatible: match connection {
                crate::machine::MachineConnection::Incompatible => Some(false),
                crate::machine::MachineConnection::Disabled
                | crate::machine::MachineConnection::Disconnected => None,
                _ => Some(true),
            },
            installed,
            plugin_list_available,
            action_ids: vec!["sync".to_string(), "update".to_string()],
            last_sync: Some(crate::machine::SyncResult {
                status: "succeeded".to_string(),
                detail: None,
            }),
            error: None,
        }
    }

    fn machine_view_for_test(
        connection: crate::machine::MachineConnection,
        plugin_list_available: bool,
    ) -> MachineView {
        let desired = ["owner/repo".into()];
        let installed = vec![github("owner", "repo", SHA, true)];
        MachineView::new(
            crate::machine::MachineCollection {
                machines: vec![
                    machine_health(
                        None,
                        crate::machine::MachineConnection::Local,
                        true,
                        installed.clone(),
                    ),
                    machine_health(
                        Some(saved_machine_profile()),
                        connection,
                        plugin_list_available,
                        if plugin_list_available {
                            installed
                        } else {
                            Vec::new()
                        },
                    ),
                ],
                notice: None,
            },
            Ok(&desired),
            &[],
        )
    }

    #[test]
    fn machine_health_with_rejected_bundle_uses_only_installed_facts() {
        let error = crate::BundleError::Location("fixture discovery failed");
        let mut view = MachineView::new(
            crate::machine::MachineCollection {
                machines: vec![machine_health(
                    None,
                    crate::machine::MachineConnection::Local,
                    true,
                    vec![github("owner", "repo", SHA, true)],
                )],
                notice: None,
            },
            Err(&error),
            &[],
        );
        let row = &view.entries[0].rows[0];
        assert!(row.plugin_detail().is_none());
        assert_eq!(row.label, "owner/repo");
        view.open_selected();
        let mut app = App {
            machine_view: Some(view),
            ..App::default()
        };
        let mut output = Vec::new();
        app.draw_machines(&mut output, 120, 24).unwrap();
        let frame = String::from_utf8(output).unwrap();
        assert!(frame.contains("Cannot read plugin list"));
        assert!(frame.contains("1 installed · bundle unknown"));
        assert!(frame.contains("owner/repo"));
        app.request_machine_action(MachineAction::Sync);
        assert!(app.pending_machine.is_none());
    }

    #[test]
    fn machine_picker_shows_saved_target_and_connection_state() {
        let mut view =
            machine_view_for_test(crate::machine::MachineConnection::Disconnected, false);
        view.cursor = 1;
        let app = App {
            machine_view: Some(view),
            ..Default::default()
        };
        let mut buf = Vec::new();
        app.draw_machines(&mut buf, 120, 24).unwrap();
        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains("machine health"));
        assert!(output.contains("Build machine"));
        assert!(output.contains("dev@example.com"));
        assert!(output.contains("disconnected"));
        assert!(output.contains("plugin health unavailable"));
    }

    #[test]
    fn disconnected_machine_does_not_create_missing_plugin_rows() {
        let view = machine_view_for_test(crate::machine::MachineConnection::Disconnected, false);
        assert!(
            view.entries[1].rows.is_empty(),
            "a failed read must not be rendered as missing plugins"
        );
    }

    #[test]
    fn machine_confirmation_names_the_exact_target_and_disallows_other_targets() {
        let mut view = machine_view_for_test(crate::machine::MachineConnection::Connected, true);
        view.cursor = 1;
        view.detail_of = Some(1);
        let app = App {
            machine_view: Some(view),
            pending_machine: Some((1, MachineAction::Sync)),
            ..Default::default()
        };
        let mut buf = Vec::new();
        app.draw(&mut buf, 120, 24).unwrap();
        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains("Build machine"));
        assert!(output.contains("dev@example.com"));
        assert!(output.contains("session: default"));
        assert!(output.contains("No other machine will be contacted or changed."));
        assert!(output.contains("[y]"));
    }

    #[test]
    fn disconnected_machine_cannot_queue_an_operation() {
        let mut view =
            machine_view_for_test(crate::machine::MachineConnection::Disconnected, false);
        view.cursor = 1;
        view.detail_of = Some(1);
        let mut app = App {
            machine_view: Some(view),
            ..Default::default()
        };
        app.request_machine_action(MachineAction::Sync);
        assert!(app.pending_machine.is_none());
        assert!(app
            .flash
            .as_deref()
            .is_some_and(|message| message.contains("disconnected")));
    }

    #[test]
    fn unavailable_remote_action_does_not_fall_back_to_a_local_update() {
        let mut view = machine_view_for_test(crate::machine::MachineConnection::Connected, true);
        view.detail_of = Some(1);
        view.entries[1].health.action_ids = vec!["sync".to_string()];
        let mut app = App {
            machine_view: Some(view),
            ..Default::default()
        };

        app.request_machine_action(MachineAction::Update);
        assert!(app.pending_machine.is_none());
        assert!(app
            .flash
            .as_deref()
            .is_some_and(|message| message.contains("update action is unavailable")));
    }

    #[test]
    fn machine_action_notifications_keep_unknown_and_explicit_failure_distinct() {
        let cases = [
            (
                "machine action acknowledgement timed out; action state is unknown: fixture",
                "sync on Build machine (dev@example.com): machine action acknowledgement timed out; action state is unknown: fixture",
                "sync failed on",
            ),
            (
                "machine action failed: fixture exited 42",
                "sync on Build machine (dev@example.com): machine action failed: fixture exited 42",
                "acknowledgement timed out",
            ),
        ];

        for (error, expected, absent) in cases {
            let view = machine_view_for_test(crate::machine::MachineConnection::Connected, true);
            let app = App {
                machine_view: Some(view),
                flash: Some(machine_action_notification(
                    MachineAction::Sync,
                    "Build machine (dev@example.com)",
                    Err(error.to_string()),
                )),
                ..Default::default()
            };
            let mut buffer = Vec::new();

            app.draw_machines(&mut buffer, 180, 24).unwrap();

            let visible = String::from_utf8(buffer).unwrap();
            assert!(
                visible.contains(expected),
                "unexpected notification: {visible}"
            );
            assert!(
                !visible.contains(absent),
                "unexpected notification: {visible}"
            );
        }
    }
}
