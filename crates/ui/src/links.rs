//! Markdown references share routing and previews across task, comments and reports.
mod document;
use crate::presenter::*;
use canban_ui_kit::{tokens::*, *};
pub(crate) use document::content_links;
use nsh_base::text_view::{CustomNode, MarkdownPlugin, MarkdownPlugins, Parser};
use nsh_core::prelude::*;
use serde_json::json;
use std::rc::Rc;
const NODE: &str = "canban-reference";

/// Lightweight portable URL/query parser used on `wasm32` targets so `canban-ui`
/// does not need to pull `url` + `idna` + `icu_*` Unicode tables into the WASM bundle.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) mod wasm_url {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct ParsedUrl {
        serialized: String,
        scheme: String,
        username: String,
        password: Option<String>,
        host: Option<String>,
        port: Option<u16>,
        path: String,
        query: Option<String>,
        fragment: Option<String>,
    }

    fn hex_val(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }

    pub(crate) fn percent_decode_bytes(input: &[u8], plus_as_space: bool) -> String {
        let mut out = Vec::with_capacity(input.len());
        let mut i = 0;
        while i < input.len() {
            if plus_as_space && input[i] == b'+' {
                out.push(b' ');
                i += 1;
            } else if input[i] == b'%'
                && i + 2 < input.len()
                && let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2]))
            {
                out.push((hi << 4) | lo);
                i += 3;
            } else {
                out.push(input[i]);
                i += 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    pub(crate) fn parse_query_pairs(query: &str) -> Vec<(String, String)> {
        if query.is_empty() {
            return Vec::new();
        }
        query
            .split('&')
            .filter(|part| !part.is_empty())
            .map(|part| {
                let (k, v) = part.split_once('=').unwrap_or((part, ""));
                (
                    percent_decode_bytes(k.as_bytes(), true),
                    percent_decode_bytes(v.as_bytes(), true),
                )
            })
            .collect()
    }

    fn default_port(scheme: &str) -> Option<u16> {
        match scheme {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        }
    }

    fn is_valid_host(host: &str) -> bool {
        if host.is_empty() {
            return false;
        }
        if host.starts_with('[') {
            return host.ends_with(']')
                && host.len() > 2
                && host[1..host.len() - 1]
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'));
        }
        !host.bytes().any(|b| {
            b <= 0x20
                || b == 0x7f
                || matches!(
                    b,
                    b'/' | b'\\' | b'?' | b'#' | b'@' | b':' | b'[' | b']' | b'<' | b'>' | b'"'
                )
        })
    }

    impl ParsedUrl {
        pub(crate) fn parse(raw: &str) -> Option<Self> {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return None;
            }
            let (raw_scheme, rest) = trimmed.split_once("://")?;
            let scheme = raw_scheme.to_ascii_lowercase();
            if !matches!(scheme.as_str(), "http" | "https" | "file") {
                return None;
            }
            let (before_frag, fragment) = match rest.split_once('#') {
                Some((before, f)) => (before, Some(f.to_owned())),
                None => (rest, None),
            };
            let (before_query, query) = match before_frag.split_once('?') {
                Some((before, q)) => (before, Some(q.to_owned())),
                None => (before_frag, None),
            };
            let (authority, raw_path) = match before_query.find(['/', '\\']) {
                Some(idx) => {
                    if before_query.as_bytes()[idx] == b'\\' {
                        return None;
                    }
                    (&before_query[..idx], &before_query[idx..])
                }
                None => (before_query, ""),
            };

            let (userinfo, hostport) = match authority.rsplit_once('@') {
                Some((ui, hp)) => (Some(ui), hp),
                None => (None, authority),
            };
            let (username, password) = match userinfo {
                Some(ui) => match ui.split_once(':') {
                    Some((u, p)) => (u.to_owned(), Some(p.to_owned())),
                    None => (ui.to_owned(), None),
                },
                None => (String::new(), None),
            };

            let (host, port) = if scheme == "file" && hostport.is_empty() {
                (None, None)
            } else if hostport.starts_with('[') {
                let close = hostport.find(']')?;
                let host_slice = &hostport[..=close];
                let after = &hostport[close + 1..];
                let port = if after.is_empty() {
                    None
                } else {
                    let port_str = after.strip_prefix(':')?;
                    if port_str.is_empty() {
                        return None;
                    }
                    let parsed = port_str.parse::<u16>().ok()?;
                    (default_port(&scheme) != Some(parsed)).then_some(parsed)
                };
                if !is_valid_host(host_slice) {
                    return None;
                }
                (Some(host_slice.to_ascii_lowercase()), port)
            } else if let Some((h, port_str)) = hostport.rsplit_once(':') {
                if port_str.is_empty() {
                    return None;
                }
                let parsed = port_str.parse::<u16>().ok()?;
                let port = (default_port(&scheme) != Some(parsed)).then_some(parsed);
                if !is_valid_host(h) {
                    return None;
                }
                (Some(h.to_ascii_lowercase()), port)
            } else {
                if !is_valid_host(hostport) {
                    return None;
                }
                (Some(hostport.to_ascii_lowercase()), None)
            };

            if matches!(scheme.as_str(), "http" | "https") && host.is_none() {
                return None;
            }
            if scheme == "file" && raw_path.is_empty() {
                return None;
            }
            let path = if raw_path.is_empty() {
                "/".to_owned()
            } else {
                raw_path.to_owned()
            };

            let mut serialized = String::with_capacity(trimmed.len() + 2);
            serialized.push_str(&scheme);
            serialized.push_str("://");
            if !username.is_empty() || password.is_some() {
                serialized.push_str(&username);
                if let Some(ref pass) = password {
                    serialized.push(':');
                    serialized.push_str(pass);
                }
                serialized.push('@');
            }
            if let Some(ref h) = host {
                serialized.push_str(h);
            }
            if let Some(p) = port {
                serialized.push(':');
                serialized.push_str(&p.to_string());
            }
            serialized.push_str(&path);
            if let Some(ref q) = query {
                serialized.push('?');
                serialized.push_str(q);
            }
            if let Some(ref f) = fragment {
                serialized.push('#');
                serialized.push_str(f);
            }

            Some(Self {
                serialized,
                scheme,
                username,
                password,
                host,
                port,
                path,
                query,
                fragment,
            })
        }

        pub(crate) fn scheme(&self) -> &str {
            &self.scheme
        }

        pub(crate) fn username(&self) -> &str {
            &self.username
        }

        pub(crate) fn password(&self) -> Option<&str> {
            self.password.as_deref()
        }

        pub(crate) fn host_str(&self) -> Option<&str> {
            self.host.as_deref()
        }

        pub(crate) fn port(&self) -> Option<u16> {
            self.port
        }

        pub(crate) fn origin(&self) -> Option<String> {
            if !matches!(self.scheme.as_str(), "http" | "https") {
                return None;
            }
            let host = self.host.as_deref()?;
            Some(match self.port {
                Some(p) => format!("{}://{host}:{p}", self.scheme),
                None => format!("{}://{host}", self.scheme),
            })
        }

        pub(crate) fn path(&self) -> &str {
            &self.path
        }

        pub(crate) fn path_segments(&self) -> Option<std::str::Split<'_, char>> {
            self.path.strip_prefix('/').map(|rest| rest.split('/'))
        }

        pub(crate) fn query(&self) -> Option<&str> {
            self.query.as_deref()
        }

        pub(crate) fn query_pairs(&self) -> Vec<(String, String)> {
            self.query
                .as_deref()
                .map(parse_query_pairs)
                .unwrap_or_default()
        }

        pub(crate) fn fragment(&self) -> Option<&str> {
            self.fragment.as_deref()
        }

        pub(crate) fn as_str(&self) -> &str {
            &self.serialized
        }
    }

    impl From<ParsedUrl> for String {
        fn from(url: ParsedUrl) -> Self {
            url.serialized
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn parse_url_portable(raw: &str) -> Option<wasm_url::ParsedUrl> {
    wasm_url::ParsedUrl::parse(raw)
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_url_portable(raw: &str) -> Option<url::Url> {
    url::Url::parse(raw).ok()
}

#[derive(Clone)]
struct MobileCardOpener(Rc<dyn Fn(String)>);

/// Registers a per-window mobile card-open callback on `ui.owner` so tapping
/// `Destination::Card(id)` links in Markdown opens the Card inside the mobile shell
/// instead of mutating desktop `ui.card`/`ui.page`. Cleaned up automatically when
/// `ui.owner` drops.
pub fn set_mobile_card_opener(ui: Ui, cb: impl Fn(String) + 'static) {
    let opener = MobileCardOpener(Rc::new(cb));
    ui.owner.run(move || {
        provide_context(opener);
    });
}

fn open_card_target(ui: Ui, id: String) {
    if ui.is_mobile_shell()
        && let Some(opener) = ui
            .owner
            .run(use_context::<MobileCardOpener>)
            .or_else(use_context::<MobileCardOpener>)
    {
        (opener.0)(id);
        return;
    }
    ui.open_card(id);
}

#[derive(Clone, Default, PartialEq)]
pub struct Preview {
    title: String,
    detail: String,
    excerpt: String,
}
#[derive(Clone)]
pub struct CachedPreview {
    at: u64,
    value: Preview,
}
#[derive(Clone, Debug, PartialEq)]
enum Destination {
    Card(String),
    Bot(String),
    Tag(String),
    Attachment(String),
    Web(String),
    Other,
}
fn destination(raw: &str) -> Destination {
    if let Some(id) = raw.strip_prefix("card:").filter(|id| !id.is_empty()) {
        return Destination::Card(id.into());
    }
    if let Some(id) = raw.strip_prefix("bot:").filter(|id| !id.is_empty()) {
        return Destination::Bot(id.into());
    }
    if let Some(tag) = raw
        .strip_prefix("tag:")
        .and_then(canban_types::normalize_tag)
    {
        return Destination::Tag(tag);
    }
    if let Some(id) = raw.strip_prefix("attachment:").filter(|id| !id.is_empty()) {
        return Destination::Attachment(id.into());
    }
    if let Some(url) = parse_url_portable(raw)
        && matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
    {
        return Destination::Web(url.into());
    }
    Destination::Other
}
fn github(raw: &str) -> Option<(String, u64, &'static str)> {
    let url = parse_url_portable(raw)?;
    if url.scheme() != "https"
        || url.host_str()? != "github.com"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let parts = url.path_segments()?.collect::<Vec<_>>();
    if parts.len() < 4 || parts[0].is_empty() || parts[1].is_empty() {
        return None;
    }
    let kind = match parts[2] {
        "issues" => "Issue",
        "pull" => "PR",
        _ => return None,
    };
    let number = parts[3].parse::<u64>().ok().filter(|n| *n > 0)?;
    Some((format!("{}/{}", parts[0], parts[1]), number, kind))
}
fn excerpt(body: &str) -> String {
    let limited = body.chars().take(3000).collect::<String>();
    Parser::new()
        .markdown(&limited)
        .plain_text()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(240)
        .collect()
}
fn current_project(ui: Ui) -> String {
    if ui.page.get_untracked() == "new-card" {
        ui.draft_submit.card_target.get_untracked()
    } else {
        ui.current_card()
            .map(|c| c.project_id)
            .unwrap_or_else(|| ui.project.get_untracked())
    }
}
fn local_preview(ui: Ui, url: &str, title: &str) -> Preview {
    ui.snapshot.with_untracked(|s| {
        let mut value = Preview {
            title: title.into(),
            detail: url.into(),
            excerpt: String::new(),
        };
        match destination(url) {
            Destination::Card(id) => {
                if let Some(c) = ui
                    .index
                    .with_untracked(|idx| idx.cards.get(&id).cloned())
                    .filter(|c| c.removed_at.is_none())
                {
                    let project = ui
                        .index
                        .with_untracked(|idx| {
                            idx.projects.get(&c.project_id).map(|p| p.name.clone())
                        })
                        .unwrap_or_else(|| "Project".into());
                    value.title = c.title.clone();
                    value.detail = format!(
                        "Card · {project} #{} · {}",
                        c.number,
                        if c.archived_at.is_some() {
                            "Archived"
                        } else {
                            &c.stage
                        }
                    );
                    value.excerpt = excerpt(&c.body);
                } else {
                    value.excerpt = "This local Card is unavailable.".into();
                }
            }
            Destination::Bot(id) => {
                if let Some(bot) = s.bots.iter().find(|b| b.id == id || b.slug.trim() == id) {
                    let display = crate::chats::state::bot_display_name(bot);
                    let slug = bot.slug.trim();
                    let rt_raw = bot.acp_agent.trim();
                    let rt_label = if rt_raw.is_empty() {
                        String::new()
                    } else {
                        canban_runtimes::display_name(rt_raw)
                            .map(str::to_owned)
                            .unwrap_or_else(|| rt_raw.to_owned())
                    };
                    value.title = display;
                    value.detail = match (!slug.is_empty(), !rt_label.is_empty()) {
                        (true, true) => format!("@{slug} · {rt_label}"),
                        (true, false) => format!("@{slug}"),
                        (false, true) => rt_label,
                        (false, false) => "Bot".into(),
                    };
                    value.excerpt = if bot.role_instruction.trim().is_empty() {
                        "Open Bot chat".into()
                    } else {
                        excerpt(&bot.role_instruction)
                    };
                }
            }
            Destination::Tag(tag) => {
                let known = ui.views.known_tags.with_untracked(|kt| kt.global.clone());
                let canonical = known
                    .get(&tag.to_lowercase())
                    .cloned()
                    .unwrap_or_else(|| tag.clone());
                let count = crate::tags::matching_card_count(s, &known, &canonical);
                value.title = format!("#{canonical}");
                value.detail = format!("Tag · {count} Card{}", if count == 1 { "" } else { "s" });
                value.excerpt = "Click to search Cards with this tag".into();
            }
            Destination::Attachment(id) => {
                if let Some(a) = s.artifacts.iter().find(|a| a.id == id) {
                    value.title = a.name.clone();
                    value.detail = "Card attachment · Open locally".into();
                }
            }
            Destination::Web(ref web) => {
                if let Some((repo, number, kind)) = github(web) {
                    let connected = crate::github::is_connected_untracked(ui);
                    value.detail = format!("GitHub {kind} · {repo}#{number}");
                    value.excerpt = if connected
                        && s.projects.iter().any(|p| {
                            p.github
                                .as_ref()
                                .is_some_and(|g| g.repository.eq_ignore_ascii_case(&repo))
                        }) {
                        "Hover to load details".into()
                    } else if connected {
                        "Click to open in Canban".into()
                    } else {
                        "Open in browser · Run `gh auth login` to connect GitHub".into()
                    };
                    if let Some(issue) = s.github_issues.iter().find(|i| {
                        i.source.repository.eq_ignore_ascii_case(&repo) && i.source.number == number
                    }) {
                        value.title = issue.title.clone();
                        value.detail.push_str(&format!(" · {}", issue.state));
                        value.excerpt = excerpt(&issue.body);
                    } else if let Some(pr) = s
                        .cards
                        .iter()
                        .flat_map(|c| c.pull_request.iter().chain(&c.pull_request_history))
                        .find(|p| p.repository.eq_ignore_ascii_case(&repo) && p.number == number)
                    {
                        value.detail.push_str(&format!(" · {}", pr.state));
                        value.excerpt = excerpt(&pr.review_summary);
                    }
                } else if let Some(url) = parse_url_portable(web) {
                    value.detail = url.host_str().unwrap_or("Website").into();
                    value.excerpt = web.clone();
                }
            }
            Destination::Other => {}
        }
        value
    })
}
/// Opening a reference never launches or resumes an Agent.
pub fn open(ui: Ui, url: &str) {
    match destination(url) {
        Destination::Card(id) => {
            if ui
                .snapshot
                .with_untracked(|s| s.cards.iter().any(|c| c.id == id && c.removed_at.is_none()))
            {
                open_card_target(ui, id);
            } else {
                ui.operation_error
                    .set("This local Card is unavailable".into());
            }
        }
        Destination::Bot(id) => {
            if let Some(tid) = ui.snapshot.with_untracked(|s| {
                s.bots
                    .iter()
                    .find(|b| b.id == id || b.slug.trim() == id)
                    .map(|bot| crate::chats::state::find_bot_primary_thread_id(s, bot))
            }) {
                crate::chats::state::open_thread(ui, tid);
            }
        }
        Destination::Tag(tag) => ui.open_tag_search(&tag),
        Destination::Attachment(id) => {
            if let Some(a) = ui
                .snapshot
                .with_untracked(|s| s.artifacts.iter().find(|a| a.id == id).cloned())
            {
                open_resource(ui, a.card_id, a.path);
            }
        }
        Destination::Web(url) => {
            #[cfg(not(target_arch = "wasm32"))]
            if let Ok(reference) = canban_github::parse_reference(&url)
                && reference.kind == "pr"
                && let Some(num) = reference.number
                && crate::github::is_connected_untracked(ui)
            {
                let matching = ui
                    .snapshot
                    .with_untracked(|s| crate::github::matching_cards(s, &reference));
                if let Some(card) = matching.first() {
                    open_card_target(ui, card.id.clone());
                    return;
                }
                crate::review::open_standalone_pr(ui, reference.repository, num, reference.url);
                return;
            }
            ui.open_external_url(url);
        }
        Destination::Other => {}
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatLinkTarget {
    Web(String),
    File {
        authority: Option<String>,
        path: String,
        /// Zero-based `(line, column)` jump target.
        jump: Option<(u32, u32)>,
    },
    Ignore,
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    if out.contains(&0) {
        return None;
    }
    String::from_utf8(out).ok()
}

fn split_colon_number(text: &str) -> Option<(&str, u32)> {
    let (left, last) = text.rsplit_once(':')?;
    let value = last.parse::<u32>().ok()?;
    (value > 0 && !left.is_empty()).then(|| (left, value - 1))
}

fn parse_colon_location(text: &str) -> (&str, Option<(u32, u32)>) {
    let text = text.trim();
    if let Some((prefix, last)) = split_colon_number(text) {
        if let Some((path, line)) = split_colon_number(prefix) {
            return (path, Some((line, last)));
        }
        return (prefix, Some((last, 0)));
    }
    (text, None)
}

fn parse_fragment_point(part: &str) -> Option<(u32, u32)> {
    let s = part.trim();
    if s.is_empty() {
        return None;
    }
    let rest = s.strip_prefix(['L', 'l']).unwrap_or(s);
    if let Some((line_str, col_str)) = rest.split_once(['C', 'c', ':']) {
        let line = line_str.parse::<u32>().ok().filter(|&n| n > 0)?;
        let col = col_str.parse::<u32>().ok().filter(|&n| n > 0)?;
        return Some((line - 1, col - 1));
    }
    let line = rest.parse::<u32>().ok().filter(|&n| n > 0)?;
    Some((line - 1, 0))
}

fn parse_fragment_location(fragment: &str) -> Option<(u32, u32)> {
    let frag = fragment.trim();
    if let Some((start, end)) = frag.split_once('-') {
        let pos = parse_fragment_point(start)?;
        parse_fragment_point(end)?;
        return Some(pos);
    }
    parse_fragment_point(frag)
}

fn is_valid_uri_scheme(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn is_colon_line_spec(s: &str) -> bool {
    if let Some((line, col)) = s.split_once(':') {
        line.parse::<u32>().is_ok_and(|n| n > 0) && col.parse::<u32>().is_ok_and(|n| n > 0)
    } else {
        s.parse::<u32>().is_ok_and(|n| n > 0)
    }
}

/// Parses a Markdown link destination clicked inside a Chat session.
///
/// - `http://` and `https://` URLs with a host resolve to [`ChatLinkTarget::Web`].
/// - `file://` URIs (including `file://localhost/...`, `file://<host>/...`, percent-encoded
///   paths, `#L10`, `#L10-L20`, `#L10C5`, `:10`, `:10:5`) and workspace/absolute file paths
///   resolve to [`ChatLinkTarget::File`].
/// - Dangerous or unsupported URI schemes (`javascript:`, `data:`, `mailto:`, `ftp://`, etc.)
///   and document anchors (`#heading`) resolve to [`ChatLinkTarget::Ignore`].
pub fn parse_chat_link(raw: &str) -> ChatLinkTarget {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with("//")
        || trimmed.contains('\0')
    {
        return ChatLinkTarget::Ignore;
    }

    if let Some(url) = parse_url_portable(trimmed)
        && matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
    {
        return ChatLinkTarget::Web(url.into());
    }

    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("file://") {
        let parsed = parse_url_portable(trimmed).filter(|url| url.scheme() == "file");
        let (raw_host, raw_path, raw_fragment) = if let Some(ref url) = parsed {
            (
                url.host_str().unwrap_or_default(),
                url.path(),
                url.fragment(),
            )
        } else {
            let rest = &trimmed[7..];
            let (without_frag, frag) = match rest.split_once('#') {
                Some((before, f)) => (before, Some(f)),
                None => (rest, None),
            };
            let without_query = without_frag.split('?').next().unwrap_or(without_frag);
            let Some((host, path_tail)) = without_query.split_once('/') else {
                return ChatLinkTarget::Ignore;
            };
            // Keep leading '/' by slicing from the separator in `without_query`.
            let slash_idx = host.len();
            let _ = path_tail;
            (host, &without_query[slash_idx..], frag)
        };
        let Some(decoded) = percent_decode(raw_path) else {
            return ChatLinkTarget::Ignore;
        };
        let (path_str, colon_jump) = parse_colon_location(&decoded);
        let path_str = path_str.trim();
        if path_str.is_empty() || path_str == "/" {
            return ChatLinkTarget::Ignore;
        }
        let authority = (!raw_host.is_empty() && !raw_host.eq_ignore_ascii_case("localhost"))
            .then(|| raw_host.to_owned());
        let jump = raw_fragment
            .and_then(parse_fragment_location)
            .or(colon_jump);
        return ChatLinkTarget::File {
            authority,
            path: path_str.to_owned(),
            jump,
        };
    }

    // Reject any other explicit `scheme://...` URI.
    if let Some((scheme, _)) = trimmed.split_once("://")
        && is_valid_uri_scheme(scheme)
    {
        return ChatLinkTarget::Ignore;
    }

    let (without_frag, raw_fragment) = match trimmed.split_once('#') {
        Some((before, frag)) => (before, Some(frag)),
        None => (trimmed, None),
    };
    let path_part = without_frag
        .split('?')
        .next()
        .unwrap_or(without_frag)
        .trim();
    if path_part.is_empty() {
        return ChatLinkTarget::Ignore;
    }

    // Reject non-HTTP/non-file URI schemes such as `javascript:`, `data:`, `mailto:`, `tel:`,
    // `card:`, `tag:`, etc., while allowing relative file paths with `:line[:col]` like
    // `lib.rs:10:5`, `src/lib.rs:10`, or `./Makefile:20`.
    if let Some(colon_idx) = path_part.find(':') {
        let slash_idx = path_part.find('/');
        if slash_idx.is_none_or(|s| colon_idx < s) {
            // If a `/` appears after the colon (e.g. `data:text/html`, `javascript:1/2`),
            // it cannot be a trailing `:line[:col]` location.
            if slash_idx.is_some() {
                return ChatLinkTarget::Ignore;
            }
            let (before, after) = path_part.split_at(colon_idx);
            let after = &after[1..];
            if !before.contains('.') || !is_colon_line_spec(after) {
                return ChatLinkTarget::Ignore;
            }
        }
    }

    let Some(decoded) = percent_decode(path_part) else {
        return ChatLinkTarget::Ignore;
    };
    let (path_str, colon_jump) = parse_colon_location(&decoded);
    let path_str = path_str.trim();
    if path_str.is_empty() || path_str == "/" {
        return ChatLinkTarget::Ignore;
    }
    let jump = raw_fragment
        .and_then(parse_fragment_location)
        .or(colon_jump);
    ChatLinkTarget::File {
        authority: None,
        path: path_str.to_owned(),
        jump,
    }
}

/// Handles a Markdown link press inside a Desktop Chat session.
pub fn open_chat_link(ui: Ui, thread_id: &str, raw: &str) {
    match parse_chat_link(raw) {
        ChatLinkTarget::Web(url) => {
            ui.open_external_url(url);
        }
        ChatLinkTarget::File {
            authority,
            path,
            jump,
        } => {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let scope = crate::files::chat_thread_scope(ui, thread_id);
                crate::files::open_file_link(ui, scope, authority.as_deref(), path, jump);
            }
            #[cfg(target_arch = "wasm32")]
            {
                let _ = (thread_id, authority, path, jump);
            }
        }
        ChatLinkTarget::Ignore => {}
    }
}

/// Handles a Markdown link press inside Mobile/WebUI Chat.
/// Opens validated `http://`/`https://` links in the browser and never passes `file://`
/// or unsafe schemes to `open_external` / `open_url`.
pub fn open_mobile_chat_link(ui: Ui, raw: &str) {
    if let ChatLinkTarget::Web(url) = parse_chat_link(raw) {
        ui.open_external_url(url);
    }
}
fn load(ui: Ui, url: String, title: String, value: Signal<Preview>, loading: Signal<bool>) {
    value.set(local_preview(ui, &url, &title));
    let Some((repository, number, _)) = github(&url) else {
        return;
    };
    let Some(login) = crate::github::active_login_untracked(ui) else {
        return;
    };
    let Some((project, source)) = ui.index.with_untracked(|idx| {
        idx.project_order.iter().find_map(|p| {
            p.github
                .as_ref()
                .filter(|s| s.repository.eq_ignore_ascii_case(&repository))
                .map(|s| (p.id.clone(), s.clone()))
        })
    }) else {
        return;
    };
    let key = format!("{login}:{}:{repository}#{number}", source.generation);
    if let Some(cached) = ui.caches.link_previews.with(|m| {
        m.get(&key)
            .filter(|v| canban_types::now().saturating_sub(v.at) < 60_000)
            .cloned()
    }) {
        value.set(cached.value);
        return;
    }
    if loading.get_untracked() {
        return;
    }
    if !crate::backend::is_connected() {
        return;
    }
    loading.set(true);
    let source_generation = source.generation.clone();
    let project_id = project.clone();
    ui.spawn(async move {
        let result: Result<anyhow::Result<serde_json::Value>, &'static str> = Ok(
            crate::backend::call_routed_async(
                "github.reference.search",
                json!({"project_id":project,"source_generation":source.generation,"query":number.to_string()}),
                None,
            )
            .await,
        );
        loading.try_set(false);
        if value.try_get().is_none()
            || crate::github::active_login_untracked(ui).as_deref() != Some(login.as_str())
            || !ui.snapshot.with_untracked(|s| {
                s.projects.iter().any(|p| {
                    p.id == project_id
                        && p.github
                            .as_ref()
                            .is_some_and(|g| g.generation == source_generation)
                })
            })
        {
            return;
        }
        match result {
            Ok(Ok(rows)) => if let Some(row) = rows.as_array().and_then(|rows|rows.iter().find(|row|row["number"].as_u64() == Some(number))) {
                let mut next = local_preview(ui,&url,&title);
                next.title = row["title"].as_str().unwrap_or(&title).into();
                next.detail.push_str(&format!(" · {}",row["state"].as_str().unwrap_or_default()));
                next.excerpt = excerpt(row["body"].as_str().unwrap_or_default());
                ui.caches.link_previews.with(|cache| {
                    cache.insert(
                        key,
                        CachedPreview {
                            at: canban_types::now(),
                            value: next.clone(),
                        },
                    );
                });
                value.try_set(next);
            },
            _ => { let mut next = local_preview(ui,&url,&title); next.excerpt = "Preview unavailable · Open in browser".into(); value.try_set(next); }
        }
    });
}
fn render(ui: Ui, node: &CustomNode) -> AnyElement {
    let url = node.attributes.get("href").cloned().unwrap_or_default();
    let title = node.text.clone();
    let preview = signal(Preview {
        title: title.clone(),
        detail: url.clone(),
        excerpt: String::new(),
    });
    let loading = signal(false);
    let load_url = url.clone();
    let preview_content = view()
        .gap_2()
        .child(label(move || preview.get().title).font_weight(FontWeight::SEMIBOLD))
        .child(muted(move || preview.get().detail))
        .child(
            label(move || {
                if loading.get() {
                    "Loading preview…".into()
                } else {
                    preview.get().excerpt
                }
            })
            .text_size(px(12.)),
        );
    canban_ui_kit::reference_link::reference_link(
        title.clone(),
        preview_content,
        move || load(ui, load_url.clone(), title.clone(), preview, loading),
        move || open(ui, &url),
    )
    .into_element()
}
struct ReferencePlugin(Ui);
impl MarkdownPlugin for ReferencePlugin {
    fn name(&self) -> &str {
        NODE
    }
    fn render(&self, node: &CustomNode) -> Option<AnyElement> {
        (node.name == NODE).then(|| render(self.0, node))
    }
}
/// Install once on the native root so TextView component owners inherit it.
pub fn install(ui: Ui) {
    #[cfg(not(target_arch = "wasm32"))]
    canban_ui_kit::markdown::install_editor_language();
    provide_context(MarkdownPlugins::new().with(ReferencePlugin(ui)));
}
pub fn reader(ui: Ui, body: impl Fn() -> String + 'static) -> nsh_base::TextViewElement {
    let source = computed(body);
    let parsed = computed(move || ui.parse_markdown_cached(&source.get()));
    let project = computed(move || {
        if ui.page.get() == "new-card" {
            ui.draft_submit.card_target.get()
        } else {
            current_project(ui)
        }
    });
    let document = computed(move || {
        let mut document = parsed.get();
        let lookup = ui.views.link_lookup.get();
        let proj = project.get();
        let known_tags = ui.views.known_tags.with(|kt| kt.for_project(Some(&proj)));
        ui.bots.with(|bots| {
            document::decorate_indexed(&mut document, &lookup, bots, &known_tags, &proj);
        });
        document
    });
    // The root-installed plugin returns styled spans directly, preserving
    // the paragraph's baseline, selection and inline hit targets.
    nsh_base::text_view()
        .document(move || Some(document.get()))
        .selectable(true)
        .text_size(px(13.))
        .text_color(TEXT)
        .min_w(px(0.))
        .on_link_press(move |e: &nsh_base::TextViewLinkPressEvent| open(ui, &e.url))
}

/// Shared Desktop Lightbox callback for expanding rendered Mermaid diagrams.
pub fn mermaid_expand_handler(
    ui: Ui,
) -> std::rc::Rc<dyn Fn(canban_ui_kit::markdown::MermaidPreviewPayload)> {
    std::rc::Rc::new(move |payload| {
        let _ = ui
            .overlays
            .image_preview
            .try_set(Some(crate::image_preview::ImagePreview {
                name: "diagram.svg".to_owned(),
                mime_type: "image/svg+xml".to_owned(),
                data_base64: payload.data_base64,
                width: Some(payload.width),
                height: Some(payload.height),
            }));
    })
}

/// Rich Markdown reader for Desktop card descriptions, comments, and PR reviews:
/// preserves `@bot`/`#card`/`#tag` reference pills in prose segments while rendering
/// fenced code blocks and closed Mermaid diagrams with cached SVG + Lightbox expand.
pub fn rich_reader(ui: Ui, body: &str) -> View {
    let segments = canban_ui_kit::markdown::split_markdown_segments(body);
    let mut container = view().w_full().min_w(px(0.)).gap_2p5();
    if segments.is_empty() && !body.is_empty() {
        let owned = body.to_owned();
        return container.child(reader(ui, move || owned.clone()));
    }
    let expand = Some(mermaid_expand_handler(ui));
    for segment in segments {
        match segment {
            canban_ui_kit::markdown::MarkdownSegment::Prose(prose) => {
                container = container.child(reader(ui, move || prose.clone()));
            }
            canban_ui_kit::markdown::MarkdownSegment::CodeBlock {
                language,
                code,
                closed,
            } => {
                if closed && language.eq_ignore_ascii_case("mermaid") {
                    container = container.child(canban_ui_kit::markdown::render_mermaid_block(
                        code,
                        move |src, th| ui.render_mermaid_cached(src, th),
                        move || ui.notify("Copied"),
                        expand.clone(),
                    ));
                } else {
                    container = container.child(canban_ui_kit::markdown::render_code_block(
                        language,
                        code,
                        move || ui.notify("Copied"),
                    ));
                }
            }
        }
    }
    container
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn destinations_keep_local_references_local_and_only_open_web_schemes() {
        assert_eq!(destination("card:abc"), Destination::Card("abc".into()));
        assert_eq!(destination("bot:abc"), Destination::Bot("abc".into()));
        assert_eq!(destination("profile:developer"), Destination::Other);
        assert_eq!(destination("tag:ui-kit"), Destination::Tag("ui-kit".into()));
        assert_eq!(destination("tag:#前端"), Destination::Tag("前端".into()));
        assert_eq!(destination("tag:123"), Destination::Other);
        assert_eq!(destination("tag:"), Destination::Other);
        assert_eq!(
            destination("attachment:file"),
            Destination::Attachment("file".into())
        );
        for raw in [
            "javascript:alert(1)",
            "data:text/html,example",
            "file:///private/example",
            "#heading",
        ] {
            assert_eq!(destination(raw), Destination::Other);
        }
        assert!(matches!(
            destination("https://example.com/path"),
            Destination::Web(_)
        ));
    }
    #[test]
    fn github_preview_identity_rejects_lookalikes_and_distinguishes_pr_from_issue() {
        assert_eq!(
            github("https://github.com/owner/repo/issues/12#comment"),
            Some(("owner/repo".into(), 12, "Issue"))
        );
        assert_eq!(
            github("https://github.com/owner/repo/pull/13"),
            Some(("owner/repo".into(), 13, "PR"))
        );
        for raw in [
            "https://github.com.evil.invalid/owner/repo/issues/12",
            "https://user@github.com/owner/repo/issues/12",
            "https://github.com:444/owner/repo/issues/12",
            "https://github.com/owner/repo/issues/0",
        ] {
            assert!(github(raw).is_none());
        }
    }
}
