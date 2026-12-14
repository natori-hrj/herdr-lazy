//! Continuity of a Manage operation across two Herdr inventory reads.
//! Only the original row can nominate a target. A new read can veto that
//! nomination, never supply a replacement command, repository or plugin ID.

use std::{fmt, path::Path, sync::Arc};

use crate::{json::Value, BindTarget};

/// Keep the original declarations, including command arguments omitted from the UI.
/// Sharing the immutable record avoids copying it into every view of the plugin.
#[derive(Clone)]
pub(crate) struct Record(Arc<Value>);

impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Record(..)")
    }
}

impl Record {
    pub(crate) fn capture(plugin: Value) -> Option<Self> {
        let source = plugin.get("source")?;
        let root = has_absolute_path(&plugin, "plugin_root")?;
        let manifest = has_absolute_path(&plugin, "manifest_path")?;
        let managed = has_absolute_path(source, "managed_path")?;
        match source.str_field("kind")? {
            "local" if root || manifest => {}
            "github" => {
                source.str_field("owner")?;
                source.str_field("repo")?;
                let revision = source.str_field("resolved_commit")?;
                if !matches!(revision.len(), 40 | 64) || !crate::is_commit_ref(revision) {
                    return None;
                }
                let timestamp = match source.get("installed_unix_ms") {
                    None => false,
                    Some(Value::Num(n))
                        if (0.0..=9_007_199_254_740_991.0).contains(n) && n.fract() == 0.0 =>
                    {
                        true
                    }
                    _ => return None,
                };
                if !timestamp && !root && !managed {
                    return None;
                }
            }
            _ => return None,
        }
        Some(Self(Arc::new(plugin)))
    }

    fn declaration(&self, target: &BindTarget) -> Option<&Value> {
        let field = match target {
            BindTarget::Action(_) => "actions",
            BindTarget::Pane(_) => "panes",
        };
        let id = target.id();
        if !crate::valid_dispatch_id(id) {
            return None;
        }
        // Count every declaration before platform filtering. A second declaration
        // with the same ID cannot identify the one Herdr would choose.
        let mut matching = self
            .0
            .get(field)?
            .as_array()?
            .iter()
            .filter(|entry| entry.str_field("id") == Some(id));
        let entry = matching.next()?;
        (matching.next().is_none() && crate::runs_here(entry)).then_some(entry)
    }

    pub(crate) fn has_target(&self, target: &BindTarget) -> bool {
        self.declaration(target).is_some()
    }

    pub(crate) fn confirms(&self, current: &Self, target: Option<&BindTarget>) -> bool {
        [
            "plugin_id",
            "source",
            "plugin_root",
            "manifest_path",
            "version",
            "enabled",
        ]
        .iter()
        .all(|field| self.0.get(field) == current.0.get(field))
            && target.map_or(true, |target| {
                self.declaration(target)
                    .is_some_and(|expected| current.declaration(target) == Some(expected))
            })
    }
}

fn has_absolute_path(record: &Value, key: &str) -> Option<bool> {
    match record.get(key) {
        None => Some(false),
        Some(value) => {
            let path = value.as_str()?;
            (Path::new(path).is_absolute()
                && !path.chars().any(|c| c.is_control() || c == '\u{fffd}'))
            .then_some(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"{"kind":"github","owner":"org","repo":"tool","installed_unix_ms":123,"resolved_commit":"0123456789abcdef0123456789abcdef01234567"}"#;

    fn record(source: &str, declarations: &str) -> Option<Record> {
        Record::capture(
            crate::json::parse(&format!(
                r#"{{"plugin_id":"fixture","source":{source},{declarations}}}"#
            ))
            .unwrap(),
        )
    }

    #[test]
    fn a_repository_or_local_id_alone_does_not_identify_an_installation() {
        for source in [
            r#"{"kind":"local"}"#,
            r#"{"kind":"github","owner":"org","repo":"tool"}"#,
            &SOURCE.replace(r#""installed_unix_ms":123,"#, ""),
            &SOURCE.replace("123,", "123.5,"),
            &SOURCE.replace("0123456789abcdef0123456789abcdef01234567", "0123456"),
        ] {
            assert!(record(source, r#""actions":[]"#).is_none());
        }
        assert!(record(SOURCE, r#""plugin_root":"relative""#).is_none());
    }

    #[test]
    fn a_new_installation_or_revision_invalidates_even_log_reload() {
        let original = record(SOURCE, r#""actions":[]"#).unwrap();
        for changed in [
            SOURCE.replace("123,", "124,"),
            SOURCE.replace("org", "other"),
            SOURCE.replace("abcdef", "fedcba"),
        ] {
            let other = record(&changed, r#""actions":[]"#).unwrap();
            assert!(!original.confirms(&other, None));
        }
    }

    #[test]
    fn only_the_exact_unique_typed_declaration_can_be_reused() {
        let initial = r#""actions":[{"id":"go","command":["one"]}],"panes":[{"id":"go"}]"#;
        let original = record(SOURCE, initial).unwrap();
        let action = BindTarget::Action("go".into());
        let pane = BindTarget::Pane("go".into());
        assert!(original.confirms(&original, Some(&action)));
        for changed in [
            initial.replace("one", "two"),
            initial.replace(r#"{"id":"go","command":["one"]}"#, ""),
            initial.replace(r#""actions":["#, r#""actions":[{"id":"go"},"#),
        ] {
            let other = record(SOURCE, &changed).unwrap();
            assert!(original.confirms(&other, None));
            assert!(original.confirms(&other, Some(&pane)));
            assert!(!original.confirms(&other, Some(&action)));
            assert!(!other.confirms(&original, Some(&action)));
        }
    }
}
