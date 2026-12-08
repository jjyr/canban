use std::collections::BTreeSet;

/// Reserved identifier and slug for the built-in global Chief bot.
pub const CHIEF_BOT_ID: &str = "chief";
pub const CHIEF_BOT_SLUG: &str = "chief";

/// Sanitize a display name into a lowercase ASCII `[a-z0-9-]` slug.
pub fn sanitize_bot_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Extract a deterministic lowercase alphanumeric short suffix (up to 8 chars) from an ID.
pub fn short_id_suffix(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .take(8)
        .collect();
    if cleaned.is_empty() {
        "bot".to_owned()
    } else {
        cleaned
    }
}

/// Deterministically allocate a unique bot slug that never collides with `"chief"` or `used_slugs`.
/// Inserts the allocated slug into `used_slugs` and returns it.
pub fn allocate_project_bot_slug(
    raw_name: &str,
    project_id: &str,
    used_slugs: &mut BTreeSet<String>,
) -> String {
    let short = short_id_suffix(project_id);
    let sanitized = sanitize_bot_slug(raw_name);
    let base = if sanitized.is_empty() || sanitized == CHIEF_BOT_SLUG {
        format!("project-{short}")
    } else {
        sanitized
    };

    if base != CHIEF_BOT_SLUG && !used_slugs.contains(&base) {
        used_slugs.insert(base.clone());
        return base;
    }

    let with_short = if base.ends_with(&format!("-{short}")) {
        base.clone()
    } else {
        format!("{base}-{short}")
    };
    if with_short != CHIEF_BOT_SLUG && !used_slugs.contains(&with_short) {
        used_slugs.insert(with_short.clone());
        return with_short;
    }

    let mut suffix: u64 = 2;
    loop {
        let candidate = format!("{with_short}-{suffix}");
        if candidate != CHIEF_BOT_SLUG && !used_slugs.contains(&candidate) {
            used_slugs.insert(candidate.clone());
            return candidate;
        }
        suffix += 1;
    }
}

/// Validate a user-supplied custom bot slug (`1..=64` chars of `[a-z0-9-]`, not starting/ending with `-`).
pub fn is_valid_bot_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
