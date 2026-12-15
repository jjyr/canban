//! Shared pure presentation helpers for `ChatContentPart::DiffSummary` across Desktop and Mobile.
use canban_ui_kit::tokens::{ACCENT, DANGER, SUCCESS, ThemeColor};

pub(crate) const INITIAL_VISIBLE_FILES: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatSegment {
    Added,
    Deleted,
    Neutral,
}

pub(crate) fn title(summary: &str, files_changed: u32, files_len: usize) -> String {
    let trimmed = summary.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    let count = effective_file_count(files_changed, files_len);
    if count == 1 {
        "1 file changed".to_owned()
    } else {
        format!("{count} files changed")
    }
}

pub(crate) fn effective_file_count(files_changed: u32, files_len: usize) -> usize {
    if files_changed > 0 {
        files_changed as usize
    } else {
        files_len
    }
}

pub(crate) fn files_toggle_label(files_changed: u32, files_len: usize, expanded: bool) -> String {
    let count = effective_file_count(files_changed, files_len);
    let chevron = if expanded { "▾" } else { "▸" };
    if count == 1 {
        format!("1 file {chevron}")
    } else {
        format!("{count} files {chevron}")
    }
}

pub(crate) fn show_more_label(remaining: usize) -> String {
    if remaining == 1 {
        "Show 1 more file ▸".to_owned()
    } else {
        format!("Show {remaining} more files ▸")
    }
}

pub(crate) fn stat_bar_segments(insertions: u32, deletions: u32) -> [StatSegment; 5] {
    let total = insertions.saturating_add(deletions);
    if total == 0 {
        return [StatSegment::Neutral; 5];
    }
    let (added, deleted) = if total < 5 {
        (insertions as usize, deletions as usize)
    } else if insertions > 0 && deletions == 0 {
        (5, 0)
    } else if deletions > 0 && insertions == 0 {
        (0, 5)
    } else {
        let ratio = ((u64::from(insertions) * 5 + u64::from(total) / 2) / u64::from(total))
            .clamp(1, 4) as usize;
        (ratio, 5 - ratio)
    };
    let mut segments = [StatSegment::Neutral; 5];
    for seg in segments.iter_mut().take(added) {
        *seg = StatSegment::Added;
    }
    for seg in segments.iter_mut().skip(added).take(deleted) {
        *seg = StatSegment::Deleted;
    }
    segments
}

pub(crate) fn file_status(insertions: u32, deletions: u32) -> (&'static str, ThemeColor) {
    if insertions > 0 && deletions == 0 {
        ("A", SUCCESS)
    } else if insertions == 0 && deletions > 0 {
        ("D", DANGER)
    } else {
        ("M", ACCENT)
    }
}

pub(crate) fn split_path(path: &str) -> (&str, &str) {
    match path.rfind(['/', '\\']) {
        Some(idx) => (&path[..=idx], &path[idx + 1..]),
        None => ("", path),
    }
}
