# Canban Website (`canban.dev`)

Static product site for [https://canban.dev/](https://canban.dev/), deployed via GitHub Pages (`.github/workflows/pages.yml`). The Python standard-library generator builds 60 complete HTML pages (12 routes across 5 languages: English `/`, Simplified Chinese `/zh/`, Traditional Chinese `/zh-tw/`, Japanese `/ja/`, and Korean `/ko/`) plus 60 Markdown mirrors: JavaScript enhances the 5-tab real-screenshot showcase, synced install tabs, dropdown closing, and copy buttons, but is not required to read localized content, view all screenshots, switch languages via `<details class="lang-menu">`, browse installation instructions, FAQs, guides, or release history.

## Pages and content

- `/` (and `/zh/`, `/zh-tw/`, `/ja/`, `/ko/`) follow a dark-only Warm Obsidian editorial layout aligned with the native Canban desktop app: sticky header navigation (`Install`, `Docs`, `Workflows`, `CLI`, `Changelog`), Hero with the approved tagline and inline platform-switchable install widget (`Desktop` / `Headless` / `Web App (PWA)`), a 5-tab unified real-screenshot showcase (`Chats & Outcome`, `Board`, `Workbench Shell`, `Git Review`, `Workflows`), Mobile Web App (PWA) section, flat hairline capabilities, all 24 built-in provider icons, architecture & privacy highlights, and closing install + guides links.
- `/install/` (and localized equivalents) contain desktop/headless installation, prerequisites, Linux runtime dependencies, self-hosted Mobile Web App (PWA) setup (`canban web start` and `canban web pair`, default port `7421`), updates, source installation links, and visible FAQs.
- `/docs/` (plus `/docs/bots-and-channels/`, `/docs/workflows/`, `/docs/cli/`, `/docs/agents/`, `/docs/remote-hosts/`) and the three scenario guides (`/guides/parallel-coding-agents/`, `/guides/native-terminal-and-multi-machine/`, and `/guides/scheduled-worktree-cleanup/`) provide architecture and Privacy & Security (`#privacy-security`) guides, Multi-Platform Bot Channels (outbound-only Telegram, Discord, Slack Socket Mode, Feishu Long Connection, Vault-encrypted tokens, DM pairing), verified `schema: 15` Workflow YAML syntax, the Agent-first `canban` CLI and `--human` guide, 100% ACP runtimes (`crates/runtimes/src/catalog.rs`) & embedded `canban-pty` (`libghostty-vt`) manual workbench shell, remote Linux `canband` (`Noise_XX` E2EE `yamux/1` TCP, optional Tailscale WhoIs / SSH, offline 3-way sync, Mobile Web App PWA), Deterministic Simulation Testing (`canban-sim`), and visible FAQs with `TechArticle`, `BreadcrumbList`, and `FAQPage` JSON-LD.
- `/changelog/` shows published GitHub Releases in descending version order (`YYYYMMDD-N`, comparing the daily sequence numerically), preserving the original release-note language. Non-English `/changelog/` routes remain accessible for in-site navigation, carry `<meta name="robots" content="noindex, follow">`, omit cross-language `hreflang` tags, and are excluded from `sitemap.xml` so duplicate English release notes do not compete with `/changelog/`. Historical prereleases are labeled; drafts and records without a publication date are excluded.
- All 55 non-changelog HTML routes have self-referencing canonical URLs, localized metadata, `<link rel="alternate" type="text/markdown">` mirrors, and reciprocal `en`, `zh-CN`, `zh-TW`, `ja`, `ko`, and `x-default` alternates. `sitemap.xml` includes 56 canonical URLs (all 55 non-changelog localized pages plus English `/changelog/`) with page-scoped `<lastmod>` dates. Legacy `?lang=en|zh|zh-CN|zh-TW|zh-HK|ja|ko` links redirect in the browser while preserving other parameters and channel hashes. Browser preferences do not override the URL's language.
- The generator also builds `/llms-full.txt` at site root combining disambiguation context, user docs, scenario guides, workflow syntax/semantics, CLI reference, FAQs, and `skills/canban/SKILL.md`, alongside `llms.txt`.
- Every page embeds localized `WebSite` and `SoftwareApplication` JSON-LD driven by `schema.json["localized"]`.

## Source structure

- `templates/home.html` — shared homepage body with `data-i18n` keys, `{{lang_switcher}}`, and resource URL placeholders.
- `locales.json` — 5-language homepage translations, metadata, and per-locale `updated` dates.
- `pages.json` — 5-language installation, FAQ, navigation, and release-page translations.
- `docs/<lang>.json` (`en.json`, `zh.json`, `zh-tw.json`, `ja.json`, `ko.json`) — per-language content, FAQs, and publication/update dates for `/docs/*` and `/guides/*`.
- `schema.json` — shared site/software graph plus per-language `localized` properties.
- `styles.css` — Warm Obsidian Native Craft design system, sticky header, 5-tab screenshot stage, hairline grids, 24-provider icon strip, and `<details class="lang-menu">` styling; `pages.css` — unified document layout, tables, copyable code blocks, and responsive rules.
- `app.js` — 5-tab showcase switching with keyboard arrow support, synced installation-mode tabs (`desktop` / `headless` / `mobile`), language-menu close behavior, GitHub star count fetch, and copy helpers. Copy labels are embedded in each generated page; content language is never rewritten at runtime.
- `releases.json` — checked-in published-release snapshot for deterministic offline builds. Refresh it intentionally when updating the snapshot; deployments fetch current releases independently.
- `../scripts/website.py` — generator, release fetching/filtering, provider SVG icon exporter (from `crates/ui-kit/assets/providers/`), conservative escaped Markdown rendering (including tables and copyable code blocks for trusted docs), `.md` mirror emitter, and `llms-full.txt` bundler.
- `install.sh` — source compatibility symlink. The generator copies the canonical `../scripts/install.sh` into the output.
- `CNAME`, icons, `og-image.png`, `screenshots/`, `site.webmanifest`, `robots.txt`, `llms.txt` — public assets. Templates and content JSON are not deployed.

## Capturing and compressing screenshots

All 5 desktop screenshots (`daily-briefing.webp`, `board.webp`, `terminals.webp`, `git-review.webp`, `workflows.webp`, `2880×1800`) and 3 mobile screenshots (`mobile-inbox.webp`, `mobile-board.webp`, `mobile-terminal.webp`, `780×1688`) live in `website/screenshots/` (referenced directly by both the website and `README.md` / `README.zh-CN.md`). Keep `2880×1800` (desktop) and `780×1688` (mobile) dimensions in sync across `templates/home.html`, `pages.json`, `docs/*.json`, and `scripts/test-website.py`.

## Build and preview

```sh
mise run build-website
mise run test-website
python3 -m http.server 8080 --bind 127.0.0.1 --directory .local/website
```

Open `http://127.0.0.1:8080/`, `/zh/`, `/zh-tw/`, `/ja/`, `/ko/`, `/docs/bots-and-channels/`, `/guides/parallel-coding-agents/`, `/guides/native-terminal-and-multi-machine/`, `/guides/scheduled-worktree-cleanup/`, `/docs/`, or `/changelog/`. Preview the generated directory, not the source directory. No Node package installation or frontend framework is required to build the site.

Fetch current release history during a build with authenticated GitHub CLI access:

```sh
mise run build-website -- --refresh-releases
```

## Deployment and verification

`mise run test-website` checks complete localized HTML and metadata across all 60 pages (5 languages × 12 routes), visible header navigation links, 5-tab showcase & 24 provider SVG icons, absence of removed `/workflows/` and `/compare/` routes across all language prefixes, visible FAQ content and `FAQPage` JSON-LD on install/docs/guides, localized `SoftwareApplication` Schema, enriched `TechArticle` and `BreadcrumbList` JSON-LD, non-English `/changelog/` `noindex` and `sitemap.xml` exclusion, page-scoped `lastmod`, `.md` mirrors, `llms.txt` / `llms-full.txt`, 24-runtime catalog parity with `crates/runtimes/src/catalog.rs`, local links/assets/fragments, all sitemap language pairs, canonical installer equality, release coverage, draft exclusion, and escaping of untrusted release notes and doc Markdown.

## License

Apache-2.0 · Copyright 2026 JJy <jjyruby@gmail.com>.
