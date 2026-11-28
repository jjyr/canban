//! Device-local UI preferences persisted on pure-remote clients (`<data_dir>/preferences.json`).
//!
//! Desktop clients delegate `utilities.state` and `utilities.configure` to their local `AppServer`
//! (`~/.canban/config/desktop.json`). Pure-remote clients (iOS/Android) have no local `AppServer`,
//! so this store owns their client-scoped preferences locally instead of forwarding mutations to
//! connected remote hosts.
use anyhow::{Context, Result, ensure};
use canban_context::FsDurability;
use canban_types::BoardFilter;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

pub const DEFAULT_TERMINAL_FONT_SIZE: u16 = 13;
pub const MIN_TERMINAL_FONT_SIZE: u16 = 9;
pub const MAX_TERMINAL_FONT_SIZE: u16 = 32;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "SavedPreferences")]
struct Preferences {
    theme: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    board_filters: BTreeMap<String, BTreeMap<String, BoardFilter>>,
    #[serde(skip_serializing_if = "enabled")]
    notification_sound: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal_font_family: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal_font_size: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inbox_cutoff_minutes: Option<u16>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SavedPreferences {
    theme: Option<String>,
    board_filters: Value,
    last_project: Option<String>,
    palette: Option<String>,
    notification_sound: Option<bool>,
    terminal_font_family: Option<String>,
    terminal_font_size: Option<u16>,
    inbox_cutoff_minutes: Option<u16>,
}

fn enabled(value: &bool) -> bool {
    *value
}

fn normalize_font_family(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s.chars().count() <= 80 && !s.chars().any(char::is_control))
}

fn normalize_font_size(value: Option<u16>) -> Option<u16> {
    value
        .filter(|&sz| (MIN_TERMINAL_FONT_SIZE..=MAX_TERMINAL_FONT_SIZE).contains(&sz))
        .filter(|&sz| sz != DEFAULT_TERMINAL_FONT_SIZE)
}

fn normalize_inbox_cutoff_minutes(value: Option<u16>) -> Option<u16> {
    value.filter(|&m| m > 0 && m < 1440)
}

impl From<SavedPreferences> for Preferences {
    fn from(saved: SavedPreferences) -> Self {
        let requested = saved.theme.or(saved.palette).unwrap_or_default();
        Self {
            theme: canban_themes::resolve(&requested).id.into(),
            last_project: saved.last_project,
            board_filters:
                serde_json::from_value::<BTreeMap<String, BTreeMap<String, BoardFilter>>>(
                    saved.board_filters,
                )
                .unwrap_or_default()
                .into_iter()
                .map(|(account, filters)| {
                    (
                        account,
                        filters
                            .into_iter()
                            .filter(|(_, f)| f.valid() && f.active())
                            .collect(),
                    )
                })
                .collect(),
            notification_sound: saved.notification_sound.unwrap_or(true),
            terminal_font_family: normalize_font_family(saved.terminal_font_family),
            terminal_font_size: normalize_font_size(saved.terminal_font_size),
            inbox_cutoff_minutes: normalize_inbox_cutoff_minutes(saved.inbox_cutoff_minutes),
        }
    }
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            theme: canban_themes::DEFAULT.into(),
            last_project: None,
            board_filters: BTreeMap::new(),
            notification_sound: true,
            terminal_font_family: None,
            terminal_font_size: None,
            inbox_cutoff_minutes: None,
        }
    }
}

pub fn preferences_path(data_dir: &Path) -> PathBuf {
    data_dir.join("preferences.json")
}

pub(crate) struct ClientPreferencesStore {
    path: PathBuf,
    fs_durability: FsDurability,
    preferences: Mutex<Preferences>,
}

impl ClientPreferencesStore {
    pub(crate) fn open(data_dir: &Path, fs_durability: FsDurability) -> Self {
        let path = preferences_path(data_dir);
        let prefs = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            path,
            fs_durability,
            preferences: Mutex::new(prefs),
        }
    }

    pub(crate) fn state(&self) -> Value {
        json!({
            "preferences": self.preferences.lock().unwrap().clone(),
            "awake": false,
            "awake_machine": "client",
            "awake_scope": "client",
            "version": env!("CARGO_PKG_VERSION"),
            "platform": std::env::consts::OS,
            "architecture": std::env::consts::ARCH,
        })
    }

    pub(crate) fn configure(&self, p: Value) -> Result<(Value, bool)> {
        ensure!(
            p["execution"].is_null(),
            "Desktop utilities require a user action"
        );
        ensure!(
            p.get("board_filter").is_some()
                || p.get("theme").is_some()
                || p.get("last_project").is_some()
                || p.get("notification_sound").is_some()
                || p.get("terminal_font_family").is_some()
                || p.get("terminal_font_size").is_some()
                || p.get("inbox_cutoff_minutes").is_some(),
            "board_filter, theme, last_project, notification_sound, terminal_font_family, terminal_font_size or inbox_cutoff_minutes required"
        );
        if let Some(sound) = p.get("notification_sound") {
            ensure!(sound.is_boolean(), "notification_sound must be a boolean");
        }
        if let Some(theme) = p.get("theme") {
            ensure!(
                theme
                    .as_str()
                    .is_some_and(|t| canban_themes::find(t).is_some()),
                "Unknown theme"
            );
        }
        if let Some(project) = p.get("last_project") {
            ensure!(
                project.is_null() || project.is_string(),
                "last_project must be a Project ID or null"
            );
            if let Some(id) = project.as_str() {
                ensure!(
                    !id.is_empty() && id.len() <= 512 && !id.chars().any(char::is_control),
                    "Invalid last_project ID"
                );
                if id.starts_with(canban_types::QUALIFIED_HOST_PREFIX) {
                    let valid_qualified = canban_types::split_qualified_host_id(id).is_some_and(
                        |(host_id, raw_id)| {
                            !host_id.is_empty()
                                && host_id != "local"
                                && !raw_id.is_empty()
                                && canban_types::split_qualified_host_id(raw_id).is_none()
                        },
                    );
                    ensure!(valid_qualified, "Invalid remote last_project ID");
                }
            }
        }
        if let Some(family) = p.get("terminal_font_family") {
            ensure!(
                family.is_null() || family.is_string(),
                "terminal_font_family must be a string or null"
            );
            if let Some(s) = family.as_str() {
                let trimmed = s.trim();
                ensure!(
                    trimmed.chars().count() <= 80 && !trimmed.chars().any(char::is_control),
                    "Use at most 80 printable characters for terminal font family"
                );
            }
        }
        if let Some(size) = p.get("terminal_font_size") {
            ensure!(
                size.is_null()
                    || size.as_u64().is_some_and(|n| {
                        (u64::from(MIN_TERMINAL_FONT_SIZE)..=u64::from(MAX_TERMINAL_FONT_SIZE))
                            .contains(&n)
                    }),
                "terminal_font_size must be an integer between {MIN_TERMINAL_FONT_SIZE} and {MAX_TERMINAL_FONT_SIZE} or null"
            );
        }
        if let Some(cutoff) = p.get("inbox_cutoff_minutes") {
            ensure!(
                cutoff.is_null() || cutoff.as_u64().is_some_and(|m| m < 1440),
                "inbox_cutoff_minutes must be an integer between 0 and 1439 or null"
            );
        }
        let board_filter = if let Some(patch) = p.get("board_filter") {
            let account = patch["account"]
                .as_str()
                .context("board_filter.account required")?;
            let project = patch["project_id"]
                .as_str()
                .context("board_filter.project_id required")?;
            ensure!(
                !account.is_empty()
                    && account.len() <= 256
                    && !account.chars().any(char::is_control),
                "Invalid filter account"
            );
            ensure!(
                !project.is_empty()
                    && project.len() <= 512
                    && !project.chars().any(char::is_control),
                "Invalid filter Project"
            );
            let filter: BoardFilter = serde_json::from_value(patch["value"].clone())?;
            ensure!(filter.valid(), "Invalid Board filter");
            Some((account.to_lowercase(), project.to_owned(), filter))
        } else {
            None
        };

        let mut prefs = self.preferences.lock().unwrap();
        let mut next = prefs.clone();
        if let Some(sound) = p["notification_sound"].as_bool() {
            next.notification_sound = sound;
        }
        if let Some(theme) = p["theme"].as_str() {
            next.theme = theme.into();
        }
        if let Some(project) = p.get("last_project") {
            next.last_project = project.as_str().map(str::to_owned);
        }
        if let Some(family) = p.get("terminal_font_family") {
            next.terminal_font_family = normalize_font_family(family.as_str().map(str::to_owned));
        }
        if let Some(size) = p.get("terminal_font_size") {
            next.terminal_font_size = normalize_font_size(size.as_u64().map(|n| n as u16));
        }
        if let Some(cutoff) = p.get("inbox_cutoff_minutes") {
            next.inbox_cutoff_minutes =
                normalize_inbox_cutoff_minutes(cutoff.as_u64().map(|m| m as u16));
        }
        if let Some((account, project, filter)) = board_filter {
            let filters = next.board_filters.entry(account.clone()).or_default();
            if filter.active() {
                filters.insert(project, filter);
            } else {
                filters.remove(&project);
            }
            if filters.is_empty() {
                next.board_filters.remove(&account);
            }
        }
        let changed = next != *prefs;
        if changed {
            canban_context::atomic_with_durability(
                &self.path,
                &serde_json::to_vec_pretty(&next)?,
                self.fs_durability,
            )?;
            *prefs = next;
        }
        drop(prefs);
        Ok((self.state(), changed))
    }
}
