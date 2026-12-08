//! The card's Markdown as GitHub draws it in a PR comment, made safe for the app's webview.
//!
//! GitHub comments keep single newlines as line breaks, so soft breaks become `<br>`. Raw HTML is
//! escaped, except the few tags the card itself writes (`<sub>`, `<br>`, `<details>`, `<summary>`, `<b>`);
//! HTML comments (the card's markers) are dropped. Alerts (`> [!TIP]`) get GitHub's title line. Links
//! keep only http(s) targets; the app never follows them.

use pulldown_cmark::{BlockQuoteKind, CowStr, Event, Options, Parser, Tag, html};

fn allowed_tag(raw: &str) -> bool {
    let t = raw.trim().to_ascii_lowercase();
    matches!(
        t.as_str(),
        "<sub>"
            | "</sub>"
            | "<br>"
            | "<br/>"
            | "<br />"
            | "<details>"
            | "</details>"
            | "<summary>"
            | "</summary>"
            | "<b>"
            | "</b>"
    )
}

/// GitHub's title line for an alert box: the app's own icon (from the page's sprite) and the word.
fn alert_title(kind: BlockQuoteKind) -> (&'static str, &'static str) {
    match kind {
        BlockQuoteKind::Note => ("i-eye", "Note"),
        BlockQuoteKind::Tip => ("i-check", "Tip"),
        BlockQuoteKind::Important => ("i-alert", "Important"),
        BlockQuoteKind::Warning => ("i-alert", "Warning"),
        BlockQuoteKind::Caution => ("i-alert", "Caution"),
    }
}

fn safe_url(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    u.starts_with("https://") || u.starts_with("http://")
}

/// Split raw HTML into the allowed tags (kept) and everything else (escaped as text). Comments vanish.
fn html_events(raw: CowStr<'_>) -> Vec<Event<'static>> {
    let mut out = Vec::new();
    let mut rest: &str = &raw;
    while !rest.is_empty() {
        if let Some(body) = rest.strip_prefix("<!--") {
            match body.find("-->") {
                Some(end) => rest = &body[end + 3..],
                None => rest = "",
            }
            continue;
        }
        if rest.starts_with('<')
            && let Some(end) = rest.find('>')
            && allowed_tag(&rest[..=end])
        {
            out.push(Event::InlineHtml(rest[..=end].trim().to_ascii_lowercase().into()));
            rest = &rest[end + 1..];
            continue;
        }
        let next = rest[1..].find('<').map(|i| i + 1).unwrap_or(rest.len());
        let text = &rest[..next];
        if !text.trim().is_empty() || !out.is_empty() {
            out.push(Event::Text(text.to_string().into()));
        }
        rest = &rest[next..];
    }
    out
}

/// Render the card Markdown to HTML for the preview pane.
pub fn render_markdown(md: &str) -> String {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_GFM);
    let mut events: Vec<Event> = Vec::new();
    let mut skip_link_end: Vec<bool> = Vec::new();
    for ev in Parser::new_ext(md, opts) {
        match ev {
            Event::SoftBreak => events.push(Event::HardBreak),
            Event::Html(raw) | Event::InlineHtml(raw) => events.extend(html_events(raw)),
            Event::Start(Tag::Link { link_type, dest_url, title, id }) => {
                let ok = safe_url(&dest_url);
                skip_link_end.push(!ok);
                if ok {
                    events.push(Event::Start(Tag::Link { link_type, dest_url, title, id }));
                }
            }
            Event::End(pulldown_cmark::TagEnd::Link) => {
                if !skip_link_end.pop().unwrap_or(false) {
                    events.push(Event::End(pulldown_cmark::TagEnd::Link));
                }
            }
            Event::Start(Tag::BlockQuote(Some(kind))) => {
                events.push(Event::Start(Tag::BlockQuote(Some(kind))));
                let (icon, title) = alert_title(kind);
                events.push(Event::InlineHtml(
                    format!(
                        "<p class=\"markdown-alert-title\"><svg class=\"ic gi\" aria-hidden=\"true\"><use href=\"#{icon}\"></use></svg>{title}</p>"
                    )
                    .into(),
                ));
            }
            // No images in the app: show the alt text instead.
            Event::Start(Tag::Image { .. }) | Event::End(pulldown_cmark::TagEnd::Image) => {}
            other => events.push(other),
        }
    }
    let mut out = String::new();
    html::push_html(&mut out, events.into_iter());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_sub_and_drops_comments() {
        let h = render_markdown("<!-- awaito:handoff-card v=1 sha=abc -->\n### Title\n\n<sub>Drafted by Awaito</sub>");
        assert!(!h.contains("awaito:handoff-card"), "{h}");
        assert!(h.contains("<h3>Title</h3>"), "{h}");
        assert!(h.contains("<sub>Drafted by Awaito</sub>"), "{h}");
    }

    #[test]
    fn escapes_other_html() {
        let h = render_markdown("Hi <script>alert(1)</script> <img src=x onerror=alert(1)>\n\n<div onclick=x>block</div>");
        assert!(!h.contains("<script"), "{h}");
        assert!(!h.contains("<img"), "{h}");
        assert!(!h.contains("<div"), "{h}");
        assert!(h.contains("&lt;script&gt;"), "{h}");
    }

    #[test]
    fn details_tags_kept_only_bare() {
        let h = render_markdown("<details open onclick=x>\n<summary>s</summary>\n\nbody\n\n</details>");
        assert!(!h.contains("<details open"), "{h}");
        assert!(h.contains("&lt;details open"), "{h}");
        assert!(h.contains("<summary>s</summary>"), "{h}");
    }

    #[test]
    fn soft_breaks_become_line_breaks() {
        let h = render_markdown("**State:** Draft\n**Waiting on:** Unassigned");
        assert!(h.contains("<br />"), "{h}");
    }

    #[test]
    fn unsafe_links_lose_their_target() {
        let h = render_markdown("[ok](https://github.com/a/b/pull/1) [bad](javascript:alert(1))");
        assert!(h.contains("href=\"https://github.com/a/b/pull/1\""), "{h}");
        assert!(!h.contains("javascript"), "{h}");
        assert!(h.contains("bad"), "{h}");
    }

    #[test]
    fn renders_a_real_card() {
        let data = awaito_card::types::HandoffCardData {
            state: "In review".into(),
            commit_sha: "a1b2c3d4e5f6a7b8c9d0a1b2c3d4e5f6a7b8c9d0".into(),
            short_sha: "a1b2c3d".into(),
            branch: "feat/x".into(),
            drafted_at: "2026-12-04T15:00:00Z".into(),
            what_changed: vec!["Add rate limit".into()],
            ..Default::default()
        };
        let h = render_markdown(&awaito_card::render_card(&data, None));
        assert!(h.contains("<h3>Awaito handoff card</h3>"), "{h}");
        assert!(h.contains("<blockquote class=\"markdown-alert-warning\">"), "{h}");
        assert!(h.contains("<use href=\"#i-alert\"></use></svg>Warning</p>"), "{h}");
        assert!(h.contains("<table>"), "{h}");
        assert!(h.contains("<details>"), "{h}");
        assert!(h.contains("<summary><b>Agent says (not proof)</b>: 0 claims</summary>"), "{h}");
        assert!(h.contains("<li>Add rate limit</li>"), "{h}");
        assert!(h.contains("<sub>"), "{h}");
        assert!(!h.contains("&lt;!--"), "{h}");
        assert!(!h.contains("&lt;sub"), "{h}");
    }
}
