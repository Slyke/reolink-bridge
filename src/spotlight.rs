use std::{
    collections::BTreeMap,
    fs::File,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::NamedTempFile;

/// Reolink manual light commands are timed. A held light is renewed by its camera worker.
pub const HOLD_SECONDS: u16 = 180;
pub const RENEW_SECONDS: u64 = 60;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Override {
    Held,
    Timed { until: DateTime<Utc> },
}

#[derive(Default)]
pub struct Overrides {
    path: Option<PathBuf>,
    entries: Mutex<BTreeMap<String, Override>>,
}

impl Overrides {
    pub fn open(directory: Option<&Path>) -> Result<Self> {
        let path = directory.map(|dir| dir.join("spotlight-overrides.json"));
        let mut entries: BTreeMap<String, Override> = BTreeMap::new();
        if let Some(path) = &path {
            match File::open(path) {
                Ok(file) => {
                    entries = serde_json::from_reader(file)
                        .context("invalid saved spotlight overrides")?
                }
                Err(error) if error.kind() == ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
        ensure!(
            entries.keys().all(|uid| crate::config::valid_id(uid)),
            "invalid spotlight camera identity"
        );
        entries
            .retain(|_, mode| !matches!(mode, Override::Timed { until } if *until <= Utc::now()));
        Ok(Self {
            path,
            entries: Mutex::new(entries),
        })
    }

    pub fn is_held(&self, uid: &str) -> bool {
        matches!(self.entries.lock().unwrap().get(uid), Some(Override::Held))
    }

    pub fn annotate(&self, uid: Option<&str>, value: &mut Value) {
        let entries = self.entries.lock().unwrap();
        let mode = uid.and_then(|uid| entries.get(uid));
        value["held"] = json!(matches!(mode, Some(Override::Held)));
        value["temporary_until"] = match mode {
            Some(Override::Timed { until }) if *until > Utc::now() => json!(until),
            _ => Value::Null,
        };
    }

    pub fn set(&self, uid: &str, mode: Option<Override>) -> Result<()> {
        let mut entries = self.entries.lock().unwrap();
        if entries.get(uid) == mode.as_ref() {
            return Ok(());
        }
        let mut next = entries.clone();
        next.retain(|_, value| !matches!(value, Override::Timed { until } if *until <= Utc::now()));
        if let Some(mode) = mode {
            next.insert(uid.to_owned(), mode);
        } else {
            next.remove(uid);
        }
        if let Some(path) = &self.path {
            let directory = path.parent().context("missing spotlight state directory")?;
            let mut temporary = NamedTempFile::new_in(directory)?;
            serde_json::to_writer(&mut temporary, &next)?;
            temporary.flush()?;
            temporary.as_file().sync_all()?;
            temporary.persist(path)?;
            *entries = next;
            File::open(directory)?.sync_all()?;
        } else {
            *entries = next;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn held_and_timed_overrides_survive_restart_by_identity_and_clear_independently() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Overrides::open(Some(dir.path())).unwrap();
        let state = open();
        state.set("CAMERA-A", Some(Override::Held)).unwrap();
        state
            .set(
                "CAMERA-B",
                Some(Override::Timed {
                    until: Utc::now() + chrono::Duration::seconds(45),
                }),
            )
            .unwrap();
        let restored = open();
        assert!(restored.is_held("CAMERA-A"));
        assert!(!restored.is_held("CAMERA-B"));
        let mut view = json!({});
        restored.annotate(Some("CAMERA-B"), &mut view);
        assert!(view["temporary_until"].is_string());
        restored.set("CAMERA-A", None).unwrap();
        assert!(!open().is_held("CAMERA-A"));
        restored
            .set(
                "CAMERA-B",
                Some(Override::Timed {
                    until: Utc::now() - chrono::Duration::seconds(1),
                }),
            )
            .unwrap();
        open().annotate(Some("CAMERA-B"), &mut view);
        assert!(view["temporary_until"].is_null());
    }
}
