use canban_types::{Notice, id, now};

pub fn attention(project: &str, card: &str, message: &str) -> Notice {
    attention_at(project, card, message, now())
}

/// Pure clock-injected variant of [`attention`].
pub fn attention_at(project: &str, card: &str, message: &str, now_ms: u64) -> Notice {
    Notice {
        id: id(),
        project_id: project.into(),
        card_id: card.into(),
        message: message.into(),
        read: false,
        created_at: now_ms,
    }
}

mod overview;
pub use overview::*;
mod reminders;
pub use reminders::*;

pub fn parse_rfc3339_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.len() < 19 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-'
        || b[7] != b'-'
        || (b[10] != b'T' && b[10] != b't' && b[10] != b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let minute: i64 = s[14..16].parse().ok()?;
    let second: i64 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let rest = &s[19..];
    let tz_part = if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        &after_dot[digits..]
    } else {
        rest
    };
    let tz_offset_secs: i64 = if tz_part.is_empty() || tz_part.eq_ignore_ascii_case("Z") {
        0
    } else if tz_part.len() >= 6 && (tz_part.starts_with('+') || tz_part.starts_with('-')) {
        let sign: i64 = if tz_part.starts_with('-') { -1 } else { 1 };
        let th: i64 = tz_part[1..3].parse().ok()?;
        let tm: i64 = tz_part[4..6].parse().ok()?;
        sign * (th * 3600 + tm * 60)
    } else {
        return None;
    };
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second - tz_offset_secs;
    u64::try_from(secs).ok().map(|s| s.saturating_mul(1_000))
}
