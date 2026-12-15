//! Accessible HTML rendering (WCAG 2.2 AA, spec §3).
//!
//! - Semantic landmarks/headings/labels; real <button>s only (no div-buttons,
//!   no drag-and-drop) — 1.3.1, 2.5.7
//! - Skip link (2.4.1); descriptive <title> (2.4.2); ordered headings (2.4.6)
//! - Status is text+symbol, never colour alone (1.4.1)
//! - Every input has a visible <label for> (3.3.2); groups use
//!   <fieldset>/<legend> (1.3.1)
//! - Targets >= 40px (well over the 24px minimum of 2.5.8)
//! - Contrast: ink #111827 on white (~16:1), muted #374151 (~10:1),
//!   link #0057b8 (~6:1), focus ring 3px #005fcc (1.4.3, 1.4.11, 2.4.7)
//! - aria-live="polite" region (4.1.3) updated only on stage/budget
//!   milestones, throttled client-side; HTMX swaps never steal focus
//!   (focus is restored to the triggering control after settle).

use std::collections::HashMap;

use factory_domain::{
    Agent, AgentExperience, ChatMessage, DesignKind, EstimationType, PmLogKind, PmLogMessage,
    Priority, Project, PromptVersion, ReleaseStage, RunEvent, Stage, Ticket, EXPERIENCE_CHAR_BUDGET,
};
use factory_router::AccountView;

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Render the markdown subset LLMs actually emit in chat (paragraphs,
/// bold/italic, inline code, fenced code, lists, blockquotes,
/// headings, links) to safe HTML for bubbles. Every text segment is
/// escaped before formatting is applied, so chat content can never
/// inject markup; links only allow http(s), mailto, and relative
/// targets. Plain text without markers renders as plain paragraphs.
pub fn md(raw: &str) -> String {
    md_blocks(raw, 0)
}

fn md_flush_para(out: &mut String, para: &mut Vec<String>) {
    if !para.is_empty() {
        out.push_str(&format!("<p>{}</p>", para.join("<br>")));
        para.clear();
    }
}

fn md_flush_list(out: &mut String, list: &mut Option<(bool, Vec<String>)>) {
    if let Some((ordered, items)) = list.take() {
        let tag = if ordered { "ol" } else { "ul" };
        out.push_str(&format!("<{tag}>"));
        for item in &items {
            out.push_str(item);
        }
        out.push_str(&format!("</{tag}>"));
    }
}

fn md_flush_quote(out: &mut String, quote: &mut Vec<String>, depth: usize) {
    if !quote.is_empty() {
        let inner = md_blocks(&quote.join("\n"), depth + 1);
        out.push_str(&format!("<blockquote>{inner}</blockquote>"));
        quote.clear();
    }
}

fn md_blocks(raw: &str, depth: usize) -> String {
    let mut out = String::new();
    let mut para: Vec<String> = Vec::new();
    let mut list: Option<(bool, Vec<String>)> = None;
    let mut quote: Vec<String> = Vec::new();
    let mut fence: Option<Vec<String>> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if fence.is_some() {
            if trimmed.starts_with("```") {
                let code = fence.take().unwrap();
                out.push_str(&format!("<pre><code>{}</code></pre>", esc(&code.join("\n"))));
            } else {
                fence.as_mut().unwrap().push(line.to_string());
            }
            continue;
        }
        if trimmed.starts_with("```") {
            md_flush_para(&mut out, &mut para);
            md_flush_list(&mut out, &mut list);
            md_flush_quote(&mut out, &mut quote, depth);
            fence = Some(Vec::new());
            continue;
        }
        if trimmed.is_empty() {
            md_flush_para(&mut out, &mut para);
            md_flush_list(&mut out, &mut list);
            md_flush_quote(&mut out, &mut quote, depth);
            continue;
        }
        if let Some((level, text)) = md_heading(line) {
            md_flush_para(&mut out, &mut para);
            md_flush_list(&mut out, &mut list);
            md_flush_quote(&mut out, &mut quote, depth);
            let tag = match level {
                1 | 2 => "h3",
                3 => "h4",
                4 | 5 => "h5",
                _ => "h6",
            };
            out.push_str(&format!("<{tag}>{}</{tag}>", md_inline(&esc(text))));
            continue;
        }
        if md_is_hr(trimmed) {
            md_flush_para(&mut out, &mut para);
            md_flush_list(&mut out, &mut list);
            md_flush_quote(&mut out, &mut quote, depth);
            out.push_str("<hr>");
            continue;
        }
        if depth < 5 {
            if let Some(rest) = line.trim_start().strip_prefix('>') {
                md_flush_para(&mut out, &mut para);
                md_flush_list(&mut out, &mut list);
                quote.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
                continue;
            }
        }
        if let Some(item) = md_ul_item(line) {
            md_flush_para(&mut out, &mut para);
            md_flush_quote(&mut out, &mut quote, depth);
            if matches!(&list, Some((true, _))) {
                md_flush_list(&mut out, &mut list);
            }
            let html = format!("<li>{}</li>", md_inline(&esc(item)));
            match &mut list {
                Some((false, items)) => items.push(html),
                _ => list = Some((false, vec![html])),
            }
            continue;
        }
        if let Some(item) = md_ol_item(line) {
            md_flush_para(&mut out, &mut para);
            md_flush_quote(&mut out, &mut quote, depth);
            if matches!(&list, Some((false, _))) {
                md_flush_list(&mut out, &mut list);
            }
            let html = format!("<li>{}</li>", md_inline(&esc(item)));
            match &mut list {
                Some((true, items)) => items.push(html),
                _ => list = Some((true, vec![html])),
            }
            continue;
        }
        md_flush_list(&mut out, &mut list);
        md_flush_quote(&mut out, &mut quote, depth);
        para.push(md_inline(&esc(trimmed)));
    }
    if let Some(code) = fence {
        out.push_str(&format!("<pre><code>{}</code></pre>", esc(&code.join("\n"))));
    }
    md_flush_para(&mut out, &mut para);
    md_flush_list(&mut out, &mut list);
    md_flush_quote(&mut out, &mut quote, depth);
    out
}

fn md_heading(line: &str) -> Option<(usize, &str)> {
    let t = line.trim_start();
    let level = t.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&level) && t[level..].starts_with(' ') {
        Some((level, t[level..].trim()))
    } else {
        None
    }
}

fn md_is_hr(trimmed: &str) -> bool {
    let v: Vec<char> = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    v.len() >= 3 && matches!(v[0], '-' | '*' | '_') && v.iter().all(|&c| c == v[0])
}

fn md_ul_item(line: &str) -> Option<&str> {
    let t = line.trim_start();
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(marker) {
            return Some(rest.trim());
        }
    }
    None
}

fn md_ol_item(line: &str) -> Option<&str> {
    let t = line.trim_start();
    let digits: usize = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 || digits > 9 {
        return None;
    }
    let rest = &t[digits..];
    if (rest.starts_with(". ") || rest.starts_with(") ")) && rest.len() > 2 {
        Some(rest[2..].trim())
    } else {
        None
    }
}

/// Inline formatting on already-escaped text: code spans and links
/// are placeholdered first so emphasis markers inside them are
/// never reinterpreted.
fn md_inline(escaped: &str) -> String {
    let chars: Vec<char> = escaped.chars().collect();
    let mut codes: Vec<String> = Vec::new();
    let mut links: Vec<String> = Vec::new();
    let mut s = String::with_capacity(escaped.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != '`' && chars[j] != '\n' {
                j += 1;
            }
            if j < chars.len() && chars[j] == '`' && j > i + 1 {
                codes.push(chars[i + 1..j].iter().collect());
                s.push_str(&format!("\u{E000}{}\u{E001}", codes.len() - 1));
                i = j + 1;
                continue;
            }
        } else if c == '[' {
            if let Some((text, url, next)) = md_parse_link(&chars, i) {
                if md_link_url_ok(&url) {
                    links.push(format!("<a href=\"{}\">{}</a>", url, md_emphasis(&text)));
                    s.push_str(&format!("\u{E000}L{}\u{E001}", links.len() - 1));
                    i = next;
                    continue;
                }
            }
        }
        s.push(c);
        i += 1;
    }
    let mut s = md_emphasis(&s);
    for (n, code) in codes.iter().enumerate() {
        s = s.replace(&format!("\u{E000}{n}\u{E001}"), &format!("<code>{code}</code>"));
    }
    for (n, html) in links.iter().enumerate() {
        s = s.replace(&format!("\u{E000}L{n}\u{E001}"), html);
    }
    s
}

fn md_parse_link(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    let mut j = start + 1;
    while j < chars.len() && chars[j] != ']' && chars[j] != '\n' {
        j += 1;
    }
    if j >= chars.len() || chars[j] != ']' || j == start + 1 {
        return None;
    }
    if j + 1 >= chars.len() || chars[j + 1] != '(' {
        return None;
    }
    let mut k = j + 2;
    while k < chars.len() && chars[k] != ')' && chars[k] != '\n' {
        k += 1;
    }
    if k >= chars.len() || chars[k] != ')' {
        return None;
    }
    let text: String = chars[start + 1..j].iter().collect();
    let url: String = chars[j + 2..k].iter().collect::<String>().trim().to_string();
    if url.chars().any(|c| c.is_whitespace()) {
        return None;
    }
    Some((text, url, k + 1))
}

fn md_link_url_ok(url: &str) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_control()) {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || url.starts_with('/')
        || url.starts_with('#')
}

fn md_emphasis(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        let pair: Option<(&str, &str)> =
            if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*' {
                Some(("**", "strong"))
            } else if chars[i] == '~' && i + 1 < chars.len() && chars[i + 1] == '~' {
                Some(("~~", "del"))
            } else {
                None
            };
        if let Some((marker, tag)) = pair {
            let mlen = marker.len();
            if let Some(j) = md_find_pair(&chars, i + mlen, marker) {
                let inner: String = chars[i + mlen..j].iter().collect();
                if !inner.is_empty() && !inner.starts_with(' ') && !inner.ends_with(' ') {
                    out.push_str(&format!("<{tag}>{}</{tag}>", md_emphasis(&inner)));
                    i = j + mlen;
                    continue;
                }
            }
        } else if chars[i] == '*' {
            if let Some(j) = md_find_italic_close(&chars, i + 1) {
                let inner: String = chars[i + 1..j].iter().collect();
                if !inner.is_empty() && !inner.starts_with(' ') && !inner.ends_with(' ') {
                    out.push_str(&format!("<em>{}</em>", md_emphasis(&inner)));
                    i = j + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn md_find_pair(chars: &[char], from: usize, marker: &str) -> Option<usize> {
    let m: Vec<char> = marker.chars().collect();
    let mut i = from;
    while i + m.len() <= chars.len() {
        if chars[i..i + m.len()] == m[..] {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn md_find_italic_close(chars: &[char], from: usize) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        if chars[i] == '\n' {
            return None;
        }
        if chars[i] == '*' {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub const CSS: &str = r##"
/* agent-factory — night-shift dispatch theme.
   Tokens first, then base, chrome, board, chat, data, overlays.
   Colour is never the only carrier of state: chips/pills always pair
   colour with text. Focus ring is amber at >3:1 on every surface. */
:root{
  color-scheme:dark;
  --bg:#10141B; --bg-deep:#0B0F16;
  --panel:#161D27; --panel-2:#1D2735; --raised:#232F42;
  --ink:#EAF0F7; --dim:#A9BACD; --faint:#8296AC;
  --line:#2B3A4D; --line-strong:#3A4C64;
  --accent:#E8A33C; --accent-ink:#251703; --accent-tint:#2A2010;
  --link:#8FC0F0; --focus:#F2B85C;
  --ok:#57BD8B; --ok-tint:#122A1F;
  --bad:#F08375; --bad-tint:#2E1A16;
  --warn:#E8A33C; --warn-tint:#2A2010;
  --font-display:"Iowan Old Style","Palatino Linotype",Palatino,Georgia,"Times New Roman",serif;
  --font-sans:system-ui,-apple-system,"Segoe UI",Roboto,"Helvetica Neue",Arial,sans-serif;
  --font-mono:ui-monospace,"Cascadia Mono","SF Mono",SFMono-Regular,Menlo,Consolas,"Liberation Mono",monospace;
}
*{box-sizing:border-box}
html{scrollbar-color:#2E3D52 #10141B}
body{margin:0;font-family:var(--font-sans);font-size:1rem;line-height:1.55;color:var(--ink);background:var(--bg);display:flex;flex-direction:column;min-height:100vh}
::selection{background:#7A5514;color:#FFF3D6}
.skip-link{position:absolute;left:-9999px;top:auto;width:1px;height:1px;overflow:hidden}
.skip-link:focus{position:static;width:auto;height:auto;padding:.75rem 1rem;background:var(--accent);color:var(--accent-ink);display:inline-block;font-weight:700}
header.site{background:var(--panel);color:var(--ink);padding:.7rem 1rem;border-bottom:1px solid var(--line)}
header.site .bar{max-width:88rem;margin:0 auto;display:flex;flex-wrap:wrap;gap:1rem;align-items:center}
header.site .brand{font-family:var(--font-display);font-weight:700;font-size:1.3rem;letter-spacing:.01em;color:var(--ink);text-decoration:none}
header.site .brand::before{content:"";display:inline-block;width:.55rem;height:.55rem;background:var(--accent);border-radius:2px;margin-right:.65rem;vertical-align:.12em;box-shadow:inset 0 0 0 2px rgba(0,0,0,.28)}
nav.primary{display:flex;gap:.25rem;flex-wrap:wrap}
nav.primary a{color:var(--dim);text-decoration:none;padding:.5rem .8rem;border-radius:6px;min-height:2.5rem;display:inline-flex;align-items:center}
nav.primary a:hover{color:var(--ink);background:var(--panel-2)}
nav.primary a[aria-current="page"]{background:var(--panel-2);color:var(--ink);font-weight:600;box-shadow:inset 0 -3px 0 var(--accent)}
main{max-width:88rem;width:100%;margin:0 auto;padding:1.25rem 1rem;flex:1;display:flex;flex-direction:column;min-height:0}
h1{font-family:var(--font-display);font-size:1.75rem;line-height:1.2;font-weight:600;letter-spacing:-.01em;margin:.5rem 0 1rem}
h2{font-size:1.3rem;line-height:1.3;font-weight:650;margin:1.75rem 0 .75rem;padding-bottom:.35rem;border-bottom:1px solid var(--line)}
h3{font-size:1.05rem;font-weight:650;margin:.9rem 0 .3rem}
a{color:var(--link)}
a:hover{color:#B9D9FA}
a:focus-visible,button:focus-visible,input:focus-visible,select:focus-visible,textarea:focus-visible{outline:2px solid var(--focus);outline-offset:2px}
[tabindex]:focus-visible{outline:2px solid var(--focus);outline-offset:2px}
button{font:inherit;min-height:2.5rem;padding:.5rem 1rem;border:1px solid var(--line-strong);border-radius:6px;background:var(--panel-2);color:var(--ink);cursor:pointer;transition:background-color .12s ease}
button:hover{background:var(--raised)}
button.primary{background:var(--accent);border-color:var(--accent);color:var(--accent-ink);font-weight:650}
button.primary:hover{background:#F0B45C}
button.danger{border-color:var(--bad);color:var(--bad);background:transparent}
button.danger:hover{background:var(--bad-tint)}
button:disabled{opacity:.5;cursor:not-allowed}
input,select,textarea{font:inherit;min-height:2.5rem;padding:.5rem .65rem;border:1px solid var(--line-strong);border-radius:6px;background:var(--bg-deep);color:var(--ink);width:100%;max-width:32rem}
input::placeholder,textarea::placeholder{color:var(--faint)}
input:focus,select:focus,textarea:focus{border-color:var(--accent)}
label{display:block;font-weight:600;margin:.75rem 0 .25rem}
fieldset{border:1px solid var(--line-strong);border-radius:8px;margin:1rem 0;padding:.75rem 1rem}
legend{font-weight:600;padding:0 .35rem}
.radio-row label{display:inline-flex;align-items:center;gap:.35rem;font-weight:400;margin:.25rem 1rem .25rem 0;min-height:2.5rem}
.radio-row input{width:auto;min-height:auto;accent-color:var(--accent)}
.import-subdir{width:15rem;margin:0 .5rem 0 0}
.tref{font-family:var(--font-mono);font-size:.8em;font-weight:600;color:var(--accent);letter-spacing:.02em}
.release-strip{list-style:none;display:flex;flex-wrap:wrap;gap:.75rem;margin:.5rem 0 1rem;padding:0}
.release-strip .strip-step{flex:1 1 14rem;display:flex;flex-direction:column;gap:.35rem;background:var(--panel);border:1px solid var(--line);border-left:3px solid var(--line-strong);border-radius:8px;padding:.6rem .8rem}
.release-strip .strip-step:last-child{border-left-color:var(--ok)}
.release-strip .strip-step:nth-child(2){border-left-color:var(--accent)}
.dev-commits{list-style:none;margin:.4rem 0;padding:0;font-size:.9rem}
.dev-commits li{margin:.2rem 0}
.dev-commits code,.release-card code{font-family:var(--font-mono);font-size:.85em;color:var(--accent)}
.release-form{margin-top:.6rem}
.release-form input{max-width:30rem}
.release-card{margin-bottom:1rem}
.release-artifacts{list-style:none;margin:.3rem 0;padding:0}
.release-artifacts li{margin:.2rem 0}
.release-log{margin:.5rem 0 0}
.release-log pre{white-space:pre-wrap;overflow-wrap:anywhere;background:var(--bg-deep);border:1px solid var(--line);border-radius:6px;padding:.6rem .75rem;max-height:18rem;overflow:auto;font-size:.8rem}
.deploy-settings{margin:.75rem 0 0;border-top:1px solid var(--line);padding-top:.5rem}
.deploy-settings summary{cursor:pointer;font-weight:600;min-height:2.5rem;display:flex;align-items:center}
.deploy-grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(16rem,1fr));gap:.25rem 1rem;margin:.5rem 0}
.deploy-grid input{max-width:none}
.ticket-desc{white-space:pre-wrap;overflow-wrap:anywhere}
.board{display:grid;grid-template-columns:repeat(7,minmax(12rem,1fr));gap:.85rem;align-items:stretch;overflow-x:auto;flex:1;min-height:0;padding-bottom:.25rem}
.setup{border:1px solid var(--line-strong);border-left:3px solid var(--accent);background:var(--panel);border-radius:8px;padding:.85rem 1.1rem;margin:0}
.setup ol{margin:.35rem 0}
.setup li{margin:.3rem 0}
.board-wrap{display:flex;flex-direction:column;gap:1rem;flex:1;min-height:0}
.board-toolbar{display:flex;justify-content:space-between;align-items:center;gap:1rem;flex-wrap:wrap}
.board-toolbar h1{margin:0}
.column{background:var(--panel);border:1px solid var(--line);border-radius:8px;padding:0;display:flex;flex-direction:column;overflow-y:auto;min-height:0}
.column>h2{position:sticky;top:0;z-index:1;margin:0;font-size:1rem;font-weight:650;background:var(--panel);padding:.8rem .85rem .6rem;border-bottom:1px solid var(--line)}
.column>*:not(h2){margin:.75rem .75rem 0}
.column>*:last-child{margin-bottom:.75rem}
.card{background:var(--panel-2);border:1px solid var(--line);border-left:3px solid var(--line-strong);border-radius:6px;padding:.8rem .9rem;margin:0 0 .75rem}
.card h3{margin-top:0}
.card h3 a{color:var(--ink);text-decoration:none}
.card h3 a:hover{color:var(--link);text-decoration:underline}
.chip{display:inline-block;border:1px solid var(--line-strong);border-radius:999px;padding:.08rem .6rem;font-family:var(--font-mono);font-size:.75rem;font-weight:600;margin:.1rem .25rem .1rem 0;background:var(--panel);color:var(--ink)}
.chip-run{border-color:var(--accent);color:var(--accent);background:var(--accent-tint)}
.chip-block{border-color:var(--bad);color:var(--bad);background:var(--bad-tint)}
.chip-done{border-color:var(--ok);color:var(--ok);background:var(--ok-tint)}
.meta{color:var(--dim);font-size:.875rem}
table{border-collapse:collapse;width:100%;background:transparent}
caption{text-align:left;font-weight:650;padding:.6rem 0}
th,td{border:0;border-bottom:1px solid var(--line);padding:.55rem .6rem;text-align:left;vertical-align:top}
th{background:var(--panel);font-family:var(--font-mono);font-size:.78rem;font-weight:600;color:var(--dim)}
td{font-variant-numeric:tabular-nums}
.sr-only{position:absolute;width:1px;height:1px;padding:0;margin:-1px;overflow:hidden;clip:rect(0 0 0 0);white-space:nowrap;border:0}
.actions{display:flex;flex-wrap:wrap;gap:.5rem;margin:.75rem 0}
progress{width:100%;height:1.25rem;accent-color:var(--accent)}
ol.history li{margin:.35rem 0}
pre{background:var(--bg-deep);border:1px solid var(--line);border-radius:8px;padding:.8rem;font-family:var(--font-mono);font-size:.85rem;overflow:auto}
dialog{background:var(--panel-2);color:var(--ink);border:1px solid var(--line-strong);border-radius:10px;padding:1.25rem;width:min(34rem,calc(100vw - 2rem));max-height:calc(100vh - 4rem);overflow-y:auto}
dialog:not([open]){display:none!important}
dialog::backdrop{background:rgba(4,6,10,.72)}
.chat{display:flex;flex-direction:column;gap:.75rem;margin:1rem 0;max-width:48rem}
.bb-sub{border:1px solid var(--line-strong);background:var(--panel);width:100%}
.bb-sub summary{min-height:2.5rem;display:flex;align-items:center;cursor:pointer;font-weight:650}
.bb dl{display:grid;grid-template-columns:auto 1fr;gap:.15rem .75rem;margin:.5rem 0}
.bb dt{font-weight:650}
.bb dd{margin:0;min-width:0}
.chat img{max-width:min(32rem,100%);height:auto;display:block;margin-top:.5rem;border:1px solid var(--line);border-radius:8px;background:var(--panel)}
.chat .bb p{white-space:pre-wrap;overflow-wrap:anywhere}
.triage-row{display:flex;flex-wrap:wrap;gap:.5rem;align-items:end;margin:.5rem 0 1rem}
.triage-row label{margin:0}
.triage-row select,.triage-row input{max-width:13rem}
.bb{border:1px solid var(--line);border-radius:8px;padding:.8rem 1rem;background:var(--panel-2)}
.bb-pm{border:none;background:transparent;align-self:flex-start;width:100%;padding-left:.25rem;padding-right:.25rem}
.bb-you{border-color:#6B4E1E;background:var(--accent-tint);align-self:flex-end;width:fit-content;max-width:90%}
.bb-who{font-family:var(--font-mono);font-size:.78rem;font-weight:600;color:var(--dim);margin:0 0 .3rem}
.bb p{margin:.25rem 0}
.bb ul,.bb ol{margin:.35rem 0;padding-left:1.35rem}
.bb li{margin:.1rem 0}
.bb pre{background:var(--bg-deep);border:1px solid var(--line);border-radius:6px;padding:.55rem .75rem;overflow-x:auto;margin:.45rem 0}
.bb code{font-family:var(--font-mono);font-size:.85em;background:var(--panel-2);border:1px solid var(--line);border-radius:4px;padding:.08em .35em}
.bb pre code{background:none;border:none;padding:0;font-size:.85rem}
.bb blockquote{border-left:3px solid var(--line-strong);margin:.45rem 0;padding:.05rem 0 .05rem .8rem;color:var(--dim)}
.bb blockquote p{margin:.2rem 0}
.bb h3,.bb h4,.bb h5,.bb h6{font-size:1.02rem;line-height:1.3;margin:.55rem 0 .3rem;border-bottom:none;padding-bottom:0}
.bb hr{border:none;border-top:1px solid var(--line);margin:.6rem 0}
.bb a{color:var(--link)}
a.btn-primary{display:inline-flex;align-items:center;background:var(--accent);border:1px solid var(--accent);color:var(--accent-ink);text-decoration:none;font-weight:650;min-height:2.5rem;padding:.5rem 1rem;border-radius:6px}
a.btn-primary:hover{background:#F0B45C;color:var(--accent-ink)}
dialog h2{margin-top:0}
.topbar-form{display:flex;align-items:center;gap:.5rem;margin-left:auto}
.topbar-form label{color:var(--dim);margin:0}
.topbar-form select{width:auto;max-width:14rem;background:var(--bg-deep);color:var(--ink);border-color:var(--line-strong)}
.pm-shell{display:flex;flex-direction:column;flex:1;min-height:0;min-width:0;gap:.5rem}
body:has(.pm-shell){height:100vh;overflow:hidden}
.pm-layout{display:flex;gap:1rem;flex:1;min-height:0;align-items:stretch}
.pm-side{width:16rem;flex:none;overflow-y:auto;min-height:0;border-left:1px solid var(--line);padding-left:1rem}
.pm-side ul{list-style:none;margin:0;padding:0}
.pm-side li{margin:.5rem 0}
.pm-side a{color:var(--ink);text-decoration:none}
.pm-side a:hover{color:var(--link);text-decoration:underline}
@media (max-width:56rem){.pm-layout{flex-direction:column}.pm-side{width:100%;border-left:none;border-top:1px solid var(--line);max-height:30vh;padding:.5rem 0 0}}
.chat-scroll{flex:1;min-height:0;overflow-y:auto;padding:.25rem .25rem 1rem}
.chat-scroll>.chat{margin:.5rem auto}
.chat.tight{max-height:55vh;overflow-y:auto;padding-right:.25rem}
.composer{border:1px solid var(--line-strong);border-radius:1.75rem;padding:.625rem .625rem .5rem .9rem;background:var(--panel);max-width:48rem;width:100%;margin:0 auto;box-shadow:0 10px 32px rgba(0,0,0,.35)}
.composer:focus-within{border-color:var(--accent);outline:2px solid var(--focus);outline-offset:2px}
.composer textarea{border:none;background:transparent;max-width:none;width:100%;resize:none;min-height:2.5rem;max-height:10rem;padding:.125rem .25rem 0 0;line-height:1.5;overflow-y:auto}
.composer textarea:focus-visible{outline:none}
.draft-actions{overflow-y:auto;max-height:55vh}
.composer-row{display:flex;align-items:center;gap:.375rem;margin-top:.25rem}
.composer-row input[type="file"]{display:none}
.composer-row label{margin:0}
.image-attach-btn{width:2.25rem;height:2.25rem;min-height:2.25rem;border-radius:999px;display:inline-flex;align-items:center;justify-content:center;color:var(--dim);cursor:pointer;flex:none;padding:0;background:transparent;border-color:transparent}
.image-attach-btn:hover{background:var(--panel-2);color:var(--ink)}
.image-attach-btn:focus-visible{outline:2px solid var(--focus);outline-offset:2px}
.send-btn{margin-left:auto;width:2.25rem;height:2.25rem;min-height:2.25rem;padding:0;border-radius:999px;border:1px solid var(--accent);background:var(--accent);color:var(--accent-ink);display:inline-flex;align-items:center;justify-content:center;flex:none}
.send-btn:hover{background:#F0B45C}
.send-btn:disabled{opacity:.3;cursor:default;background:var(--accent)}
.send-btn:disabled:hover{background:var(--accent)}
.image-preview:empty{display:none}
.image-preview{display:flex;gap:.5rem;padding:0 .25rem .5rem 0}
.preview-chip{position:relative;width:3.5rem;height:3.5rem;flex:none}
.preview-chip img{width:100%;height:100%;object-fit:cover;border-radius:8px;border:1px solid var(--line);display:block}
.preview-remove{position:absolute;top:-.45rem;right:-.45rem;width:1.3rem;height:1.3rem;min-height:1.3rem;padding:0;border-radius:999px;border:1px solid var(--line-strong);background:var(--panel-2);color:var(--ink);font-size:.8rem;line-height:1;display:inline-flex;align-items:center;justify-content:center;box-shadow:0 1px 3px rgba(0,0,0,.4)}
.preview-remove:hover{background:var(--raised)}
.composer .meta{margin:.5rem 0 0}
.composer-help{text-align:center;font-size:.75rem;color:var(--faint);margin:.5rem auto 0;max-width:48rem}
.error{color:var(--bad);font-weight:650}
.ticket-preview{background:var(--panel);border:1px solid var(--line-strong);border-radius:8px;padding:1rem 1.1rem}
@media (prefers-reduced-motion:reduce){*{transition:none!important;scroll-behavior:auto!important}}
@media (max-width:40rem){main{padding:.75rem}}

"##;

pub const PAGE_JS: &str = r##"
(function(){
  var lastId=null;
  document.addEventListener('focusin',function(e){ if(e.target&&e.target.id) lastId=e.target.id; });
  document.addEventListener('htmx:afterSettle',function(){
    if(document.activeElement===document.body&&lastId){
      var el=document.getElementById(lastId);
      if(el) el.focus({preventScroll:true});
    }
  });
  var live=document.getElementById('live-status');
  var lastAt=0,pending=null;
  function announce(msg){
    var now=Date.now();
    if(now-lastAt<3000){ pending=msg; return; }
    lastAt=now;
    live.textContent='';
    setTimeout(function(){ live.textContent=msg; },30);
  }
  setInterval(function(){ if(pending){ var p=pending; pending=null; announce(p); } },3000);
  try{
    var src=new EventSource('/events');
    src.onmessage=function(ev){
      try{
        var d=JSON.parse(ev.data);
        if(d.milestone) announce(d.message);
        var b=document.getElementById('board');
        if(b&&window.htmx) htmx.trigger(b,'refresh');
      }catch(e){}
    };
  }catch(e){}
  // Ticket intake lives on the PM chat page now (grill-before-create);
  // the board toolbar links there — no dialog wiring on this page.
  // Chat composers: Enter sends, Shift+Enter inserts a newline (the
  // visible Send button stays — Enter is a shortcut, never the only way).
  document.addEventListener('keydown',function(e){
    if(e.key!=='Enter'||e.shiftKey) return;
    var t=e.target;
    if(t&&t.classList&&t.classList.contains('chat-input')){
      var f=t.closest? t.closest('form') : null;
      if(f){ e.preventDefault(); f.requestSubmit(); }
    }
  });
  // Keep the conversation pinned to its latest message on load and
  // after HTMX swaps (the page itself never scrolls; the chat region
  // does). Focus restore on settle already avoids stealing focus.
  function pinChats(){
    document.querySelectorAll('.chat-scroll').forEach(function(el){ el.scrollTop=el.scrollHeight; });
  }
  document.addEventListener('DOMContentLoaded',pinChats);
  document.addEventListener('htmx:afterSwap',function(){ setTimeout(pinChats,0); setTimeout(syncComposers,0); });
  // ChatGPT-style composer behaviour (delegated, so HTMX-swapped
  // composers work too): textarea auto-grows, the round send button
  // enables only with text or an attachment, and a picked image shows
  // as a small removable thumbnail above the textarea.
  function syncComposer(form){
    if(!form) return;
    var ta=form.querySelector('.chat-input');
    var inp=form.querySelector('input[type="file"]');
    var btn=form.querySelector('.send-btn');
    if(ta){ ta.style.height='auto'; ta.style.height=Math.min(ta.scrollHeight,160)+'px'; }
    if(btn){
      var hasText=!!(ta&&ta.value.trim().length>0);
      var hasImg=!!(inp&&inp.files&&inp.files.length>0);
      btn.disabled=!(hasText||hasImg);
    }
  }
  function syncComposers(){ document.querySelectorAll('form.composer').forEach(syncComposer); }
  document.addEventListener('input',function(e){
    var t=e.target;
    if(t&&t.classList&&t.classList.contains('chat-input')) syncComposer(t.closest?t.closest('form'):null);
  });
  document.addEventListener('change',function(e){
    var inp=e.target;
    if(!inp||inp.tagName!=='INPUT'||inp.type!=='file') return;
    var form=inp.closest?inp.closest('form'):null;
    var prev=document.getElementById(inp.id+'-preview');
    if(prev){
      prev.innerHTML='';
      var f=inp.files&&inp.files[0];
      if(f){
        var chip=document.createElement('span'); chip.className='preview-chip';
        var img=document.createElement('img');
        var url=URL.createObjectURL(f);
        img.src=url; img.alt='';
        img.onload=function(){ URL.revokeObjectURL(url); };
        var rm=document.createElement('button');
        rm.type='button'; rm.className='preview-remove';
        rm.setAttribute('aria-label','Remove attached image');
        rm.textContent='×';
        rm.addEventListener('click',function(){
          inp.value=''; prev.innerHTML=''; syncComposer(form);
        });
        chip.appendChild(img); chip.appendChild(rm);
        prev.appendChild(chip);
      }
    }
    syncComposer(form);
  });
  document.addEventListener('DOMContentLoaded',syncComposers);
  pinChats();
  syncComposers();
})();
"##;

fn nav_link(href: &str, label: &str, current: &str) -> String {
    let cur = if current == href { r##" aria-current="page""## } else { "" };
    format!(r##"<a href="{href}"{cur}>{label}</a>"##)
}

/// Global shell context: the project roster + the currently selected
/// project (cookie-backed, see `ui_set_project`). The picker lives in
/// the topbar on every page, so the Board, PM chat, etc. all work in
/// the context of one project — the chat itself never asks again.
#[derive(Clone, Debug, Default)]
pub struct ShellContext {
    pub projects: Vec<Project>,
    pub current_project_id: Option<String>,
}

/// Acronym ref prefix ("LD") for one project in the shell, "" when unknown.
pub fn ref_prefix_for_project(shell: &ShellContext, project_id: &str) -> String {
    shell
        .projects
        .iter()
        .find(|p| p.id == project_id)
        .map(|p| factory_domain::project_ref_prefix(&p.name))
        .unwrap_or_default()
}

fn project_picker(shell: &ShellContext, next: &str) -> String {
    if shell.projects.is_empty() {
        return String::new();
    }
    let mut opts = String::new();
    for p in &shell.projects {
        let sel = if Some(&p.id) == shell.current_project_id.as_ref() { " selected" } else { "" };
        opts.push_str(&format!(
            r##"<option value="{}"{sel}>{}</option>"##,
            esc(&p.id),
            esc(&p.name)
        ));
    }
    format!(
        r##"<form class="topbar-form" method="post" action="/ui/project"><label for="topbar-project">Project</label><select id="topbar-project" name="project" onchange="this.form.submit()">{opts}</select><input type="hidden" name="next" value="{next}"></form>"##,
        opts = opts,
        next = esc(next),
    )
}

pub fn page(title: &str, current: &str, next: &str, body: &str, shell: &ShellContext) -> String {
    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{} · agent-factory</title>
<link rel="stylesheet" href="/static/app.css">
<script src="/static/htmx.min.js" defer></script>
</head>
<body>
<a class="skip-link" href="#main">Skip to main content</a>
<header class="site">
  <div class="bar">
    <a class="brand" href="/">agent-factory</a>
    <nav class="primary" aria-label="Primary">
      {}{}{}{}{}{}
    </nav>
    {}
  </div>
</header>
<main id="main" tabindex="-1">
<p id="live-status" class="sr-only" role="status" aria-live="polite"></p>
{}
</main>
<script>{}</script>
</body>
</html>"##,
        esc(title),
        nav_link("/pm", "PM chat", current),
        nav_link("/", "Board", current),
        nav_link("/deployments", "Deployments", current),
        nav_link("/agents", "Agents", current),
        nav_link("/router", "Router", current),
        nav_link("/projects", "Projects", current),
        project_picker(shell, next),
        body,
        PAGE_JS,
    )
}

pub fn stage_info(stage: &Stage) -> (&'static str, &'static str) {
    // (symbol, human label) — status is never colour-alone (1.4.1).
    match stage {
        Stage::Intake => ("○", "Intake"),
        Stage::NeedsGrilling => ("○", "Needs grilling"),
        Stage::DesignPending => ("○", "Design pending"),
        Stage::DesignReview => ("◐", "Design review — needs you"),
        Stage::Ready => ("▶", "Ready"),
        Stage::Dev => ("●", "Dev running"),
        Stage::Qa => ("●", "QA running"),
        Stage::FixLoop => ("●", "Fix round running"),
        Stage::HumanReview => ("◐", "Human review"),
        Stage::Done => ("✓", "Done"),
        Stage::Blocked => ("▲", "Blocked"),
    }
}

pub fn stage_chip(stage: &Stage) -> String {
    let (sym, label) = stage_info(stage);
    let cls = match stage {
        Stage::Dev | Stage::Qa | Stage::FixLoop => "chip chip-run",
        Stage::Blocked => "chip chip-block",
        Stage::Done => "chip chip-done",
        _ => "chip",
    };
    format!(r##"<span class="{cls}"><span aria-hidden="true">{sym}</span> {label}</span>"##)
}

pub fn size_label(size: u32, estimation_type: EstimationType) -> String {
    match estimation_type {
        EstimationType::TShirt => factory_domain::fibonacci_to_tshirt(size).to_string(),
        EstimationType::Fibonacci => size.to_string(),
    }
}

pub fn priority_label(p: &Priority) -> &'static str {
    match p {
        Priority::Low => "Low",
        Priority::Normal => "Normal",
        Priority::High => "High",
        Priority::Urgent => "Urgent",
    }
}

fn board_column_name(col: &str) -> (&'static str, &'static str) {
    match col {
        "needs-you" => ("Needs you", "needs-you"),
        "ready" => ("Ready", "ready"),
        "working" => ("Agents working", "working"),
        "blocked" => ("Blocked", "blocked"),
        "stage" => ("Staging", "stage"),
        "production" => ("Production", "production"),
        _ => ("Done", "done"),
    }
}

/// Where finished tickets sit after Done: which release holds them, by
/// ticket ref. The board's last two columns read this, so "Done" means
/// "finished, not in a release yet", "Staging" means "in a preview a
/// human can look at", and "Production" means "live".
#[derive(Clone, Debug, Default)]
pub struct BoardReleases {
    /// ref (`LD-42`) → the release stage it currently sits in.
    pub by_ref: HashMap<String, ReleaseStage>,
}

impl BoardReleases {
    /// Release position for one ticket ref, if it is in a release.
    pub fn stage_of(&self, reference: &str) -> Option<ReleaseStage> {
        if reference.is_empty() {
            None
        } else {
            self.by_ref.get(reference).copied()
        }
    }

    /// A ticket whose release failed is back on the board as finished
    /// work: the release never shipped, so it is not "staging" or live.
    fn column_for(&self, reference: &str) -> &'static str {
        match self.stage_of(reference) {
            Some(ReleaseStage::Building)
            | Some(ReleaseStage::Preview)
            | Some(ReleaseStage::Promoting) => "stage",
            Some(ReleaseStage::Production) => "production",
            _ => "done",
        }
    }
}

pub struct CardInfo {
    pub latest_event: String,
    pub run_label: String,
    pub blocked_reason: String,
    pub paused: bool,
}

fn ticket_card(t: &Ticket, info: &CardInfo, ref_prefix: &str, estimation_type: EstimationType) -> String {
    let mut extra = String::new();
    if t.stage.is_run_stage() {
        extra.push_str(&format!(r##"<p class="meta">{}</p>"##, esc(&info.run_label)));
        if !info.latest_event.trim().is_empty() {
            extra.push_str(&format!(r##"<p class="meta">Latest: {}</p>"##, esc(&info.latest_event)));
        }
    }
    if t.stage == Stage::Blocked && !info.blocked_reason.trim().is_empty() {
        extra.push_str(&format!(r##"<p class="meta">Blocker: {}</p>"##, esc(&info.blocked_reason)));
    }
    if info.paused {
        extra.push_str(r##"<p class="meta"><span aria-hidden="true">⏸</span> Paused by you</p>"##);
    }
    // Who acts next (spec §3 grouping) — say it on the card, not just by column.
    let next = match t.stage {
        Stage::Intake | Stage::NeedsGrilling => "Next: open the ticket and answer the PM's grilling questions.",
        Stage::DesignPending => "Next: run the designer from the ticket page.",
        Stage::DesignReview => "Next: approve the design on the ticket page.",
        Stage::HumanReview => "Next: your approval is needed on the ticket page.",
        _ => "",
    };
    if !next.is_empty() {
        extra.push_str(&format!(r##"<p class="meta"><strong>{next}</strong></p>"##));
    }
    let tref = t.ticket_ref(ref_prefix);
    let tref_html = if tref.is_empty() {
        String::new()
    } else {
        format!(r##"<span class="tref">{}</span> "##, esc(&tref))
    };
    format!(
        r##"<article class="card">
<h3><a href="/tickets/{id}">{tref_html}{title}</a></h3>
<p>{chip} <span class="chip">Size {size}</span> <span class="chip">{prio}</span></p>
{extra}
</article>"##,
        id = t.id,
        tref_html = tref_html,
        title = esc(&t.title),
        chip = stage_chip(&t.stage),
        size = size_label(t.size, estimation_type.clone()),
        prio = priority_label(&t.priority),
        extra = extra,
    )
}

/// Group tickets by board column (who acts next, spec §3).
pub fn board_columns<'a>(
    tickets: &'a [Ticket],
    ref_prefix: &str,
    releases: &BoardReleases,
) -> Vec<(&'static str, &'static str, Vec<&'a Ticket>)> {
    let keys = ["needs-you", "ready", "working", "blocked", "done", "stage", "production"];
    keys.iter()
        .map(|k| {
            let (name, id) = board_column_name(k);
            let items: Vec<&Ticket> = tickets
                .iter()
                .filter(|t| match (*k, t.stage) {
                    ("needs-you", Stage::Intake)
                    | ("needs-you", Stage::NeedsGrilling)
                    | ("needs-you", Stage::DesignPending)
                    | ("needs-you", Stage::DesignReview)
                    | ("needs-you", Stage::HumanReview) => true,
                    ("ready", Stage::Ready) => true,
                    ("working", Stage::Dev) | ("working", Stage::Qa) | ("working", Stage::FixLoop) => true,
                    ("blocked", Stage::Blocked) => true,
                    // Finished work is split by what happened to it
                    // after Done: waiting, in a preview, or live.
                    ("done" | "stage" | "production", Stage::Done) => {
                        let reference = t.ticket_ref(ref_prefix);
                        releases.column_for(&reference) == *k
                    }
                    _ => false,
                })
                .collect();
            (name, id, items)
        })
        .collect()
}

fn empty_column_hint(id: &str) -> &'static str {
    match id {
        "needs-you" => "Nothing waiting on you. Tickets the PM is grilling you about, designs awaiting approval, and exception reviews appear here.",
        "ready" => "No tickets ready. Once you approve a grilled ticket (and its design, if any), it lands here and agents pick it up automatically.",
        "working" => "No agents working right now.",
        "blocked" => "Nothing blocked. Blocked tickets keep their worktree and branch here for you to resume, retry, or discard.",
        "stage" => "Nothing awaiting a preview decision. Tickets in a release appear here while the preview builds and while it waits for your promotion.",
        "production" => "Nothing live yet. Tickets whose release you promoted to production land here.",
        _ => "Nothing finished yet. Tickets that pass QA (and any exception gate) are merged and land here.",
    }
}

pub fn board_partial(
    tickets: &[Ticket],
    infos: &std::collections::HashMap<String, CardInfo>,
    ref_prefix: &str,
    estimation_type: EstimationType,
    releases: &BoardReleases,
) -> String {
    // outerHTML swap: the response re-renders the whole #board element.
    // (The default innerHTML swap nest a fresh #board inside the old one
    // on every refresh — a squeezed duplicate board box.)
    let mut html = String::from(r##"<div id="board" class="board" hx-get="/partials/board" hx-trigger="refresh, every 15s" hx-swap="outerHTML">"##);
    for (name, id, items) in board_columns(tickets, ref_prefix, releases) {
        html.push_str(&format!(
            r##"<section class="column" aria-labelledby="col-{id}"><h2 id="col-{id}">{name} <span class="chip">{count}</span></h2>"##,
            count = items.len()
        ));
        if items.is_empty() {
            html.push_str(&format!(r##"<p class="meta">{}</p>"##, empty_column_hint(id)));
        }
        for t in &items {
            let empty = CardInfo { latest_event: String::new(), run_label: String::new(), blocked_reason: String::new(), paused: false };
            let info = infos.get(&t.id).unwrap_or(&empty);
            html.push_str(&ticket_card(t, info, ref_prefix, estimation_type.clone()));
        }
        html.push_str("</section>");
    }
    html.push_str("</div>");
    html
}

fn radio_group(name: &str, legend: &str, options: &[(&str, &str)], checked: &str) -> String {
    let mut s = format!(r##"<fieldset><legend>{legend}</legend><div class="radio-row">"##);
    for (value, label) in options {
        let id = format!("{name}-{value}");
        let chk = if *value == checked { " checked" } else { "" };
        s.push_str(&format!(
            r##"<label for="{id}"><input type="radio" id="{id}" name="{name}" value="{value}"{chk}> {label}</label>"##
        ));
    }
    s.push_str("</div></fieldset>");
    s
}

// (Ticket intake used to be a board dialog that created the ticket
// first and grilled after. Intake now lives on the PM chat page below:
// grill-before-create, against an in-memory draft.)

/// Setup state for the board's "Getting started" strip: project/team
/// onboarding still to do (spec §4–§7). A provider account is not listed
/// here — without one the UI gates to /setup instead of showing the
/// board at all.
#[derive(Clone, Debug, Default)]
pub struct BoardSetup {
    pub has_project: bool,
    pub has_team: bool,
}

fn getting_started(setup: &BoardSetup) -> String {
    let mut items = String::new();
    if !setup.has_project {
        items.push_str(r##"<li><strong>Add a project.</strong> On the <a href="/projects">Projects page</a>, point the factory at a git clone. Adding a project sets up its team (Designer, Dev, QA, DevOps, HR agents — the PM is built in) and loads the repo's <code>.factory/profile.toml</code> when present.</li>"##);
    } else if !setup.has_team {
        items.push_str(r##"<li><strong>Set up your project team.</strong> On the <a href="/projects">Projects page</a>, choose “Set up project team” so the project has its Designer, Dev, QA, DevOps and HR agents.</li>"##);
    }
    if items.is_empty() {
        return String::new();
    }
    let tail = if setup.has_project {
        r##"<p class="meta">Then use the <strong>PM chat</strong> tab: the PM grills you <strong>before</strong> the ticket is created, you approve it (and any design), it becomes Ready, and agents take it from there.</p>"##
    } else {
        ""
    };
    format!(
        r##"<section class="setup" aria-labelledby="setup-h"><h2 id="setup-h">Getting started</h2><ol>{items}</ol>{tail}</section>"##
    )
}

pub fn board_page(
    tickets: &[Ticket],
    infos: &std::collections::HashMap<String, CardInfo>,
    setup: &BoardSetup,
    shell: &ShellContext,
    releases: &BoardReleases,
) -> String {
    let ref_prefix = shell
        .current_project_id
        .as_deref()
        .map(|pid| ref_prefix_for_project(shell, pid))
        .unwrap_or_default();
    let estimation_type = shell
        .current_project_id
        .as_deref()
        .and_then(|pid| shell.projects.iter().find(|p| p.id == pid))
        .map(|p| p.profile.estimation_type.clone())
        .unwrap_or_default();
    let body = format!(
        "<div class=\"board-wrap\"><div class=\"board-toolbar\"><h1 class=\"sr-only\">Board</h1></div>{setup}{board}</div>",
        setup = getting_started(setup),
        board = board_partial(tickets, infos, &ref_prefix, estimation_type, releases),
    );
    page("Board", "/", "/", &body, shell)
}

/// PM-chat grill-before-create (first tab): the human talks to the PM
/// here; questions are answered against an in-memory draft and the
/// ticket is only persisted — and only then appears on the Board —
/// once the PM checklist is met (or the PM approves a skip case).
#[derive(Clone, Debug, Default)]
pub struct PmChatData {
    pub error: Option<String>,
    pub projects: Vec<Project>,
    /// In-progress drafts awaiting answers: (draft id, ticket title).
    pub drafts: Vec<(String, String)>,
    pub draft: Option<PmDraftView>,
    /// The selected project's permanent PM log (persisted in redb).
    pub log_project_id: Option<String>,
    /// Display name of the log's project (falls back to its id).
    pub log_project_name: String,
    /// Completed turns of the permanent per-project PM log, oldest first.
    pub log: Vec<PmLogMessage>,
    /// Created tickets of the log's project (sidebar), newest first.
    pub tickets: Vec<Ticket>,
}

#[derive(Clone, Debug)]
pub struct PmDraftView {
    pub id: String,
    pub ticket: Ticket,
    pub project_name: String,
    pub estimation_type: EstimationType,
    pub history: Vec<crate::state::ChatTurn>,
    /// Checklist met and human hasn't pressed Back: render the ticket
    /// preview (Accept/Back) instead of the chat composer.
    pub show_preview: bool,
    /// Human pressed Back on the preview: chat mode even though the
    /// checklist is met (summary card offers "Review ticket").
    pub forced_chat: bool,
}

pub fn pm_chat_page(data: &PmChatData, shell: &ShellContext) -> String {
    page("PM chat", "/pm", "/pm", &pm_chat_main(data), shell)
}

pub fn pm_chat_main(data: &PmChatData) -> String {
    let banner = match &data.error {
        Some(e) if !e.trim().is_empty() => {
            format!(r##"<p role="alert" class="error">{}</p>"##, esc(e))
        }
        _ => String::new(),
    };
    // ChatGPT-shaped shell: title/summary pinned on top, the
    // conversation in its own internal scroll region (the page never
    // scrolls), composer pinned at the bottom. The project comes from
    // the topbar — the composer itself is just a chat box.
    let (top, bubbles, bottom, scroll_label) = match &data.draft {
        // Intro/help rides at the top of the scroll region so the
        // conversation itself gets the vertical space.
        None => (
            String::new(),
            format!("{}{}", pm_start_intro(data), pm_log_bubbles(data)),
            pm_start_composer(data),
            "Permanent PM conversation log",
        ),
        // Checklist met (and not forced back to chat): the chat swaps
        // to the ticket preview with Accept/Back — not before.
        Some(d) if d.show_preview => (
            pm_draft_summary(d),
            pm_draft_preview(d),
            pm_draft_bottom(d),
            "Ticket preview",
        ),
        Some(d) => (
            pm_draft_summary(d),
            format!("{}{}", pm_log_bubbles(data), pm_draft_bubbles(d)),
            pm_draft_bottom(d),
            "Grilling conversation with the PM",
        ),
    };
    format!(
        r##"<div id="pm-main" class="pm-layout"><div class="pm-shell"><h1 class="sr-only">PM chat</h1>{banner}{top}<div class="chat-scroll" tabindex="0" role="log" aria-label="{scroll_label}">{bubbles}</div>{bottom}</div><aside class="pm-side" aria-labelledby="pm-side-h">{side}</aside></div>"##,
        side = pm_sidebar(data),
        scroll_label = scroll_label,
    )
}

/// Left rail (ChatGPT-style): the current project's in-flight grill
/// drafts first (they need resuming), then its created tickets,
/// newest first, each linking to its ticket page. Project-scoped via
/// the topbar selection. The first heading carries the aside's label
/// id, so it stays h2 whichever section leads.
fn pm_sidebar(data: &PmChatData) -> String {
    let mut s = String::new();
    let has_grills = !data.drafts.is_empty();
    if has_grills {
        s.push_str(r##"<h2 id="pm-side-h">Grills in progress</h2><ul>"##);
        for (id, title) in &data.drafts {
            s.push_str(&format!(r##"<li><a href="/pm?draft={id}">{}</a></li>"##, esc(title)));
        }
        s.push_str("</ul>");
    }
    if has_grills {
        s.push_str(&format!(
            r##"<h3>Tickets <span class="chip">{}</span></h3>"##,
            data.tickets.len()
        ));
    } else {
        s.push_str(&format!(
            r##"<h2 id="pm-side-h">Tickets <span class="chip">{}</span></h2>"##,
            data.tickets.len()
        ));
    }
    if data.tickets.is_empty() {
        s.push_str(r##"<p class="meta">No tickets in this project yet — tickets you create with the PM appear here.</p>"##);
    } else {
        s.push_str("<ul>");
        let ref_prefix = factory_domain::project_ref_prefix(&data.log_project_name);
        for t in &data.tickets {
            let tref = t.ticket_ref(&ref_prefix);
            let tref_html = if tref.is_empty() {
                String::new()
            } else {
                format!(r##"<span class="tref">{}</span> "##, esc(&tref))
            };
            s.push_str(&format!(
                r##"<li>{tref_html}<a href="/tickets/{id}">{title}</a> {chip} <span class="meta">{date}</span></li>"##,
                id = esc(&t.id),
                tref_html = tref_html,
                title = esc(&t.title),
                chip = stage_chip(&t.stage),
                date = t.created_at.format("%Y-%m-%d %H:%M"),
            ));
        }
        s.push_str("</ul>");
    }
    s
}

/// The permanent per-project PM conversation bubbles (human turns, PM
/// grill questions/answers/decisions, ticket-created notices, attached
/// images) — rendered inside the chat scroll region. The project itself
/// is chosen in the topbar; the log shown is that project's.
fn pm_log_bubbles(data: &PmChatData) -> String {
    match &data.log_project_id {
        None => {
            r##"<p class="meta">One permanent conversation per project — add a project (top bar, Projects tab) and your PM chats will be kept here, across restarts.</p>"##.to_string()
        }
        Some(pid) => {
            let mut s = String::new();
            if data.log.is_empty() {
                s.push_str(r##"<p class="meta">No conversation yet for this project. Say hello below — the PM grills inline in this same log when you describe a change.</p>"##);
            } else {
                s.push_str(r##"<div class="chat">"##);
                // Consecutive PM *message* turns (estimate + grill
                // reply, ack + question) render as ONE bubble with
                // several paragraphs — back-to-back "PM" bubbles look
                // like the PM talking to itself.
                let mut i = 0;
                while i < data.log.len() {
                    let m = &data.log[i];
                    if m.author == "PM" && m.kind == PmLogKind::Message {
                        let mut group: Vec<&PmLogMessage> = Vec::new();
                        while i < data.log.len() {
                            let g = &data.log[i];
                            if g.author == "PM" && g.kind == PmLogKind::Message {
                                group.push(g);
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        let paras: String = group.iter().map(|g| md(&g.text)).collect();
                        let when = group.last().unwrap().timestamp.format("%Y-%m-%d %H:%M UTC").to_string();
                        s.push_str(&format!(
                            r##"<div class="bb bb-pm"><p class="bb-who">PM</p>{paras}<p class="meta">{when}</p></div>"##,
                            paras = paras,
                            when = esc(&when),
                        ));
                        continue;
                    }
                    let cls = if m.author == "PM" { "bb bb-pm" } else { "bb bb-you" };
                    let when = m.timestamp.format("%Y-%m-%d %H:%M UTC").to_string();
                    let mut extra = String::new();
                    if m.kind == PmLogKind::TicketCreated {
                        extra.push_str(
                            r##"<p><span class="chip chip-done"><span aria-hidden="true">✓</span> Ticket created</span></p>"##,
                        );
                        if let Some(tid) = &m.ticket_id {
                            extra.push_str(&format!(
                                r##"<p><a href="/tickets/{tid}">Open ticket {tid}</a></p>"##,
                                tid = esc(tid)
                            ));
                        }
                    }
                    if let Some(image_id) = &m.image_id {
                        extra.push_str(&format!(
                            r##"<img src="/ui/pm-chat/images/{pid}/{iid}" alt="Image attached by {author}">"##,
                            pid = esc(&m.project_id),
                            iid = esc(image_id),
                            author = esc(&m.author),
                        ));
                    }
                    s.push_str(&format!(
                        r##"<div class="{cls}"><p class="bb-who">{author}</p>{text}{extra}<p class="meta">{when}</p></div>"##,
                        cls = cls,
                        author = esc(&m.author),
                        text = md(&m.text),
                        extra = extra,
                        when = esc(&when)
                    ));
                    i += 1;
                }
                s.push_str("</div>");
            }
            s
        }
    }
}

fn pm_start_intro(data: &PmChatData) -> String {
    let mut s = String::new();
    // (In-flight grills now live in the sidebar rail — pm_sidebar.)
    if data.projects.is_empty() {
        s.push_str(r##"<p>Tickets belong to a project. <a href="/projects">Add a project first</a> — pointing the factory at a git clone also sets up its agent team (Designer, Dev, QA, DevOps, HR; the PM is built in) and loads its <code>.factory/profile.toml</code> if it has one.</p>"##);
    }
    s
}

/// ChatGPT-style composer icons (decorative; buttons carry sr-only
/// text + aria-labels so they stay fully accessible).
const ICON_ATTACH: &str = r##"<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true" focusable="false"><path d="M12 5v14M5 12h14"/></svg>"##;
const ICON_SEND: &str = r##"<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" focusable="false"><path d="M12 19V5M5 12l7-7 7 7"/></svg>"##;

/// The opening composer (bottom-pinned): just a chat box + optional
/// image attach. The project is the one picked in the topbar — the
/// server resolves it from the cookie, so nothing to choose here.
fn pm_start_composer(data: &PmChatData) -> String {
    if data.projects.is_empty() {
        return String::new();
    }
    format!(
        r##"<form class="composer" hx-post="/ui/pm-chat/message" hx-target="#pm-main" hx-swap="outerHTML" enctype="multipart/form-data">
<div class="image-preview" id="pm-image-preview"></div>
<label class="sr-only" for="pm-message">Message the PM…</label>
<textarea id="pm-message" class="chat-input" name="message" rows="1" aria-describedby="pm-start-help" placeholder="Message the PM…"></textarea>
<div class="composer-row">
<label class="image-attach-btn" for="pm-image" title="Attach an image">{attach}<span class="sr-only">Attach an image</span></label>
<input id="pm-image" name="image" type="file" accept="image/png,image/jpeg,image/gif,image/webp">
<button class="send-btn" id="btn-pm-send" type="submit" aria-label="Send">{send}<span class="sr-only">Send</span></button>
</div>
</form>
<p id="pm-start-help" class="composer-help">Project comes from the top bar. The PM derives the title/description from your message and grills you here. Enter to send, Shift+Enter for a new line.</p>"##,
        attach = ICON_ATTACH,
        send = ICON_SEND,
    )
}

fn pm_draft_summary(d: &PmDraftView) -> String {
    let t = &d.ticket;
    let mut s = format!(
        r##"<section class="card" aria-labelledby="pm-sum-h"><h2 id="pm-sum-h">{title}</h2>
<p><span class="chip">Project: {proj}</span> <span class="chip">Size {size}</span> <span class="chip">{prio}</span></p>"##,
        title = esc(&t.title),
        proj = esc(&d.project_name),
        size = size_label(t.size, d.estimation_type.clone()),
        prio = priority_label(&t.priority),
    );
    if t.acceptance_criteria.is_empty() {
        s.push_str(r##"<p class="meta">Acceptance criteria: none yet — the PM will ask.</p>"##);
    } else {
        s.push_str(r##"<p class="meta">Acceptance criteria so far:</p><ol>"##);
        for c in &t.acceptance_criteria {
            s.push_str(&format!("<li>{}</li>", esc(c)));
        }
        s.push_str("</ol>");
    }
    if t.can_handoff() {
        s.push_str(r##"<p><span class="chip chip-done"><span aria-hidden="true">✓</span> PM checklist met — ready to create</span></p>"##);
        if d.forced_chat {
            // Back on the preview: chat again, with a way back to the
            // ticket preview (Accept lives there).
            s.push_str(&format!(
                r##"<p><a href="/pm?draft={}&view=preview">Review ticket</a></p>"##,
                esc(&d.id)
            ));
        }
    } else {
        s.push_str(r##"<p><span class="chip"><span aria-hidden="true">○</span> PM checklist not met yet — keep answering</span></p>"##);
    }
    s.push_str("</section>");
    s
}

fn pm_draft_bubbles(d: &PmDraftView) -> String {
    let t = &d.ticket;
    let mut s = String::from(r##"<div class="chat">"##);
    // Consecutive PM turns (estimate + grill reply) are one bubble —
    // back-to-back "PM" bubbles look like the PM talking to itself.
    let mut pm_open = false;
    for turn in &d.history {
        match turn {
            crate::state::ChatTurn::Pm(text) => {
                if pm_open {
                    s.push_str(&format!("<p>{}</p>", esc(text)));
                } else {
                    s.push_str(&format!(r##"<div class="bb bb-pm"><p class="bb-who">PM</p><p>{}</p>"##, esc(text)));
                    pm_open = true;
                }
            }
            crate::state::ChatTurn::You(text) => {
                if pm_open {
                    s.push_str("</div>");
                    pm_open = false;
                }
                s.push_str(&format!(r##"<div class="bb bb-you"><p class="bb-who">You</p><p>{}</p></div>"##, esc(text)));
            }
            crate::state::ChatTurn::YouImage { text, image_id, .. } => {
                if pm_open {
                    s.push_str("</div>");
                    pm_open = false;
                }
                let text_html = if text.trim().is_empty() {
                    String::new()
                } else {
                    format!(r##"<p>{}</p>"##, esc(text))
                };
                s.push_str(&format!(
                    r##"<div class="bb bb-you"><p class="bb-who">You</p>{text_html}<img src="/ui/pm-chat/images/{pid}/{iid}" alt="Image attached by You"></div>"##,
                    text_html = text_html,
                    pid = esc(&t.project_id),
                    iid = esc(image_id),
                ));
            }
        }
    }
    if pm_open {
        s.push_str("</div>");
    }
    s.push_str("</div>");
    s
}

/// Ticket preview: once the PM checklist is met the chat swaps to
/// this (Accept/Back live in `pm_draft_bottom`). Shows exactly what
/// will be created — nothing is created from here until Accept.
fn pm_draft_preview(d: &PmDraftView) -> String {
    let t = &d.ticket;
    let mut s = String::from(
        r##"<section class="ticket-preview" aria-labelledby="pm-preview-h"><h2 id="pm-preview-h">Ticket preview</h2>"##,
    );
    s.push_str(&format!(r##"<p><strong>{}</strong></p>"##, esc(&t.title)));
    s.push_str(&format!(
        r##"<p><span class="chip">Project: {}</span> <span class="chip">Size {}</span> <span class="chip">{}</span></p>"##,
        esc(&d.project_name),
        size_label(t.size, d.estimation_type.clone()),
        priority_label(&t.priority),
    ));
    if !t.description.trim().is_empty() {
        s.push_str(&format!(r##"<p>{}</p>"##, esc(&t.description)));
    }
    if t.acceptance_criteria.is_empty() {
        s.push_str(r##"<p class="meta">Acceptance criteria: none — waived by the PM-approved skip.</p>"##);
    } else {
        s.push_str(r##"<p class="meta">Acceptance criteria:</p><ol>"##);
        for c in &t.acceptance_criteria {
            s.push_str(&format!("<li>{}</li>", esc(c)));
        }
        s.push_str("</ol>");
    }
    if !t.constraints.trim().is_empty() {
        s.push_str(&format!(r##"<p><strong>Constraints:</strong> {}</p>"##, esc(&t.constraints)));
    }
    if !t.non_goals.trim().is_empty() {
        s.push_str(&format!(r##"<p><strong>Non-goals:</strong> {}</p>"##, esc(&t.non_goals)));
    }
    if let Some(kind) = &t.design_need {
        let label = match kind {
            DesignKind::Full => "full design (Designer)",
            DesignKind::Lightweight => "lightweight technical spec (Designer)",
            DesignKind::Skipped => "no designer step",
        };
        s.push_str(&format!(r##"<p><strong>Design:</strong> {}</p>"##, label));
    }
    if let Some(reason) = &t.override_skip {
        s.push_str(&format!(
            r##"<p class="meta">Created with a PM-approved skip — recorded: {}</p>"##,
            esc(reason)
        ));
    }
    s.push_str("</section>");
    s
}

fn pm_draft_bottom(d: &PmDraftView) -> String {
    if d.show_preview {
        // Checklist met: Accept creates the ticket; Back returns to
        // the chat (forced_chat) to discuss concerns first.
        return format!(
            r##"<div class="draft-actions"><div class="actions"><form hx-post="/ui/pm-chat/{id}/create" hx-target="#pm-main" hx-swap="outerHTML"><button class="primary" id="btn-pm-accept" type="submit">Accept — create ticket</button></form><a href="/pm?draft={id}&view=chat">Back to chat</a></div></div>"##,
            id = d.id
        );
    }
    // Chat mode: just the composer. Skip ("create it anyway") and
    // discard happen conversationally — no panel under the chat.
    // Bounded scroll: on short viewports the composer must never be
    // pushed off-screen unreachable.
    let mut s = String::from(r##"<div class="draft-actions">"##);
    s.push_str(&format!(
        r##"<form class="composer" hx-post="/ui/pm-chat/message" hx-target="#pm-main" hx-swap="outerHTML" enctype="multipart/form-data">
<input type="hidden" name="draft_id" value="{id}">
<div class="image-preview" id="pm-reply-image-preview"></div>
<label class="sr-only" for="pm-reply">Reply to the PM</label>
<textarea id="pm-reply" class="chat-input" name="message" rows="1" placeholder="Reply to the PM…"></textarea>
<div class="composer-row">
<label class="image-attach-btn" for="pm-reply-image" title="Attach an image">{attach}<span class="sr-only">Attach an image</span></label>
<input id="pm-reply-image" name="image" type="file" accept="image/png,image/jpeg,image/gif,image/webp">
<button class="send-btn" id="btn-pm-reply" type="submit" aria-label="Send">{send}<span class="sr-only">Send</span></button>
</div>
</form>"##,
        id = d.id,
        attach = ICON_ATTACH,
        send = ICON_SEND,
    ));
    s.push_str("</div>");
    s
}

pub fn projects_options(projects: &[Project]) -> String {
    projects
        .iter()
        .map(|p| format!(r##"<option value="{}">{}</option>"##, esc(&p.id), esc(&p.name)))
        .collect()
}

#[derive(Clone, Debug, Default)]
pub struct QuestionView {
    pub id: String,
    pub text: String,
    pub recommended: String,
    pub field: String,
}

pub struct TicketPageData {
    pub ticket: Ticket,
    pub estimation_type: EstimationType,
    pub design_summary: String,
    pub design_decisions: Vec<String>,
    pub design_api_notes: String,
    pub design_visual_mock: String,
    pub design_version: u32,
    pub questions: Vec<QuestionView>,
    pub events: Vec<RunEvent>,
    pub current_action: String,
    pub current_agent: String,
    pub steps_used: usize,
    pub steps_max: usize,
    pub tokens_used: u64,
    pub tokens_max: u64,
    pub elapsed_label: String,
    pub diff_stat: String,
    pub blocked_reason: String,
    pub qa_criteria: Vec<(String, Option<bool>, String)>,
    pub paused: bool,
    pub profile_proposal: String,
    /// The ticket conversation (PM grill, human turns, subagent turns/images).
    pub chat: Vec<ChatMessage>,
    /// Live/final detail per subagent run, keyed by run id (click-to-expand
    /// cards in the chat render from this).
    pub subagents: HashMap<String, SubagentView>,
}

/// What a subagent run is up to, for the expandable chat card.
#[derive(Clone, Debug, Default)]
pub struct SubagentView {
    pub run_id: String,
    pub role_label: String,
    pub agent_name: String,
    pub status_label: String,
    pub steps_used: usize,
    pub steps_max: usize,
    pub tokens_used: u64,
    pub tokens_max: u64,
    pub started_label: String,
    pub elapsed_label: String,
    pub last_action: String,
    /// Recent run events, oldest first, pre-formatted "HH:MM:SS message".
    pub recent: Vec<String>,
}

fn criteria_section(d: &TicketPageData) -> String {
    let t = &d.ticket;
    let mut s = format!(r##"<section aria-labelledby="crit-h"><h2 id="crit-h">Acceptance criteria</h2>"##);
    if t.acceptance_criteria.is_empty() {
        s.push_str(r##"<p class="meta">No criteria yet — answer the PM's grilling questions above and they'll be drafted here.</p>"##);
    } else {
        s.push_str("<ol>");
        for (i, c) in t.acceptance_criteria.iter().enumerate() {
            let qa = d.qa_criteria.get(i);
            let state = match qa {
                Some((_, Some(true), ev)) => format!(r##"<span class="chip chip-done"><span aria-hidden="true">✓</span> Verified</span> <span class="meta">Evidence: {}</span>"##, esc(ev)),
                Some((_, Some(false), ev)) => format!(r##"<span class="chip chip-block"><span aria-hidden="true">✗</span> Failed</span> <span class="meta">Evidence: {}</span>"##, esc(ev)),
                _ => r##"<span class="chip">Not yet verified</span>"##.to_string(),
            };
            s.push_str(&format!("<li>{} {}</li>", esc(c), state));
        }
        s.push_str("</ol>");
    }
    s.push_str("</section>");
    s
}

fn design_section(d: &TicketPageData) -> String {
    if d.design_version == 0 && d.design_summary.trim().is_empty() {
        return String::new();
    }
    let mut s = format!(
        r##"<section aria-labelledby="design-h"><h2 id="design-h">Design (v{})</h2><p>{}</p>"##,
        d.design_version,
        esc(&d.design_summary)
    );
    if !d.design_decisions.is_empty() {
        s.push_str("<h3>Decisions</h3><ul>");
        for dec in &d.design_decisions {
            s.push_str(&format!("<li>{}</li>", esc(dec)));
        }
        s.push_str("</ul>");
    }
    if !d.design_api_notes.trim().is_empty() {
        s.push_str(&format!("<h3>API / data notes</h3><p>{}</p>", esc(&d.design_api_notes)));
    }
    if !d.design_visual_mock.trim().is_empty() {
        s.push_str(&format!("<h3>Visual mock (text artifact)</h3><pre>{}</pre>", esc(&d.design_visual_mock)));
    }
    s.push_str("</section>");
    s
}

fn grilling_section(d: &TicketPageData) -> String {
    let t = &d.ticket;
    if t.stage != Stage::Intake && t.stage != Stage::NeedsGrilling {
        return String::new();
    }
    let mut s = format!(
        r##"<section aria-labelledby="grill-h"><h2 id="grill-h">PM grilling — the PM needs your answers</h2><p class="meta">The project manager works host-side and turns your rough ticket into a testable one before any agent touches code. Answer in order; recommended answers are pre-filled — edit or accept them. The ticket can move on when the checklist is met (testable criteria, project, size and constraints set). If you believe the ticket is detailed enough already, make your case below — the PM decides whether grilling can be skipped, and records any waived checklist items on the ticket.</p>"##
    );
    for q in &d.questions {
        s.push_str(&format!(
            r##"<form class="grill-form" hx-post="/ui/tickets/{tid}/answer" hx-target="#ticket-main" hx-swap="outerHTML">
<input type="hidden" name="question_id" value="{qid}">
<label for="ans-{qid}">{qtext}</label>
<textarea id="ans-{qid}" name="answer" rows="3">{rec}</textarea>
<button id="btn-apply-{qid}" type="submit">Apply answer</button>
</form>"##,
            tid = t.id,
            qid = esc(&q.id),
            qtext = esc(&q.text),
            rec = esc(&q.recommended),
        ));
    }
    if t.can_handoff() {
        s.push_str(&format!(
            r##"<form hx-post="/ui/tickets/{tid}/grill-complete" hx-target="#ticket-main" hx-swap="outerHTML">
<button class="primary" id="btn-grill-complete" type="submit">Grilling complete — hand off</button>
</form>"##,
            tid = t.id
        ));
    }
    s.push_str(&format!(
        r##"<form hx-post="/ui/tickets/{tid}/override-skip" hx-target="#ticket-main" hx-swap="outerHTML">
<label for="skip-reason">Make your case to the PM (the PM decides; approved skips are recorded)</label>
<input id="skip-reason" name="reason" type="text">
<button id="btn-override-skip" type="submit">Ask the PM to skip grilling</button>
</form>"##,
        tid = t.id
    ));
    s.push_str("</section>");
    s
}

fn actions_section(d: &TicketPageData) -> String {
    let t = &d.ticket;
    let mut buttons = String::new();
    let btn = |id: &str, label: &str, action: &str, cls: &str, tid: &str| -> String {
        format!(
            r##"<form hx-post="/ui/tickets/{tid}/{action}" hx-target="#ticket-main" hx-swap="outerHTML"><button id="btn-{id}-{tid}" class="{cls}" type="submit">{label}</button></form>"##
        )
    };
    match t.stage {
        Stage::DesignPending => {
            buttons.push_str(&btn("run-designer", "Run designer", "run-designer", "", &t.id));
        }
        Stage::DesignReview => {
            buttons.push_str(&btn("approve-design", "Approve design — ticket becomes Ready", "approve-design", "primary", &t.id));
        }
        Stage::HumanReview => {
            buttons.push_str(&btn("human-approve", "Approve (merge + Done)", "human-approve", "primary", &t.id));
            buttons.push_str(&btn("human-discard", "Discard (stay Blocked)", "human-discard", "danger", &t.id));
        }
        Stage::Dev | Stage::Qa | Stage::FixLoop => {
            if d.paused {
                buttons.push_str(&btn("resume", "Resume run", "resume", "primary", &t.id));
            } else {
                buttons.push_str(&btn("pause", "Pause run", "pause", "", &t.id));
            }
            buttons.push_str(&btn("cancel", "Cancel run", "cancel", "danger", &t.id));
        }
        Stage::Blocked => {
            buttons.push_str(&btn("retry", "Retry", "retry", "primary", &t.id));
            buttons.push_str(&btn("resume-blocked", "Resume preserved work", "resume", "primary", &t.id));
            buttons.push_str(&btn("discard", "Discard preserved work", "discard", "danger", &t.id));
        }
        _ => {}
    }
    // Hard delete (ticket + history + worktree) — hidden while a run is
    // live; the server also refuses with 409 in that case.
    if !matches!(t.stage, Stage::Dev | Stage::Qa | Stage::FixLoop) {
        buttons.push_str(&format!(
            r##"<form hx-post="/ui/tickets/{tid}/delete" hx-confirm="Delete this ticket and all its history? This cannot be undone."><button id="btn-delete-{tid}" class="danger" type="submit">Delete ticket</button></form>"##,
            tid = t.id
        ));
    }
    if buttons.is_empty() {
        return String::new();
    }
    format!(
        r##"<section aria-labelledby="actions-h"><h2 id="actions-h">Your actions</h2><div class="actions">{buttons}</div></section>"##
    )
}

fn live_section(d: &TicketPageData) -> String {
    let t = &d.ticket;
    if !matches!(t.stage, Stage::Dev | Stage::Qa | Stage::FixLoop) && d.current_agent.trim().is_empty() {
        return String::new();
    }
    let pct = if d.steps_max > 0 {
        ((d.steps_used as f64 / d.steps_max as f64) * 100.0).min(100.0)
    } else {
        0.0
    };
    let mut s = format!(
        r##"<section aria-labelledby="live-h"><h2 id="live-h">Live progress</h2>
<dl>
<dt>Stage</dt><dd>{stage}</dd>
<dt>Current agent</dt><dd>{agent}</dd>
<dt>Current action</dt><dd>{action}</dd>
<dt>Steps vs budget</dt><dd>{used} / {max}</dd>
<dt>Tokens vs budget</dt><dd>{tok} / {tokmax}</dd>
<dt>Elapsed</dt><dd>{elapsed}</dd>
</dl>
<label for="budget-bar">Step budget used ({pct:.0}%)</label>
<progress id="budget-bar" max="{max}" value="{used}" aria-label="Step budget used: {used} of {max}"></progress>"##,
        stage = esc(&stage_info(&t.stage).1),
        agent = esc(&d.current_agent),
        action = esc(&d.current_action),
        used = d.steps_used,
        max = d.steps_max,
        tok = d.tokens_used,
        tokmax = d.tokens_max,
        elapsed = esc(&d.elapsed_label),
        pct = pct,
    );
    if !d.diff_stat.trim().is_empty() {
        s.push_str(&format!("<h3>Files changed / diff stat</h3><pre>{}</pre>", esc(&d.diff_stat)));
    }
    if t.stage == Stage::Blocked && !d.blocked_reason.trim().is_empty() {
        s.push_str(&format!("<p><strong>Blocker:</strong> {}</p>", esc(&d.blocked_reason)));
    }
    s.push_str("</section>");
    s
}

fn history_section(d: &TicketPageData) -> String {
    let mut s = String::from(r##"<section aria-labelledby="hist-h"><h2 id="hist-h">Run history</h2>"##);
    if d.events.is_empty() {
        s.push_str(r##"<p class="meta">No run events yet. Full history is kept as plain text here.</p>"##);
    } else {
        s.push_str(r##"<ol class="history">"##);
        for e in &d.events {
            s.push_str(&format!(
                "<li><time datetime=\"{}\">{}</time> — {}</li>",
                e.timestamp.to_rfc3339(),
                e.timestamp.format("%H:%M:%S"),
                esc(&e.message)
            ));
        }
        s.push_str("</ol>");
    }
    s.push_str("</section>");
    s
}

/// Click-to-expand worker card: what a subagent run is up to right
/// now (status, steps/tokens used, latest actions). Rendered once per
/// run, at its first turn in the chat.
fn subagent_card(sv: &SubagentView) -> String {
    let recent = if sv.recent.is_empty() {
        r##"<p class="meta">No activity recorded yet.</p>"##.to_string()
    } else {
        let mut s = String::from(r##"<ol class="history">"##);
        for r in &sv.recent {
            s.push_str(&format!("<li>{}</li>", esc(r)));
        }
        s.push_str("</ol>");
        s
    };
    let last = if sv.last_action.trim().is_empty() {
        "(nothing yet)".to_string()
    } else {
        esc(&sv.last_action)
    };
    format!(
        r##"<details class="bb bb-sub"><summary>{name} · {role} — {status}</summary>
<dl><dt>Started</dt><dd>{started}</dd><dt>Elapsed</dt><dd>{elapsed}</dd><dt>Steps</dt><dd>{steps_used} of {steps_max}</dd><dt>Tokens</dt><dd>{tokens} used</dd><dt>Last action</dt><dd>{last}</dd></dl>
{recent}</details>"##,
        name = esc(&sv.agent_name),
        role = esc(&sv.role_label),
        status = esc(&sv.status_label),
        started = esc(&sv.started_label),
        elapsed = esc(&sv.elapsed_label),
        steps_used = sv.steps_used,
        steps_max = sv.steps_max,
        tokens = sv.tokens_used,
        last = last,
        recent = recent,
    )
}

fn chat_bubble(d: &TicketPageData, m: &ChatMessage) -> String {
    let role_chip = match &m.role {
        Some(r) => format!(r##" <span class="chip">{}</span>"##, esc(r.label())),
        None => String::new(),
    };
    let text = if m.text.trim().is_empty() {
        String::new()
    } else {
        format!(r##"<p>{}</p>"##, esc(&m.text))
    };
    let img = match &m.image_id {
        Some(id) => format!(
            r##"<img src="/ui/tickets/{tid}/images/{id}" alt="Image attached by {author}">"##,
            tid = d.ticket.id,
            id = esc(id),
            author = esc(&m.author),
        ),
        None => String::new(),
    };
    let cls = if m.author == "You" {
        "bb bb-you"
    } else if m.author == "PM" {
        "bb bb-pm"
    } else {
        "bb"
    };
    format!(
        r##"<div class="{cls}"><p class="bb-who">{author}{role_chip} · <time datetime="{ts}">{hm}</time></p>{text}{img}</div>"##,
        cls = cls,
        author = esc(&m.author),
        role_chip = role_chip,
        ts = m.timestamp.to_rfc3339(),
        hm = m.timestamp.format("%H:%M:%S"),
        text = text,
        img = img,
    )
}

/// The ticket IS a conversation (spec §4): PM grill, human steering +
/// example images, and every subagent's spawn/comment/image/finish
/// turns. The composer both chats and steers the running agent.
fn chat_section(d: &TicketPageData) -> String {
    let t = &d.ticket;
    let mut s = String::from(
        r##"<section aria-labelledby="chat-h"><h2 id="chat-h">Ticket chat</h2>
<p class="meta">This ticket is one conversation: you, the PM, and every subagent read the same history. Anything you send here steers whoever is working right now. Click a worker's card to see what it is up to, and attach example images (mockups, screenshots) — the team reads those too.</p>"##,
    );
    if d.chat.is_empty() {
        s.push_str(r##"<p class="meta">No messages yet — the next agent to run will read whatever you write here.</p>"##);
    } else {
        s.push_str(r##"<div class="chat tight" role="log" aria-label="Ticket conversation">"##);
        let mut rendered: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for m in &d.chat {
            if let Some(rid) = &m.run_id {
                if !rendered.contains(rid.as_str()) {
                    if let Some(sub) = d.subagents.get(rid) {
                        s.push_str(&subagent_card(sub));
                        rendered.insert(rid.as_str());
                    }
                }
            }
            s.push_str(&chat_bubble(d, m));
        }
        s.push_str("</div>");
    }
    s.push_str(&format!(
        r##"<form class="composer" hx-post="/ui/tickets/{tid}/chat" hx-target="#ticket-main" hx-swap="outerHTML" enctype="multipart/form-data">
<div class="image-preview" id="chat-image-preview"></div>
<label class="sr-only" for="chat-text">Message this ticket</label>
<textarea id="chat-text" class="chat-input" name="text" rows="1" placeholder="Message this ticket…"></textarea>
<div class="composer-row">
<label class="image-attach-btn" for="chat-image" title="Attach an image">{attach}<span class="sr-only">Attach an image</span></label>
<input id="chat-image" name="image" type="file" accept="image/png,image/jpeg,image/gif,image/webp">
<button class="send-btn" id="btn-chat-{tid}" type="submit" aria-label="Send">{send}<span class="sr-only">Send</span></button>
</div>
</form>"##,
        tid = t.id,
        attach = ICON_ATTACH,
        send = ICON_SEND,
    ));
    s.push_str("</section>");
    s
}

/// Human re-triage: size/priority are the PM's estimate at intake, but
/// the human can override either here at any time (spec §4).
fn triage_section(d: &TicketPageData) -> String {
    let t = &d.ticket;
    let size_options: String = match d.estimation_type {
        EstimationType::TShirt => [(2u32, "S — small"), (5, "M — medium"), (13, "L — large")]
            .iter()
            .map(|&(val, label)| {
                let sel = if t.size == val { " selected" } else { "" };
                format!(r##"<option value="{val}"{sel}>{label}</option>"##)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        EstimationType::Fibonacci => factory_domain::FIBONACCI_SCALE
            .iter()
            .map(|&n| {
                let sel = if t.size == n { " selected" } else { "" };
                format!(r##"<option value="{n}"{sel}>{n}</option>"##)
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let prio_sel = |v: &Priority| if &t.priority == v { " selected" } else { "" };
    format!(
        r##"<form class="triage-row" hx-post="/ui/tickets/{tid}/triage" hx-target="#ticket-main" hx-swap="outerHTML" aria-label="Ticket triage">
<label for="triage-size">Size</label>
<select id="triage-size" name="size">
{opts}</select>
<label for="triage-priority">Priority</label>
<select id="triage-priority" name="priority">
<option value="Low"{pl}>Low</option>
<option value="Normal"{pn}>Normal</option>
<option value="High"{ph}>High</option>
<option value="Urgent"{pu}>Urgent</option>
</select>
<button id="btn-triage-{tid}" type="submit">Save triage</button>
<span class="meta">PM-estimated — change any time.</span>
</form>"##,
        tid = t.id,
        opts = size_options,
        pl = prio_sel(&Priority::Low),
        pn = prio_sel(&Priority::Normal),
        ph = prio_sel(&Priority::High),
        pu = prio_sel(&Priority::Urgent),
    )
}

pub fn ticket_main(d: &TicketPageData, ref_prefix: &str) -> String {
    let t = &d.ticket;
    let tref = t.ticket_ref(ref_prefix);
    let tref_html = if tref.is_empty() {
        String::new()
    } else {
        format!(r##"<span class="tref">{}</span> "##, esc(&tref))
    };
    format!(
        r##"<div id="ticket-main">
<h1>{tref_html}{title}</h1>
<p>{chip} <span class="chip">Size {size}</span> <span class="chip">{prio}</span> <span class="chip">Project: {proj}</span></p>
{triage}
{live}
<section aria-labelledby="desc-h"><h2 id="desc-h">Description</h2><p class="ticket-desc">{desc}</p>
<p class="meta">Constraints: {cons}</p>
<p class="meta">Non-goals: {nongoals}</p></section>
{chat}
{grilling}{criteria}{design}{actions}
{history}
<p><a href="/">← Back to board</a></p>
</div>"##,
        title = esc(&t.title),
        chip = stage_chip(&t.stage),
        size = size_label(t.size, d.estimation_type.clone()),
        prio = priority_label(&t.priority),
        tref_html = tref_html,
        proj = esc(&t.project_id),
        triage = triage_section(d),
        live = live_section(d),
        desc = if t.description.trim().is_empty() { "(none yet)".to_string() } else { esc(&t.description) },
        cons = esc(&t.constraints),
        nongoals = esc(&t.non_goals),
        chat = chat_section(d),
        criteria = criteria_section(d),
        design = design_section(d),
        grilling = grilling_section(d),
        actions = actions_section(d),
        history = history_section(d),
    )
}

pub fn ticket_page(d: &TicketPageData, shell: &ShellContext) -> String {
    let next = format!("/tickets/{}", d.ticket.id);
    let ref_prefix = ref_prefix_for_project(shell, &d.ticket.project_id);
    let tref = d.ticket.ticket_ref(&ref_prefix);
    let page_title = if tref.is_empty() {
        format!("Ticket: {}", d.ticket.title)
    } else {
        format!("{tref} · Ticket: {}", d.ticket.title)
    };
    page(&page_title, "", &next, &ticket_main(d, &ref_prefix), shell)
}

/// The prompt an agent page shows: its own approved override first,
/// then the shared role-level prompt, then newest pending either way.
/// `prompts` comes from store::list_prompts (newest first).
fn effective_prompt_for<'a>(prompts: &'a [PromptVersion], agent: &Agent) -> Option<&'a PromptVersion> {
    prompts
        .iter()
        .find(|p| p.approved && p.agent_id.as_deref() == Some(agent.id.as_str()))
        .or_else(|| {
            prompts
                .iter()
                .find(|p| p.approved && p.agent_id.is_none() && p.agent_role == agent.role)
        })
        .or_else(|| prompts.iter().find(|p| p.agent_id.as_deref() == Some(agent.id.as_str())))
        .or_else(|| prompts.iter().find(|p| p.agent_role == agent.role))
}

pub fn agents_page(agents: &[Agent], prompts: &[PromptVersion], ticket_counts: &std::collections::HashMap<String, usize>, _projects: &[Project], shell: &ShellContext) -> String {
    let mut rows = String::new();
    for a in agents {
        let skills_cell = if a.skills.is_empty() {
            "— none loaded".to_string()
        } else {
            a.skills.join(", ")
        };
        rows.push_str(&format!(
            "<tr><td><a href=\"/agents/{}\">{}</a></td><td>{}</td><td>{}</td><td>{:.0}%</td><td>{:.0}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            a.id,
            esc(&a.name),
            esc(a.role.as_str()),
            if a.active { "Active" } else { "Inactive" },
            a.score.qa_pass_rate * 100.0,
            a.score.tokens_per_success,
            a.score.loop_incidents,
            ticket_counts.get(&a.id).copied().unwrap_or(0),
            esc(&a.stack_fit.join(", ")),
            esc(&skills_cell),
        ));
    }
    if agents.is_empty() {
        rows.push_str(r##"<tr><td colspan="9">No agents yet. <a href="/projects">Add a project</a> — its team (Designer, Dev, QA, DevOps, HR) is created automatically — or use “Set up project team” on an existing project there.</td></tr>"##);
    }
    let mut pending = String::new();
    for p in prompts.iter().filter(|p| !p.approved) {
        pending.push_str(&format!(
            r##"<li><strong>{role}</strong> proposal {id}: <pre>{content}</pre>
<form hx-post="/ui/prompts/{id}/approve" hx-target="#prompts" hx-swap="innerHTML"><button id="btn-approve-{id}" class="primary" type="submit">Approve prompt</button></form>
<form hx-post="/ui/prompts/{id}/rollback" hx-target="#prompts" hx-swap="innerHTML"><button id="btn-rollback-{id}" type="submit">Roll back (reject)</button></form></li>"##,
            role = esc(p.agent_role.as_str()),
            id = p.id,
            content = esc(&p.content),
        ));
    }
    if pending.is_empty() {
        pending.push_str(r##"<p class="meta">No pending HR proposals.</p>"##);
    }
    let body = format!(
        r##"<h1 class="sr-only">Agents</h1>
<section aria-labelledby="team-h"><h2 id="team-h">How the team works</h2>
<p>The <strong>PM</strong> is built into the orchestrator (host-side, no container — it grills you on every ticket). Each project gets its own roster of <strong>Designer, Dev, QA, DevOps and HR</strong> agents, run in ephemeral containers; QA always runs separately from Dev, and HR keeps the scorecards below. Adding a project creates this team automatically (or use <a href="/projects">Projects → Set up project team</a> for projects added earlier).</p></section>
<section aria-labelledby="roster-h"><h2 id="roster-h">Roster &amp; scorecards</h2>
<table><caption>Per-project agent roster with HR scorecards</caption>
<thead><tr><th scope="col">Name</th><th scope="col">Role</th><th scope="col">Status</th><th scope="col">QA pass</th><th scope="col">Tokens / success</th><th scope="col">Loop incidents</th><th scope="col">Tickets processed</th><th scope="col">Stack fit</th><th scope="col">Skills</th></tr></thead>
<tbody>{rows}</tbody></table></section>
<section aria-labelledby="prompts-h"><h2 id="prompts-h">HR prompt proposals</h2>
<div id="prompts"><ul>{pending}</ul></div>
<p class="meta">Prompt version history lives on each agent's own page (click an agent name) — no wall of prompts here.</p></section>"##
    );
    page("Agents", "/agents", "/agents", &body, shell)
}

pub fn experiences_fragment(agent_id: &str, exps: &[AgentExperience], used_chars: usize) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "<p class=\"meta\">Personal notebook — max {} chars: {} / {}</p><ul class=\"experiences-list\">",
        EXPERIENCE_CHAR_BUDGET, used_chars, EXPERIENCE_CHAR_BUDGET
    ));
    if exps.is_empty() {
        s.push_str("<li class=\"meta\">No experiences yet. The agent adds its own lessons during runs with &ldquo;remember&rdquo;; you can add or remove notes here too.</li>");
    }
    for e in exps {
        s.push_str(&format!(
            "<li><strong>({} chars)</strong> {} <form hx-post=\"/ui/experiences/{}/{}/edit\" hx-target=\"#experiences-list\" hx-swap=\"innerHTML\" style=\"display:inline\"><label class=\"sr-only\" for=\"exp-edit-{}\">Edit experience</label><input id=\"exp-edit-{}\" name=\"text\" type=\"text\" value=\"{}\" required><button type=\"submit\" id=\"btn-exp-edit-{}\">Save</button></form> <form hx-post=\"/ui/experiences/{}/{}/delete\" hx-target=\"#experiences-list\" hx-swap=\"innerHTML\" style=\"display:inline\"><button type=\"submit\" id=\"btn-exp-del-{}\" aria-label=\"Delete experience\">✕ Delete</button></form></li>",
            e.char_len(),
            esc(&e.text),
            agent_id,
            e.id,
            e.id,
            e.id,
            esc(&e.text),
            e.id,
            agent_id,
            e.id,
            e.id,
        ));
    }
    s.push_str("</ul>");
    s.push_str(&format!(
        "<form hx-post=\"/ui/experiences/{}/add\" hx-target=\"#experiences-list\" hx-swap=\"innerHTML\"><label for=\"exp-new\">Add experience</label><input id=\"exp-new\" name=\"text\" type=\"text\" placeholder=\"e.g. serde_json needs #[serde(default)] on optional fields\" required><button type=\"submit\" class=\"primary\">Add experience</button></form>",
        agent_id
    ));
    s
}

pub fn agent_page(
    agent: &Agent,
    prompts: &[PromptVersion],
    projects: &[Project],
    experiences: &[AgentExperience],
    used_chars: usize,
    shell: &ShellContext,
) -> String {
    let project_name = projects
        .iter()
        .find(|p| p.id == agent.project_id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| agent.project_id.clone());

    // Effective prompt: this agent's own approved override wins over
    // the shared role prompt (newest proposal as last fallback).
    let chosen = effective_prompt_for(prompts, agent);
    let prompt = chosen.map(|p| p.content.clone()).unwrap_or_default();
    let prompt_meta = match chosen {
        Some(p) if p.agent_id.as_deref() == Some(agent.id.as_str()) => format!(
            "This agent's own prompt (overrides the shared {} role prompt). Saving replaces it immediately — other {} agents are unaffected.",
            agent.role.as_str(),
            agent.role.as_str()
        ),
        Some(_) => format!(
            "Shared {} role prompt — {} has no prompt of its own yet. Saving here gives {} a personal prompt; other {} agents keep theirs.",
            agent.role.as_str(),
            esc(&agent.name),
            esc(&agent.name),
            agent.role.as_str()
        ),
        None => format!(
            "No prompt loaded for {} yet. Saving gives {} its own prompt.",
            esc(&agent.name),
            esc(&agent.name)
        ),
    };

    // Loaded-skills list + editor (checkboxes over the catalog).
    let mut skills_html = String::new();
    if agent.skills.is_empty() {
        skills_html.push_str("<p class=\"meta\">No skills loaded. The PM loads stack-aware default skills when a team is created — tick skills below to load some.</p>");
    } else {
        skills_html.push_str("<ul>");
        for n in &agent.skills {
            match crate::skills::by_name(n) {
                Some(s) => skills_html.push_str(&format!(
                    "<li><strong>{}</strong> — {}</li>",
                    esc(&s.name),
                    esc(&s.description)
                )),
                None => skills_html.push_str(&format!(
                    "<li><strong>{}</strong> — (not in catalog)</li>",
                    esc(n)
                )),
            }
        }
        skills_html.push_str("</ul>");
    }
    let checkboxes: String = crate::skills::catalog()
        .iter()
        .map(|s| {
            format!(
                "<label><input type=\"checkbox\" name=\"skills\" value=\"{}\"{}> <strong>{}</strong> — {}</label><br>",
                esc(&s.name),
                if agent.skills.contains(&s.name) { " checked" } else { "" },
                esc(&s.name),
                esc(&s.description)
            )
        })
        .collect();
    skills_html.push_str(&format!(
        "<form hx-post=\"/ui/agents/{}/skills\"><fieldset><legend>Load skills</legend>{checkboxes}</fieldset><button type=\"submit\" class=\"primary\">Save skills</button></form>",
        agent.id
    ));

    let body = format!(
        "<p><a href=\"/agents\">← All agents</a></p><h1>{name}</h1>\
<section aria-labelledby=\"agent-h\"><h2 id=\"agent-h\">Agent details</h2>\
<table><caption>Agent {name}</caption><tbody>\
<tr><th scope=\"row\">Name</th><td>{name}</td></tr>\
<tr><th scope=\"row\">Role</th><td>{role}</td></tr>\
<tr><th scope=\"row\">Project</th><td>{project}</td></tr>\
<tr><th scope=\"row\">Status</th><td>{status}</td></tr>\
<tr><th scope=\"row\">QA pass rate</th><td>{qa_pass:.1}%</td></tr>\
<tr><th scope=\"row\">Tokens per success</th><td>{tokens:.1}</td></tr>\
<tr><th scope=\"row\">Loop incidents</th><td>{loops}</td></tr>\
<tr><th scope=\"row\">Stack fit</th><td>{stack}</td></tr>\
</tbody></table></section>\
<section aria-labelledby=\"skills-h\"><h2 id=\"skills-h\">Loaded skills</h2>\
{skills_html}\
</section>\
<section aria-labelledby=\"pv-h\"><h2 id=\"pv-h\">Prompt versions</h2>\
{prompt_versions}\
</section>\
<section aria-labelledby=\"prompt-h\"><h2 id=\"prompt-h\">Prompt</h2>\
<p class=\"meta\">{prompt_meta} HR proposals (unapproved) are for agent-suggested changes.</p>\
<form hx-post=\"/ui/prompts/{agent_id}/edit\">\
<label for=\"agent-prompt\">Prompt text</label>\
<textarea id=\"agent-prompt\" name=\"content\" rows=\"12\" placeholder=\"Write this agent's prompt here…\">{prompt}</textarea>\
<button type=\"submit\" class=\"primary\">Save prompt</button></form></section>\
<section aria-labelledby=\"exp-h\"><h2 id=\"exp-h\">Experiences</h2>\
<p class=\"meta\">This agent's personal notebook: lessons it keeps from working on this project — undocumented library bugs, codebase quirks, workarounds, personal flare. It curates them during runs (remember/forget) and they're injected into its context next time (~10% of a model window). You can edit or delete anything here.</p>\
<div id=\"experiences-list\">{exp_fragment}</div></section>",
        name = esc(&agent.name),
        role = esc(agent.role.as_str()),
        project = esc(&project_name),
        status = if agent.active { "Active" } else { "Inactive" },
        qa_pass = agent.score.qa_pass_rate * 100.0,
        tokens = agent.score.tokens_per_success,
        loops = agent.score.loop_incidents,
        stack = esc(&agent.stack_fit.join(", ")),
        agent_id = agent.id,
        prompt = esc(&prompt),
        prompt_meta = prompt_meta,
        prompt_versions = agent_prompt_versions_section(prompts, agent),
        skills_html = skills_html,
        exp_fragment = experiences_fragment(&agent.id, experiences, used_chars),
    );
    page(&format!("Agent {}", agent.name), "/agents", "/agents", &body, shell)
}

pub fn router_main(
    accounts: &[AccountView],
    by_account: &[(String, u64, u64, f64)],
    by_model: &[(String, u64, u64, f64)],
    totals: (u64, u64, f64),
) -> String {
    let mut rows = String::new();
    for a in accounts {
        let toggle = if a.enabled {
            format!(r##"<form hx-post="/ui/router/accounts/{}/disable" hx-target="#router-main" hx-swap="outerHTML"><button id="btn-disable-{}" type="submit">Disable</button></form>"##, a.id, a.id)
        } else {
            format!(r##"<form hx-post="/ui/router/accounts/{}/enable" hx-target="#router-main" hx-swap="outerHTML"><button id="btn-enable-{}" class="primary" type="submit">Enable</button></form>"##, a.id, a.id)
        };
        rows.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}{}</td></tr>",
            esc(&a.name),
            esc(&a.endpoint),
            if a.key_configured { "Configured" } else { "Missing" },
            if a.enabled { "Enabled" } else { "Disabled" },
            esc(&a.models.join(", ")),
            a.consecutive_errors,
            esc(a.cooldown_until.as_deref().unwrap_or("—")),
            toggle,
            format!(r##"<form hx-post="/ui/router/accounts/{}/test" hx-target="#router-main" hx-swap="outerHTML"><button id="btn-test-{}" type="submit">Test connection</button></form>"##, a.id, a.id),
        ));
    }
    let mut acct_rows = String::new();
    for (id, inp, out, cost) in by_account {
        acct_rows.push_str(&format!("<tr><td>{}</td><td>{}</td><td>{}</td><td>{:.4}</td></tr>", esc(id), inp, out, cost));
    }
    let mut model_rows = String::new();
    for (m, inp, out, cost) in by_model {
        model_rows.push_str(&format!("<tr><td>{}</td><td>{}</td><td>{}</td><td>{:.4}</td></tr>", esc(m), inp, out, cost));
    }
    let body = format!(
        r##"<div id="router-main">
<h1 class="sr-only">Router</h1>
<section aria-labelledby="pool-h"><h2 id="pool-h">Account pool</h2>
<table><caption>Upstream accounts (keys are write-only and never shown)</caption>
<thead><tr><th scope="col">Account</th><th scope="col">Endpoint</th><th scope="col">Key</th><th scope="col">State</th><th scope="col">Models</th><th scope="col">Consecutive errors</th><th scope="col">Cooldown until</th><th scope="col">Actions</th></tr></thead>
<tbody>{rows}</tbody></table></section>
<section aria-labelledby="add-h"><h2 id="add-h">Add account</h2>
<form hx-post="/ui/router/accounts" hx-target="#router-main" hx-swap="outerHTML">
<label for="acc-name">Account name</label>
<input id="acc-name" name="name" type="text" required autocomplete="off">
<label for="acc-endpoint">Endpoint (OpenAI-compatible base URL)</label>
<input id="acc-endpoint" name="endpoint" type="url" required placeholder="https://openrouter.ai/api/v1" autocomplete="off">
<label for="acc-key">API key (write-only; stored on the host, never displayed)</label>
<input id="acc-key" name="api_key" type="password" required autocomplete="off">
<label for="acc-models">Models (comma-separated)</label>
<input id="acc-models" name="models" type="text" autocomplete="off">
<button id="btn-add-account" class="primary" type="submit">Add account</button>
</form></section>
<section aria-labelledby="usage-h"><h2 id="usage-h">Token spend</h2>
<p class="meta">Totals — input: {ti} tokens · output: {to} tokens · cost: ${tc:.4}</p>
<table><caption>Usage by account</caption><thead><tr><th scope="col">Account</th><th scope="col">Input tokens</th><th scope="col">Output tokens</th><th scope="col">Cost (USD)</th></tr></thead><tbody>{acct}</tbody></table>
<table><caption>Usage by model</caption><thead><tr><th scope="col">Model</th><th scope="col">Input tokens</th><th scope="col">Output tokens</th><th scope="col">Cost (USD)</th></tr></thead><tbody>{model}</tbody></table>
</section>
</div>"##,
        rows = rows,
        acct = acct_rows,
        model = model_rows,
        ti = totals.0,
        to = totals.1,
        tc = totals.2,
    );
    body
}

pub fn router_page(
    accounts: &[AccountView],
    by_account: &[(String, u64, u64, f64)],
    by_model: &[(String, u64, u64, f64)],
    totals: (u64, u64, f64),
    shell: &ShellContext,
) -> String {
    page("Router", "/router", "/router", &router_main(accounts, by_account, by_model, totals), shell)
}

/// First-run setup wizard (spec §7): a provider account is a hard
/// prerequisite, so until one exists the UI gates here instead of
/// showing the board. `error` re-renders the form with a banner after a
/// failed add (the hidden `then=/` field makes the handler redirect to
/// the board on success).
pub fn setup_main(error: Option<&str>) -> String {
    let banner = match error {
        Some(e) if !e.trim().is_empty() => {
            format!(r##"<p role="alert" class="error">{}</p>"##, esc(e))
        }
        _ => String::new(),
    };
    format!(
        r##"<div id="setup-main">
<h1>Connect a model provider to start</h1>
{banner}
<p>agent-factory's agents — PM, designer, dev, QA, DevOps, HR — run through the model router, so the factory needs at least one LLM provider account before the board opens. Add an OpenAI-compatible endpoint and API key below. The key is stored on this host only (write-only, never shown) and never enters a container or a model's context.</p>
<section aria-labelledby="add-h"><h2 id="add-h">Add provider account</h2>
<form hx-post="/ui/router/accounts" hx-target="#setup-main" hx-swap="outerHTML">
<input type="hidden" name="then" value="/">
<label for="acc-name">Account name</label>
<input id="acc-name" name="name" type="text" required autocomplete="off">
<label for="acc-endpoint">Endpoint (OpenAI-compatible base URL)</label>
<input id="acc-endpoint" name="endpoint" type="url" required placeholder="https://openrouter.ai/api/v1" autocomplete="off">
<label for="acc-key">API key (write-only; stored on the host, never displayed)</label>
<input id="acc-key" name="api_key" type="password" required autocomplete="off">
<label for="acc-models">Models (comma-separated)</label>
<input id="acc-models" name="models" type="text" autocomplete="off">
<button id="btn-add-account" class="primary" type="submit">Add account — open the board</button>
</form></section>
<p class="meta">Adding the account opens the board automatically. More accounts (fallbacks, free models) can be added any time on the <a href="/router">Router page</a>.</p>
</div>"##
    )
}

pub fn setup_page(error: Option<&str>, shell: &ShellContext) -> String {
    page("Setup", "/setup", "/setup", &setup_main(error), shell)
}

/// Default team a project is expected to have (spec §5–§6): the PM is a
/// host-side orchestrator service, so the per-project container roster is
/// Designer, Dev ×2, QA, DevOps, HR.
fn team_counts(p: &Project, agents: &[Agent]) -> Vec<(&'static str, usize)> {
    use factory_domain::AgentRole::*;
    [("Dev", Dev), ("Designer", Designer), ("QA", Qa), ("DevOps", DevOps), ("HR", Hr)]
        .iter()
        .map(|(label, role)| {
            let n = agents.iter().filter(|a| a.project_id == p.id && a.role == *role).count();
            (*label, n)
        })
        .collect()
}

fn team_complete(p: &Project, agents: &[Agent]) -> bool {
    team_counts(p, agents).iter().all(|(_, n)| *n > 0)
}

/// One release row on the Deployments tab.
pub struct DeploymentCard {
    pub id: String,
    pub ref_label: String,
    pub title: String,
    pub stage_label: String,
    pub stage_class: String,
    pub commit: String,
    pub tickets: Vec<String>,
    pub artifacts: Vec<ArtifactView>,
    pub preview_url: String,
    pub created_label: String,
    pub released_label: String,
    pub log: String,
    pub can_promote: bool,
    pub is_failed: bool,
}

/// A release artifact as the tab links it: preview site, APK, IPA, file.
pub struct ArtifactView {
    pub name: String,
    pub label: String,
    pub kind: String,
    pub href: String,
    pub size_label: String,
}

#[derive(Default)]
pub struct DeploymentsView {
    pub has_project: bool,
    pub project_id: String,
    pub project_name: String,
    pub integration: String,
    pub preview_branch: String,
    pub prod_branch: String,
    pub preview_url: String,
    pub preview_command: String,
    pub artifact_glob: String,
    pub dev_ahead: usize,
    pub dev_commits: Vec<(String, String)>,
    pub unreleased: Vec<String>,
    pub releases: Vec<DeploymentCard>,
    pub building: bool,
}

/// The Deployments tab body: the dev → preview → production strip,
/// what is waiting on dev, and every release with its artifacts.
pub fn deployments_main(v: &DeploymentsView) -> String {
    if !v.has_project {
        return r##"<div id="deployments-main"><h1>Deployments</h1>
<p class="meta">Pick a project in the topbar to see its previews and releases. A project ships on three branches: work lands on its integration branch, a release builds a preview (with an APK or a preview URL you can open), and promoting it lands the same commit on production.</p></div>"##
            .to_string();
    }
    let poll = if v.building {
        r##" hx-get="/partials/deployments" hx-trigger="every 4s" hx-swap="outerHTML""##
    } else {
        ""
    };
    let dev_commits = if v.dev_commits.is_empty() {
        r##"<li class="meta">No commits ahead of production.</li>"##.to_string()
    } else {
        v.dev_commits
            .iter()
            .map(|(sha, subject)| {
                format!(
                    r##"<li><code>{}</code> {}</li>"##,
                    esc(sha),
                    esc(subject)
                )
            })
            .collect::<Vec<_>>()
            .join("")
    };
    let unreleased = if v.unreleased.is_empty() {
        r##"<p class="meta">Every ticket the factory finished is already in a release.</p>"##.to_string()
    } else {
        // Newest first, capped: a long history must not push the release
        // form off the page.
        let recent: Vec<String> = v
            .unreleased
            .iter()
            .rev()
            .take(12)
            .map(|r| format!(r##"<span class="chip">{}</span>"##, esc(r)))
            .collect();
        let more = v.unreleased.len().saturating_sub(12);
        let more_html = if more > 0 {
            format!(r##" <span class="meta">+{more} more</span>"##)
        } else {
            String::new()
        };
        format!(
            r##"<p class="meta">{} finished ticket(s) waiting for a release — newest: {}{}</p>"##,
            v.unreleased.len(),
            recent.join(""),
            more_html
        )
    };
    let stage_hint = if v.building {
        "Building the preview — this page refreshes itself."
    } else {
        "Stage a release to build a preview from the integration branch."
    };
    let mut cards = String::new();
    if v.releases.is_empty() {
        cards.push_str(r##"<p class="meta">No releases yet. Finish a ticket, then stage its preview above.</p>"##);
    }
    for r in &v.releases {
        let tickets = if r.tickets.is_empty() {
            String::new()
        } else {
            format!(
                r##"<p class="meta">Tickets: {}</p>"##,
                r.tickets
                    .iter()
                    .map(|t| format!(r##"<span class="chip">{}</span>"##, esc(t)))
                    .collect::<Vec<_>>()
                    .join("")
            )
        };
        let preview_link = if r.preview_url.is_empty() {
            String::new()
        } else {
            format!(
                r##"<p class="meta"><a href="{}" target="_blank" rel="noopener">Open preview site</a></p>"##,
                esc(&r.preview_url)
            )
        };
        let mut artifacts = String::new();
        for a in &r.artifacts {
            let size = if a.size_label.is_empty() {
                String::new()
            } else {
                format!(r##" <span class="meta">({})</span>"##, esc(&a.size_label))
            };
            artifacts.push_str(&format!(
                r##"<li><span class="chip chip-{}">{}</span> <a href="{}" target="_blank" rel="noopener">{}</a>{}</li>"##,
                esc(&a.kind),
                esc(&a.label),
                esc(&a.href),
                esc(&a.name),
                size
            ));
        }
        let artifacts_html = if artifacts.is_empty() {
            String::new()
        } else {
            format!(
                r##"<h4 class="meta">Artifacts</h4><ul class="release-artifacts">{artifacts}</ul>"##
            )
        };
        let promote = if r.can_promote {
            format!(
                r##"<form hx-post="/ui/releases/{id}/promote" hx-target="#deployments-main" hx-swap="outerHTML"><button class="primary" id="btn-promote-{id}" type="submit">Promote to production</button></form>"##,
                id = r.id
            )
        } else if r.is_failed {
            r##"<span class="meta">Fix the cause, then stage a new release.</span>"##.to_string()
        } else if r.stage_class == "done" {
            format!(
                r##"<span class="meta">Live since {}</span>"##,
                esc(&r.released_label)
            )
        } else {
            String::new()
        };
        let log = if r.log.is_empty() {
            String::new()
        } else {
            format!(
                r##"<details class="release-log"><summary>Build log</summary><pre>{}</pre></details>"##,
                esc(&r.log)
            )
        };
        cards.push_str(&format!(
            r##"<article class="card release-card">
<h3><span class="tref">{ref_label}</span> {title} <span class="chip chip-{stage_class}">{stage_label}</span></h3>
<p class="meta">Commit <code>{commit}</code> · staged {created}</p>
{tickets}{preview_link}{artifacts_html}
<div class="actions">{promote}<form hx-post="/ui/releases/{id}/delete" hx-target="#deployments-main" hx-swap="outerHTML"><button class="danger" id="btn-release-delete-{id}" type="submit">Forget release</button></form></div>
{log}
</article>"##,
            ref_label = esc(&r.ref_label),
            title = esc(&r.title),
            stage_class = esc(&r.stage_class),
            stage_label = esc(&r.stage_label),
            commit = esc(&r.commit),
            created = esc(&r.created_label),
            tickets = tickets,
            preview_link = preview_link,
            artifacts_html = artifacts_html,
            promote = promote,
            id = r.id,
            log = log,
        ));
    }
    format!(
        r##"<div id="deployments-main"{poll}>
<h1>Deployments — {project}</h1>
<ol class="release-strip" aria-label="Release stages">
<li class="strip-step"><span class="chip">Local</span><span class="meta">{integration} · {ahead} commit(s) not released</span></li>
<li class="strip-step"><span class="chip chip-run">Preview</span><span class="meta">{preview_branch} · {stage_hint}</span></li>
<li class="strip-step"><span class="chip chip-done">Production</span><span class="meta">{prod_branch} · promotion is a human call</span></li>
</ol>
<section class="card"><h2>Local — not released yet</h2>
<p class="meta">Finished work on <code>{integration}</code> in your clone. Nothing here is public: a release is what puts it in front of a reviewer on <code>{preview_branch}</code>.</p>
{unreleased}
<ul class="dev-commits">{dev_commits}</ul>
<form class="release-form" hx-post="/ui/projects/{project_id}/releases" hx-target="#deployments-main" hx-swap="outerHTML">
<button class="primary" id="btn-stage-release" type="submit">Stage preview release</button>
<p class="meta">Stages a preview from <code>{integration}</code> on <code>{preview_branch}</code>, runs the preview command and keeps its artifacts (APK, IPA, build output). The PM names the release from the tickets it contains. Nothing reaches <code>{prod_branch}</code> until you promote it.</p>
</form></section>
<h2>Releases</h2>
{cards}
</div>"##,
        poll = poll,
        project = esc(&v.project_name),
        integration = esc(&v.integration),
        preview_branch = esc(&v.preview_branch),
        prod_branch = esc(&v.prod_branch),
        ahead = v.dev_ahead,
        stage_hint = stage_hint,
        unreleased = unreleased,
        dev_commits = dev_commits,
        project_id = esc(&v.project_id),
        cards = cards,
    )
}

pub fn deployments_page(v: &DeploymentsView, shell: &ShellContext) -> String {
    page("Deployments", "/deployments", "/deployments", &deployments_main(v), shell)
}

pub fn projects_main(
    projects: &[Project],
    agents: &[Agent],
    git_lines: &std::collections::HashMap<String, String>,
) -> String {
    let mut cards = String::new();
    for p in projects {
        let counts = team_counts(p, agents);
        let team = if team_complete(p, agents) {
            let parts: Vec<String> = counts.iter().filter(|(_, n)| *n > 0).map(|(label, n)| format!("{label} ×{n}")).collect();
            format!(r##"Team set up ({}) — <a href="/agents">see Agents</a>"##, parts.join(" · "))
        } else {
            "Team not set up yet".to_string()
        };
        let setup_btn = if team_complete(p, agents) {
            String::new()
        } else {
            format!(
                r##"<form hx-post="/ui/projects/{id}/setup-team" hx-target="#projects-main" hx-swap="outerHTML"><button id="btn-setup-team-{id}" class="primary" type="submit">Set up project team</button></form>"##,
                id = p.id
            )
        };
        let (est_t, est_f) = match p.profile.estimation_type {
            EstimationType::TShirt => (" selected", ""),
            EstimationType::Fibonacci => ("", " selected"),
        };
        let git_line = git_lines.get(&p.id).cloned().unwrap_or_default();
        let git_line_html = if git_line.is_empty() {
            String::new()
        } else {
            format!(r##"<p class="meta">{}</p>"##, esc(&git_line))
        };
        cards.push_str(&format!(
            r##"<article class="card"><h3>{name}</h3>
<p class="meta">Path: {path}</p>
<p class="meta">Image: {image}</p>
<p class="meta">Test: {test}</p>
<p class="meta">Lint: {lint}</p>
<p class="meta">{team}</p>
{git_line_html}
<div class="actions">{setup_btn}<form hx-post="/ui/projects/{id}/devops" hx-target="#projects-main" hx-swap="outerHTML"><button id="btn-devops-{id}" type="submit">Run DevOps profiler</button></form><form hx-post="/ui/projects/{id}/import-git" hx-target="#projects-main" hx-swap="outerHTML"><label class="sr-only" for="import-subdir-{id}">Only import commits touching this folder (blank = remembered folder, else whole repo)</label><input class="import-subdir" id="import-subdir-{id}" name="subdir" type="text" autocomplete="off" placeholder="Only folder (blank = remembered/whole repo)"><button type="submit" id="btn-import-git-{id}">Import git history</button></form><form hx-post="/ui/projects/{id}/sync-git" hx-target="#projects-main" hx-swap="outerHTML"><input type="hidden" name="subdir" value=""><button type="submit" id="btn-sync-git-{id}">Sync git</button></form><form hx-post="/ui/projects/{id}/estimation" hx-target="#projects-main" hx-swap="outerHTML"><label class="sr-only" for="est-{id}">Estimation type for this project</label><select id="est-{id}" name="estimation_type"><option value="tshirt"{est_t}>T-shirt S/M/L</option><option value="fibonacci"{est_f}>Fibonacci 1–89</option></select><button type="submit" id="btn-est-{id}">Apply estimation</button></form></div>
<p class="meta">DevOps profiler inspects the repo (on the project's latest ticket) and proposes profile changes for your confirmation. A committed <code>.factory/profile.toml</code> is loaded automatically at onboarding instead.</p>
<p class="meta">Import git history reads this repo's log and files each stretch of work as a numbered ticket (LD-42-style refs from the project acronym; same-topic commits cluster into one, keeping the real commit dates). <strong>Sync git</strong> re-scans later (the remembered folder scope): every commit without a ticket gets one, numbered next — including commits other apps landed since. Tracked commits are skipped, and each one carries its ticket ref as a <strong>git note</strong> (<code>git log --show-notes</code>) — non-destructive, history is never rewritten. In a monorepo, name the app's folder to import just that part.</p>
<p class="meta">Estimation: T-shirt (S=2, M=5, L=13) or fine-grained Fibonacci (1, 2, 3, 5, 8, 13, 21, 34, 55, 89). Switching migrates this project's ticket sizes to the shared numeric scale.</p>
<details class="deploy-settings"><summary>Deploy settings — dev → preview → production</summary>
<form hx-post="/ui/projects/{id}/deploy" hx-target="#projects-main" hx-swap="outerHTML">
<div class="deploy-grid">
<label for="dep-int-{id}">Integration branch (finished work)</label>
<input id="dep-int-{id}" name="integration_branch" type="text" autocomplete="off" value="{dep_int}" placeholder="dev">
<label for="dep-prev-{id}">Preview branch</label>
<input id="dep-prev-{id}" name="preview_branch" type="text" autocomplete="off" value="{dep_prev}" placeholder="preview">
<label for="dep-prod-{id}">Production branch</label>
<input id="dep-prod-{id}" name="prod_branch" type="text" autocomplete="off" value="{dep_prod}" placeholder="main">
<label for="dep-url-{id}">Preview URL (website preview, TestFlight link…)</label>
<input id="dep-url-{id}" name="preview_url" type="url" autocomplete="off" value="{dep_url}" placeholder="https://preview.example.com">
<label for="dep-cmd-{id}">Preview build command (optional)</label>
<input id="dep-cmd-{id}" name="preview_command" type="text" autocomplete="off" value="{dep_cmd}" placeholder="npm run build">
<label for="dep-glob-{id}">Artifact pattern (APK/IPA/build output)</label>
<input id="dep-glob-{id}" name="artifact_glob" type="text" autocomplete="off" value="{dep_glob}" placeholder="app/build/outputs/apk/release/*.apk">
</div>
<button type="submit" id="btn-save-deploy-{id}">Save deploy settings</button>
<p class="meta">Finished tickets merge to the integration branch. A release builds the preview branch (command + artifacts) for review on the <a href="/deployments">Deployments tab</a>; promoting merges that exact commit to production. Nothing is force-pushed and no history is rewritten.</p>
</form>
</details>
</article>"##,
            name = esc(&p.name),
            path = esc(&p.path),
            image = esc(&p.profile.image),
            test = esc(&p.profile.test_command),
            lint = esc(&p.profile.lint_command),
            team = team,
            setup_btn = setup_btn,
            git_line_html = git_line_html,
            est_t = est_t,
            est_f = est_f,
            dep_int = esc(&p.profile.deploy.integration_branch),
            dep_prev = esc(&p.profile.deploy.preview_branch),
            dep_prod = esc(&p.profile.deploy.prod_branch),
            dep_url = esc(&p.profile.deploy.preview_url),
            dep_cmd = esc(&p.profile.deploy.preview_command),
            dep_glob = esc(&p.profile.deploy.artifact_glob),
            id = p.id,
        ));
    }
    let body = format!(
        r##"<div id="projects-main"><h1 class="sr-only">Projects</h1>{cards}
<section aria-labelledby="addp-h"><h2 id="addp-h">Add project</h2>
<p class="meta">Point the factory at a git clone it can see (WSL-native path in Podman mode). Adding a project also <strong>sets up its default team</strong> — Designer, Dev ×2, QA, DevOps and HR agents (the PM is built into the orchestrator) — and loads the repo's <code>.factory/profile.toml</code> when present: leave image/test/lint on Auto/blank to use it.</p>
<form hx-post="/ui/projects" hx-target="#projects-main" hx-swap="outerHTML">
<label for="pj-name">Project name</label>
<input id="pj-name" name="name" type="text" required autocomplete="off">
<label for="pj-path">Mirror clone path (WSL-native)</label>
<input id="pj-path" name="path" type="text" required autocomplete="off">
<label for="pj-image">Container image (Auto = .factory/profile.toml, else base)</label>
<select id="pj-image" name="image">
<option value="" selected>Auto — .factory/profile.toml (else base)</option>
<option value="localhost/agent-factory-base:v1">base</option>
<option value="localhost/agent-factory-node:v1">node</option>
<option value="localhost/agent-factory-python:v1">python</option>
<option value="localhost/agent-factory-rust:v1">rust</option>
<option value="localhost/agent-factory-go:v1">go</option>
</select>
<label for="pj-test">Test command (blank = Auto from .factory/profile.toml)</label>
<input id="pj-test" name="test_command" type="text" autocomplete="off">
<label for="pj-lint">Lint command (blank = Auto from .factory/profile.toml)</label>
<input id="pj-lint" name="lint_command" type="text" autocomplete="off">
<label for="pj-est">Estimation type</label>
<select id="pj-est" name="estimation_type">
<option value="tshirt" selected>T-shirt (S/M/L)</option>
<option value="fibonacci">Fibonacci (1, 2, 3, 5, 8, 13, 21, 34, 55, 89)</option>
</select>
<label for="pj-subdir">Git folder scope (monorepo app folder; blank = whole repo)</label>
<input id="pj-subdir" name="git_subdir" type="text" autocomplete="off" placeholder="e.g. frontends/laws-diff">
<button id="btn-add-project" class="primary" type="submit">Add project — and set up its team</button>
</form></section>
</div>"##,
        cards = cards
    );
    body
}

pub fn projects_page(
    projects: &[Project],
    agents: &[Agent],
    git_lines: &std::collections::HashMap<String, String>,
    shell: &ShellContext,
) -> String {
    page(
        "Projects",
        "/projects",
        "/projects",
        &projects_main(projects, agents, git_lines),
        shell,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_domain::{Priority, Project, Profile, Ticket, ModelPolicy, BudgetConfig};

    fn fixture_ticket() -> Ticket {
        let mut t = Ticket::new("t-1", "demo", "p-1", 2, Priority::Normal);
        t.description = "demo ticket".into();
        t.constraints = "none".into();
        t.acceptance_criteria = vec!["it works".into()];
        t
    }

    /// Keyboard/screen-reader smoke pass (acceptance §11.4 structural checks):
    /// every page has lang, landmarks, skip link, throttled live region,
    /// labelled controls and real buttons.
    #[test]
    fn pages_have_a11y_structure() {
        let project = Project {
            id: "p-1".into(), name: "proj".into(), path: "/tmp/proj".into(),
            profile: Profile {
                image: "localhost/agent-factory-base:v1".into(),
                test_command: String::new(), lint_command: String::new(),
                budgets: BudgetConfig::for_size(2),
                model_policy: ModelPolicy::default(),
                estimation_type: EstimationType::TShirt,
                git_subdir: String::new(),
                deploy: factory_domain::DeployConfig::default(),
            },
        };
        let t = fixture_ticket();
        let infos = std::collections::HashMap::new();
        let setup = BoardSetup { has_project: true, has_team: true };
        let shell = ShellContext {
            projects: vec![project.clone()],
            current_project_id: Some(project.id.clone()),
        };
        let pages = [
            board_page(&[t.clone()], &infos, &setup, &shell, &BoardReleases::default()),
            pm_chat_page(&PmChatData { projects: vec![project.clone()], ..Default::default() }, &shell),
            ticket_page(&TicketPageData {
                ticket: t,
                estimation_type: EstimationType::TShirt,
                design_summary: String::new(), design_decisions: Vec::new(),
                design_api_notes: String::new(), design_visual_mock: String::new(),
                design_version: 0, questions: Vec::new(), events: Vec::new(),
                current_action: String::new(), current_agent: String::new(),
                steps_used: 0, steps_max: 5, tokens_used: 0, tokens_max: 1000,
                elapsed_label: String::new(), diff_stat: String::new(),
                blocked_reason: String::new(), qa_criteria: Vec::new(),
                paused: false, profile_proposal: String::new(),
                chat: Vec::new(), subagents: std::collections::HashMap::new(),
            }, &shell),
            agents_page(&[], &[], &std::collections::HashMap::new(), &[project.clone()], &shell),
            router_page(&[], &[], &[], (0, 0, 0.0), &shell),
            projects_page(&[project.clone()], &[], &std::collections::HashMap::new(), &shell),
            setup_page(None, &shell),
            deployments_page(&DeploymentsView {
                has_project: true,
                project_id: project.id.clone(),
                project_name: "proj".into(),
                integration: "dev".into(),
                preview_branch: "preview".into(),
                prod_branch: "main".into(),
                ..Default::default()
            }, &shell),
        ];
        for html in &pages {
            assert!(html.contains("<html lang=\"en\">"), "missing lang");
            assert!(html.contains("skip-link"), "missing skip link");
            assert!(html.contains("<main"), "missing main landmark");
            assert!(html.contains("aria-live=\"polite\""), "missing live region");
            assert!(!html.contains("onclick"), "no inline click handlers");
        }
        let board = board_page(&[], &infos, &setup, &shell, &BoardReleases::default());
        // Intake lives on the PM chat tab (grill-before-create): the
        // board carries no new-ticket button — the PM chat is reached
        // from the topbar tab; no dialog rides on the board.
        assert!(!board.contains("+ New ticket"), "board must not carry a new-ticket button");
        assert!(!board.contains("talk to the PM"), "board must not carry a talk-to-PM button");
        assert!(!board.contains("nt-dialog"), "board must not carry the intake dialog");
        assert!(CSS.contains("dialog:not([open])"), "closed dialogs must never paint");
        assert!(!PAGE_JS.contains("showModal"), "board must not wire dialog opening");
        assert!(CSS.contains(".board-wrap"), "board wrap layout missing");
        assert!(CSS.contains("overflow-y:auto"), "columns must scroll internally");
        assert!(CSS.contains("position:sticky"), "column headers must stick while scrolling");
        assert!(board.contains("hx-swap=\"outerHTML\""), "board refresh must replace (outerHTML), never nest a duplicate board");
        // PM chat start: one labelled chat composer (no form fields);
        // the PM estimates and grills inline in the permanent log.
        let pm_start = pm_chat_main(&PmChatData { projects: vec![project.clone()], ..Default::default() });
        assert!(pm_start.contains("for=\"pm-message\""), "pm chat composer must be labelled");
        assert!(pm_start.contains("Message the PM"), "pm start must open as a chat");
        // Project selection is global, in the topbar — never a field
        // next to the chat composer.
        assert!(!pm_start.contains("name=\"project_id\""), "project must not be chosen inside the chat composer");
        assert!(!pm_start.contains("for=\"pm-project\""), "no project picker inside the pm chat");
        // The topbar picker lives in the full page shell, not the chat fragment.
        let all_full = pages.join("");
        assert!(all_full.contains("for=\"topbar-project\""), "topbar must carry the project picker");
        assert!(all_full.contains("action=\"/ui/project\""), "topbar picker must post to the project switch");
        assert!(pm_start.contains("name=\"image\""), "pm composer must offer image attach");
        // ChatGPT-style composer: one pill, circular icon attach +
        // circular send — never a nested boxed row or a giant text button.
        assert!(pm_start.contains("class=\"send-btn\""), "send must be the round icon button");
        assert!(pm_start.contains("aria-label=\"Send\""), "icon send button must keep its accessible name");
        assert!(pm_start.contains("image-attach-btn"), "attach must be the round icon button");
        assert!(pm_start.contains("class=\"image-preview\""), "picked image must preview as a chip above the textarea");
        assert!(CSS.contains(".send-btn"), "round send button CSS missing");
        assert!(CSS.contains("border-radius:999px"), "composer buttons must be circular");
        assert!(!CSS.contains(".composer-row{background"), "composer row must not be a nested grey box");
        assert!(PAGE_JS.contains("preview-chip"), "image preview chip must be wired");
        assert!(PAGE_JS.contains("syncComposer"), "composer must auto-grow + toggle send");
        assert!(CSS.contains(".chat-scroll"), "pm chat must scroll internally, not the page");
        assert!(CSS.contains("body:has(.pm-shell)"), "pm page must pin body height so the chat region, not the page, scrolls");
        assert!(PAGE_JS.contains("chat-input"), "chat composers must send on Enter");
        assert!(!pm_start.contains("Start grilling"), "no form hand-off — chat is the intake");
        assert!(!pm_start.contains("name=\"title\""), "no title field — the PM derives it from the message");
        assert!(!pm_start.contains("name=\"description\""), "no description field — the message is the description");
        assert!(!pm_start.contains("name=\"hint\""), "no hint field — natural chat carries context");
        assert!(!pm_start.contains("name=\"size\""), "humans never estimate size — the PM does");
        assert!(!pm_start.contains("name=\"priority\""), "humans never pick priority — the PM does");
        assert!(!pm_start.contains("for=\"pm-criteria\""), "criteria are PM-proposed in chat, not a human form");
        assert!(!pm_start.contains("for=\"pm-constraints\""), "constraints are PM-proposed in chat, not a human form");
        let all_pages = pages.join("");
        assert!(all_pages.contains("Ticket chat"), "ticket page must be a chat");
        assert!(all_pages.contains("Save triage"), "ticket page must let the human re-triage size/priority");
        assert!(all_pages.contains("Message this ticket"), "ticket chat composer must be present");
        assert!(!pm_start.contains("New tickets start here"), "no useless intro paragraph on the PM page");
        assert!(!pm_start.contains("Permanent conversation for"), "no permanent-conversation boilerplate on the PM page");
        // PM chat draft: summary card, chat bubbles, reply composer,
        // ask-the-PM skip and discard affordances.
        let pm_draft = pm_chat_main(&PmChatData {
            projects: vec![project.clone()],
            draft: Some(PmDraftView {
                id: "draft-1".into(),
                ticket: fixture_ticket(),
                project_name: "proj".into(),
                estimation_type: EstimationType::TShirt,
                history: vec![
                    crate::state::ChatTurn::Pm("What must not change (constraints)?".into()),
                    crate::state::ChatTurn::You("Nothing critical".into()),
                ],
                show_preview: false,
                forced_chat: false,
            }),
            ..Default::default()
        });
        assert!(pm_draft.contains("for=\"pm-reply\""), "draft chat must carry the reply composer");
        assert!(pm_draft.contains("Reply to the PM"), "composer must be labelled for the human");
        assert!(!pm_draft.contains("Send answer"), "no per-question answer form — one chat composer");
        assert!(!pm_draft.contains("Ask the PM to create it anyway"), "no skip panel under the chat — the ask happens in chat");
        assert!(!pm_draft.contains("Discard draft"), "no discard button under the chat — discard happens in chat");
        assert!(pm_draft.contains("Grilling conversation"), "draft chat log must be labelled");
        // Checklist met: the chat swaps to the ticket preview with
        // Accept/Back — and no composer at all (not before).
        let mut ready_ticket = fixture_ticket();
        ready_ticket.pm_checklist_met = true;
        let pm_preview = pm_chat_main(&PmChatData {
            projects: vec![project.clone()],
            draft: Some(PmDraftView {
                id: "draft-2".into(),
                ticket: ready_ticket.clone(),
                project_name: "proj".into(),
                estimation_type: EstimationType::TShirt,
                history: vec![crate::state::ChatTurn::Pm("Done — here's the ticket.".into())],
                show_preview: true,
                forced_chat: false,
            }),
            ..Default::default()
        });
        assert!(pm_preview.contains("Ticket preview"), "ready draft must swap to the ticket preview");
        assert!(pm_preview.contains("Accept — create ticket"), "preview must offer Accept");
        assert!(pm_preview.contains("Back to chat"), "preview must offer Back to chat");
        assert!(!pm_preview.contains("for=\"pm-reply\""), "preview replaces the composer");
        // Back on the preview: chat again, summary offers Review ticket.
        let pm_forced = pm_chat_main(&PmChatData {
            projects: vec![project.clone()],
            draft: Some(PmDraftView {
                id: "draft-3".into(),
                ticket: ready_ticket,
                project_name: "proj".into(),
                estimation_type: EstimationType::TShirt,
                history: vec![crate::state::ChatTurn::Pm("What should I change?".into())],
                show_preview: false,
                forced_chat: true,
            }),
            ..Default::default()
        });
        assert!(pm_forced.contains("for=\"pm-reply\""), "forced chat keeps the composer");
        assert!(pm_forced.contains("Review ticket"), "forced-chat summary must offer Review ticket");
        // Sidebar rail: the project's created tickets + in-flight grills.
        let ft = fixture_ticket();
        let pm_side = pm_chat_main(&PmChatData {
            projects: vec![project.clone()],
            tickets: vec![ft.clone()],
            drafts: vec![("draft-9".into(), "Halfway grill".into())],
            ..Default::default()
        });
        assert!(pm_side.contains("pm-side"), "pm chat must carry the ticket sidebar");
        assert!(pm_side.contains(&format!("href=\"/tickets/{}\"", ft.id)), "sidebar must link created tickets");
        assert!(pm_side.contains("Grills in progress"), "sidebar must list in-flight grills");
        assert!(pm_side.contains("/pm?draft=draft-9"), "sidebar grill must resume the draft");
        let grills_at = pm_side.find("Grills in progress").unwrap();
        let tickets_at = pm_side.find(&format!("href=\"/tickets/{}\"", ft.id)).unwrap();
        assert!(grills_at < tickets_at, "grills must sit above created tickets in the sidebar");

        // Board CSS: exactly seven columns in a row — never auto-fit wrapping
        // (Done used to wrap underneath on narrower viewports).
        assert!(CSS.contains("repeat(7,minmax(12rem,1fr))"), "board must be a fixed 7-column row");
        assert!(!CSS.contains("auto-fit"), "board must not wrap columns");

        // Getting-started strip appears while setup is incomplete.
        let bare = BoardSetup::default();
        let b2 = board_page(&[], &infos, &bare, &shell, &BoardReleases::default());
        assert!(b2.contains("Getting started"), "setup strip missing when nothing is configured");
        assert!(b2.contains("Add a project"), "setup strip must name the first step");
        // Setup wizard: the blocking first-run gate (no provider, no board).
        let su = setup_page(None, &shell);
        assert!(su.contains("Connect a model provider to start"), "setup wizard headline missing");
        assert!(su.contains("hx-post=\"/ui/router/accounts\""), "setup wizard must reuse the add-account form");
        assert!(su.contains("name=\"then\""), "setup form must post back to the board after adding");
        let su_err = setup_main(Some("endpoint unreachable"));
        assert!(su_err.contains("role=\"alert\""), "setup error must render an alert banner");
        assert!(su_err.contains("endpoint unreachable"), "setup error must show the message");
        // …and disappears once project + team + account exist.
        assert!(!board.contains("Getting started"), "setup strip must hide when configured");

        // Projects page offers team setup until the roster exists.
        let no_lines = std::collections::HashMap::new();
        assert!(projects_main(&[project.clone()], &[], &no_lines).contains("Set up project team"), "team setup button missing");
        assert!(projects_main(&[project], &[], &no_lines).contains("Auto — .factory/profile.toml"), "image select must default to profile auto-load");

        // Agents page explains the built-in PM and the empty roster.
        let ag = agents_page(&[], &[], &std::collections::HashMap::new(), &[], &ShellContext::default());
        assert!(ag.contains("built into the orchestrator"), "agents page must explain the PM");
        assert!(ag.contains("No agents yet"), "empty roster needs guidance");
    }

    #[test]
    fn board_columns_split_finished_work_by_release() {
        let mut done = fixture_ticket();
        done.stage = Stage::Done;
        done.number = 42;
        let tickets = vec![done];
        let prefix = "LD";

        // No release yet: finished work sits in Done.
        let cols = board_columns(&tickets, prefix, &BoardReleases::default());
        let names: Vec<&str> = cols.iter().map(|(n, _, _)| *n).collect();
        assert_eq!(
            names,
            ["Needs you", "Ready", "Agents working", "Blocked", "Done", "Staging", "Production"]
        );
        let done_col = cols.iter().find(|(_, id, _)| *id == "done").unwrap();
        assert_eq!(done_col.2.len(), 1);

        // In a preview: moves to Staging.
        let mut staging = BoardReleases::default();
        staging.by_ref.insert("LD-42".into(), ReleaseStage::Preview);
        let cols = board_columns(&tickets, prefix, &staging);
        assert_eq!(cols.iter().find(|(_, id, _)| *id == "done").unwrap().2.len(), 0);
        assert_eq!(cols.iter().find(|(_, id, _)| *id == "stage").unwrap().2.len(), 1);
        assert_eq!(cols.iter().find(|(_, id, _)| *id == "production").unwrap().2.len(), 0);

        // Building also counts as staging.
        let mut building = BoardReleases::default();
        building.by_ref.insert("LD-42".into(), ReleaseStage::Building);
        let cols = board_columns(&tickets, prefix, &building);
        assert_eq!(cols.iter().find(|(_, id, _)| *id == "stage").unwrap().2.len(), 1);

        // Promoted: moves to Production.
        let mut live = BoardReleases::default();
        live.by_ref.insert("LD-42".into(), ReleaseStage::Production);
        let cols = board_columns(&tickets, prefix, &live);
        assert_eq!(cols.iter().find(|(_, id, _)| *id == "stage").unwrap().2.len(), 0);
        assert_eq!(cols.iter().find(|(_, id, _)| *id == "production").unwrap().2.len(), 1);

        // A failed release puts the ticket back in Done.
        let mut failed = BoardReleases::default();
        failed.by_ref.insert("LD-42".into(), ReleaseStage::Failed);
        let cols = board_columns(&tickets, prefix, &failed);
        assert_eq!(cols.iter().find(|(_, id, _)| *id == "done").unwrap().2.len(), 1);
    }
}

/// Prompt-version history for one agent: its own versions plus the
/// shared role-level ones, one clean row per version (Role / State /
/// Created / Content preview). The effective (active) version is
/// marked; no wall of unrelated prompts.
fn agent_prompt_versions_section(prompts: &[PromptVersion], agent: &Agent) -> String {
    let active_id = effective_prompt_for(prompts, agent).map(|p| p.id.clone());
    let mut rows = String::new();
    for p in prompts.iter().filter(|p| {
        p.agent_role == agent.role
            && (p.agent_id.is_none() || p.agent_id.as_deref() == Some(agent.id.as_str()))
    }) {
        let state = if Some(&p.id) == active_id.as_ref() {
            "Active"
        } else if p.approved {
            "Approved"
        } else {
            "Pending"
        };
        let scope = if p.agent_id.is_some() {
            "this agent"
        } else {
            "all agents of this role"
        };
        rows.push_str(&format!(
            "<tr><td>{} — {}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(p.agent_role.as_str()),
            scope,
            state,
            p.created_at.format("%Y-%m-%d %H:%M"),
            esc(&p.content.chars().take(120).collect::<String>()),
        ));
    }
    if rows.is_empty() {
        return r##"<p class="meta">No prompt versions for this agent yet — saving a prompt above creates the first one.</p>"##.to_string();
    }
    format!(
        r##"<table><caption>Prompt versions for {}</caption>
<thead><tr><th scope="col">Role</th><th scope="col">State</th><th scope="col">Created</th><th scope="col">Content (preview)</th></tr></thead>
<tbody>{rows}</tbody></table>"##,
        esc(&agent.name)
    )
}

/// Fragment for the prompts section (HTMX swap target `#prompts`):
/// pending HR proposals only — version history lives on each agent page.
pub fn prompts_fragment(prompts: &[PromptVersion]) -> String {
    let mut pending = String::new();
    for p in prompts.iter().filter(|p| !p.approved) {
        pending.push_str(&format!(
            r##"<li><strong>{role}</strong> proposal {id}: <pre>{content}</pre>
<form hx-post="/ui/prompts/{id}/approve" hx-target="#prompts" hx-swap="innerHTML"><button id="btn-approve-{id}" class="primary" type="submit">Approve prompt</button></form>
<form hx-post="/ui/prompts/{id}/rollback" hx-target="#prompts" hx-swap="innerHTML"><button id="btn-rollback-{id}" type="submit">Roll back (reject)</button></form></li>"##,
            role = esc(p.agent_role.as_str()),
            id = p.id,
            content = esc(&p.content),
        ));
    }
    if pending.is_empty() {
        pending.push_str(r##"<p class="meta">No pending HR proposals.</p>"##);
    }
    format!("<ul>{pending}</ul>")
}
