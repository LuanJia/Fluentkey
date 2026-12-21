//! Markdown conversion utilities:
//! - Windows clipboard `HTML Format` (CF_HTML) -> Markdown (for Slack/browser/Notion copies)
//! - Markdown -> RTF (for Win32 RichEdit rendering in popups)
//! - Markdown -> HTML fragment & CF_HTML payload (for pasting formatted translations back)

use std::fmt::Write as _;

// ---------------------------------------------------------------------------
// 1. CF_HTML -> Markdown
// ---------------------------------------------------------------------------

/// Extract the HTML fragment from a Windows `HTML Format` (CF_HTML) payload
/// and convert it to Markdown if it contains meaningful rich formatting.
/// Returns `None` when the HTML carries no rich formatting (so callers can
/// fall back to exact plain text).
pub fn cf_html_to_markdown(cf_html: &str) -> Option<String> {
    let fragment = extract_cf_html_fragment(cf_html)?;
    if !has_rich_html_formatting(fragment) {
        return None;
    }
    let md = html_to_markdown(fragment);
    let trimmed = md.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn extract_cf_html_fragment(cf_html: &str) -> Option<&str> {
    const START_MARKER: &str = "<!--StartFragment-->";
    const END_MARKER: &str = "<!--EndFragment-->";
    if let Some(start) = cf_html.find(START_MARKER) {
        let content_start = start + START_MARKER.len();
        if let Some(rel_end) = cf_html[content_start..].find(END_MARKER) {
            return Some(&cf_html[content_start..content_start + rel_end]);
        }
    }
    let mut start_off: Option<usize> = None;
    let mut end_off: Option<usize> = None;
    for line in cf_html.lines().take(12) {
        if let Some(v) = line.strip_prefix("StartFragment:") {
            start_off = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("EndFragment:") {
            end_off = v.trim().parse().ok();
        }
    }
    let (s, e) = (start_off?, end_off?);
    if s < e && e <= cf_html.len() && cf_html.is_char_boundary(s) && cf_html.is_char_boundary(e) {
        Some(&cf_html[s..e])
    } else {
        None
    }
}

fn has_rich_html_formatting(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    for needle in [
        "<strong",
        "<b>",
        "<b ",
        "<em",
        "<i>",
        "<i ",
        "<s>",
        "<s ",
        "<del",
        "<strike",
        "<code",
        "<pre",
        "<ul",
        "<ol",
        "<li",
        "<blockquote",
        "<h1",
        "<h2",
        "<h3",
        "<h4",
        "<h5",
        "<h6",
        "<a ",
        "font-weight:",
        "font-weight :",
        "font-style:italic",
        "font-style: italic",
        "line-through",
        "data-stringify-type=\"paragraph-break\"",
    ] {
        if lower.contains(needle) {
            return true;
        }
    }
    false
}

#[derive(Clone, Debug)]
enum ListKind {
    Unordered,
    Ordered(usize),
}

#[derive(Clone, Debug)]
struct StyleFrame {
    tag: String,
    bold: bool,
    italic: bool,
    strike: bool,
    link_href: Option<String>,
    link_text_start: usize,
}

/// Convert an HTML fragment (e.g. from Slack, Chrome, Teams, Notion) into clean Markdown.
pub fn html_to_markdown(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut list_stack: Vec<ListKind> = Vec::new();
    let mut style_stack: Vec<StyleFrame> = Vec::new();
    let mut blockquote_depth: usize = 0;
    let mut in_pre = false;
    let mut in_code = false;
    let mut skip_depth: usize = 0;
    let mut li_depth: usize = 0;

    let bytes = html.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            // HTML comment
            if html[i..].starts_with("<!--") {
                if let Some(end) = html[i + 4..].find("-->") {
                    i = i + 4 + end + 3;
                    continue;
                }
            }
            if let Some(gt_rel) = html[i..].find('>') {
                let raw_tag = &html[i + 1..i + gt_rel];
                i += gt_rel + 1;

                let trimmed_tag = raw_tag.trim();
                if trimmed_tag.is_empty() || trimmed_tag.starts_with('!') || trimmed_tag.starts_with('?') {
                    continue;
                }

                let is_closing = trimmed_tag.starts_with('/');
                let self_closing = trimmed_tag.ends_with('/');
                let inner = trimmed_tag
                    .trim_start_matches('/')
                    .trim_end_matches('/')
                    .trim();
                let (tag_name_raw, attrs) = match inner.find(|c: char| c.is_ascii_whitespace()) {
                    Some(pos) => (&inner[..pos], &inner[pos..]),
                    None => (inner, ""),
                };
                let tag = tag_name_raw.to_ascii_lowercase();

                if matches!(tag.as_str(), "script" | "style" | "head" | "noscript") {
                    if is_closing {
                        skip_depth = skip_depth.saturating_sub(1);
                    } else if !self_closing {
                        skip_depth += 1;
                    }
                    continue;
                }
                if skip_depth > 0 {
                    continue;
                }

                if is_closing {
                    match tag.as_str() {
                        "pre" => {
                            in_pre = false;
                            if !out.ends_with('\n') {
                                out.push('\n');
                            }
                            out.push_str("```\n\n");
                        }
                        "code" => {
                            if !in_pre {
                                in_code = false;
                                out.push('`');
                            }
                        }
                        "ul" | "ol" => {
                            list_stack.pop();
                            if list_stack.is_empty() {
                                ensure_blank_line(&mut out);
                            } else {
                                ensure_newline(&mut out);
                            }
                        }
                        "li" => {
                            li_depth = li_depth.saturating_sub(1);
                            ensure_newline(&mut out);
                        }
                        "blockquote" => {
                            blockquote_depth = blockquote_depth.saturating_sub(1);
                            ensure_blank_line(&mut out);
                        }
                        "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                            if li_depth > 0 {
                                ensure_newline(&mut out);
                            } else {
                                ensure_blank_line(&mut out);
                            }
                        }
                        "div" => {
                            if !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                        _ => {
                            // Pop matching inline style frame
                            if let Some(pos) = style_stack.iter().rposition(|f| f.tag == tag) {
                                let frame = style_stack.remove(pos);
                                close_style_frame(&mut out, frame);
                            }
                        }
                    }
                } else {
                    // Opening tag
                    match tag.as_str() {
                        "br" => {
                            out.push('\n');
                            push_quote_prefix(&mut out, blockquote_depth);
                        }
                        "hr" => {
                            ensure_blank_line(&mut out);
                            out.push_str("---\n\n");
                        }
                        "pre" => {
                            ensure_blank_line(&mut out);
                            in_pre = true;
                            out.push_str("```\n");
                        }
                        "code" => {
                            if !in_pre {
                                in_code = true;
                                out.push('`');
                            }
                        }
                        "ul" => {
                            if !list_stack.is_empty() {
                                ensure_newline(&mut out);
                            } else if !out.is_empty() {
                                ensure_blank_line(&mut out);
                            }
                            list_stack.push(ListKind::Unordered);
                        }
                        "ol" => {
                            if !list_stack.is_empty() {
                                ensure_newline(&mut out);
                            } else if !out.is_empty() {
                                ensure_blank_line(&mut out);
                            }
                            let start = parse_attr(attrs, "start")
                                .and_then(|v| v.parse::<usize>().ok())
                                .unwrap_or(1);
                            list_stack.push(ListKind::Ordered(start));
                        }
                        "li" => {
                            li_depth += 1;
                            if !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                            push_quote_prefix(&mut out, blockquote_depth);
                            // Support Slack's data-indent attribute as well as nested <ul>/<ol>
                            let extra_indent = parse_attr(attrs, "data-indent")
                                .and_then(|v| v.parse::<usize>().ok())
                                .unwrap_or(0);
                            let nest = list_stack.len().saturating_sub(1) + extra_indent;
                            for _ in 0..nest {
                                out.push_str("  ");
                            }
                            match list_stack.last_mut() {
                                Some(ListKind::Ordered(n)) => {
                                    let _ = write!(out, "{n}. ");
                                    *n += 1;
                                }
                                _ => {
                                    out.push_str("- ");
                                }
                            }
                        }
                        "blockquote" => {
                            ensure_blank_line(&mut out);
                            blockquote_depth += 1;
                            push_quote_prefix(&mut out, blockquote_depth);
                        }
                        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                            ensure_blank_line(&mut out);
                            let level = (tag.as_bytes()[1] - b'0') as usize;
                            for _ in 0..level {
                                out.push('#');
                            }
                            out.push(' ');
                        }
                        "p" => {
                            if !out.is_empty() && !out.ends_with('\n') {
                                if li_depth > 0 {
                                    out.push('\n');
                                } else {
                                    ensure_blank_line(&mut out);
                                }
                            }
                            if out.ends_with('\n') && blockquote_depth > 0 {
                                push_quote_prefix(&mut out, blockquote_depth);
                            }
                        }
                        "div" => {
                            if !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                        "span" if parse_attr(attrs, "data-stringify-type").as_deref()
                            == Some("paragraph-break") =>
                        {
                            ensure_blank_line(&mut out);
                        }
                        _ => {
                            if !self_closing && !in_pre && !in_code {
                                let style_attr = parse_attr(attrs, "style")
                                    .unwrap_or_default()
                                    .to_ascii_lowercase();
                                let bold = matches!(tag.as_str(), "b" | "strong")
                                    || is_css_bold(&style_attr);
                                let italic = matches!(tag.as_str(), "i" | "em")
                                    || style_attr.contains("font-style:italic")
                                    || style_attr.contains("font-style: italic");
                                let strike = matches!(tag.as_str(), "s" | "del" | "strike")
                                    || style_attr.contains("line-through");
                                let link_href = if tag == "a" {
                                    parse_attr(attrs, "href").filter(|h| !h.is_empty())
                                } else {
                                    None
                                };
                                if bold || italic || strike || link_href.is_some() {
                                    if link_href.is_some() {
                                        out.push('[');
                                    }
                                    if bold {
                                        out.push_str("**");
                                    }
                                    if italic {
                                        out.push('*');
                                    }
                                    if strike {
                                        out.push_str("~~");
                                    }
                                    let link_text_start = out.len();
                                    style_stack.push(StyleFrame {
                                        tag,
                                        bold,
                                        italic,
                                        strike,
                                        link_href,
                                        link_text_start,
                                    });
                                }
                            }
                        }
                    }
                }
                continue;
            }
        }

        // Text node
        let next_lt = html[i..].find('<').map_or(bytes.len(), |p| i + p);
        if skip_depth == 0 {
            let decoded = decode_html_entities(&html[i..next_lt]);
            if in_pre {
                out.push_str(&decoded);
            } else {
                // Collapse HTML whitespace runs to a single space
                let collapsed = collapse_html_whitespace(&decoded);
                if !collapsed.is_empty() {
                    if (out.is_empty() || out.ends_with('\n')) && collapsed == " " {
                        // Skip leading whitespace on a fresh line
                    } else if out.ends_with(' ') && collapsed.starts_with(' ') {
                        out.push_str(collapsed.trim_start_matches(' '));
                    } else if out.ends_with('\n') && collapsed.starts_with(' ') {
                        out.push_str(collapsed.trim_start_matches(' '));
                    } else {
                        out.push_str(&collapsed);
                    }
                }
            }
        }
        i = next_lt;
    }

    // Close any unclosed inline styles cleanly
    while let Some(frame) = style_stack.pop() {
        close_style_frame(&mut out, frame);
    }

    normalize_markdown_output(&out)
}

fn close_style_frame(out: &mut String, frame: StyleFrame) {
    // Move trailing spaces outside inline markers so `**foo **` becomes `**foo** `
    let trailing_spaces = out.len() - out.trim_end_matches(' ').len();
    if trailing_spaces > 0 && (frame.bold || frame.italic || frame.strike) {
        out.truncate(out.len() - trailing_spaces);
    }
    if frame.strike {
        out.push_str("~~");
    }
    if frame.italic {
        out.push('*');
    }
    if frame.bold {
        out.push_str("**");
    }
    if let Some(href) = frame.link_href {
        let label = out
            .get(frame.link_text_start..)
            .unwrap_or("")
            .trim()
            .to_owned();
        if label == href || label.is_empty() {
            // Avoid redundant `[https://a](https://a)`; replace `[` before label
            let bracket_pos = frame.link_text_start.saturating_sub(1);
            if out.as_bytes().get(bracket_pos) == Some(&b'[') {
                out.remove(bracket_pos);
            }
            if label.is_empty() {
                out.push_str(&href);
            }
        } else {
            out.push_str("](");
            out.push_str(&href);
            out.push(')');
        }
    }
    for _ in 0..trailing_spaces {
        out.push(' ');
    }
}

fn ensure_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn ensure_blank_line(out: &mut String) {
    if out.is_empty() {
        return;
    }
    if out.ends_with("\n\n") {
        return;
    }
    if out.ends_with('\n') {
        out.push('\n');
    } else {
        out.push_str("\n\n");
    }
}

fn push_quote_prefix(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("> ");
    }
}

fn is_css_bold(style: &str) -> bool {
    for part in style.split(';') {
        if let Some((k, v)) = part.split_once(':') {
            if k.trim() == "font-weight" {
                let val = v.trim();
                if val == "bold" || val == "bolder" {
                    return true;
                }
                if let Ok(num) = val.parse::<u32>() {
                    if num >= 600 {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn parse_attr(attrs: &str, name: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let needle = format!("{name}=");
    let mut search_from = 0;
    while let Some(pos) = lower[search_from..].find(&needle) {
        let abs = search_from + pos;
        let boundary_ok = abs == 0
            || attrs.as_bytes()[abs - 1].is_ascii_whitespace()
            || attrs.as_bytes()[abs - 1] == b'/';
        if boundary_ok {
            let rest = &attrs[abs + needle.len()..];
            let rest = rest.trim_start();
            if let Some(stripped) = rest.strip_prefix('"') {
                if let Some(end) = stripped.find('"') {
                    return Some(decode_html_entities(&stripped[..end]));
                }
            } else if let Some(stripped) = rest.strip_prefix('\'') {
                if let Some(end) = stripped.find('\'') {
                    return Some(decode_html_entities(&stripped[..end]));
                }
            } else {
                let end = rest
                    .find(|c: char| c.is_ascii_whitespace() || c == '>')
                    .unwrap_or(rest.len());
                return Some(decode_html_entities(&rest[..end]));
            }
        }
        search_from = abs + needle.len();
    }
    None
}

fn collapse_html_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_ws = false;
    for ch in s.chars() {
        if matches!(ch, ' ' | '\t' | '\n' | '\r') {
            if !last_ws {
                out.push(' ');
                last_ws = true;
            }
        } else {
            out.push(ch);
            last_ws = false;
        }
    }
    out
}

fn decode_html_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = s[i..].find(';') {
                if semi_rel <= 12 {
                    let entity = &s[i + 1..i + semi_rel];
                    if let Some(ch) = decode_entity(entity) {
                        out.push(ch);
                        i += semi_rel + 1;
                        continue;
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" => Some('\''),
        "nbsp" => Some(' '),
        "ndash" => Some('–'),
        "mdash" => Some('—'),
        "hellip" => Some('…'),
        "copy" => Some('©'),
        _ => {
            if let Some(hex) = entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
            {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = entity.strip_prefix('#') {
                dec.parse::<u32>().ok().and_then(char::from_u32)
            } else {
                None
            }
        }
    }
}

fn normalize_markdown_output(s: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut blank_run = 0;
    for line in s.replace("\r\n", "\n").lines() {
        let trimmed_end = line.trim_end();
        if trimmed_end.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(trimmed_end.to_owned());
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// 2. Markdown -> AST (lightweight CommonMark subset for RTF & HTML output)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum Block {
    Heading {
        level: u8,
        text: String,
    },
    Paragraph(String),
    ListItem {
        indent: usize,
        marker: String,
        ordered: bool,
        text: String,
    },
    Quote {
        depth: usize,
        text: String,
    },
    CodeBlock {
        code: String,
    },
    Rule,
    Blank,
}

fn parse_blocks(md: &str) -> Vec<Block> {
    let normalized = md.replace("\r\n", "\n").replace('\r', "\n");
    let raw_lines: Vec<&str> = normalized.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;

    while i < raw_lines.len() {
        let line = raw_lines[i];
        let trimmed = line.trim();

        // Blank line
        if trimmed.is_empty() {
            if !matches!(blocks.last(), Some(Block::Blank) | None) {
                blocks.push(Block::Blank);
            }
            i += 1;
            continue;
        }

        // Fenced code block
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fence = &trimmed[..3];
            let mut code_lines = Vec::new();
            i += 1;
            while i < raw_lines.len() {
                if raw_lines[i].trim().starts_with(fence) {
                    i += 1;
                    break;
                }
                code_lines.push(raw_lines[i]);
                i += 1;
            }
            blocks.push(Block::CodeBlock {
                code: code_lines.join("\n"),
            });
            continue;
        }

        // Horizontal rule
        if is_horizontal_rule(trimmed) {
            blocks.push(Block::Rule);
            i += 1;
            continue;
        }

        // ATX Heading
        if let Some((level, rest)) = parse_heading(trimmed) {
            blocks.push(Block::Heading {
                level,
                text: rest.to_owned(),
            });
            i += 1;
            continue;
        }

        // Blockquote
        if let Some((depth, rest)) = parse_quote(line) {
            blocks.push(Block::Quote {
                depth,
                text: rest.to_owned(),
            });
            i += 1;
            continue;
        }

        // List item (unordered or ordered)
        if let Some((indent, marker, ordered, rest)) = parse_list_item(line) {
            blocks.push(Block::ListItem {
                indent,
                marker,
                ordered,
                text: rest.to_owned(),
            });
            i += 1;
            continue;
        }

        // Regular paragraph line
        blocks.push(Block::Paragraph(line.to_owned()));
        i += 1;
    }

    while matches!(blocks.last(), Some(Block::Blank)) {
        blocks.pop();
    }
    blocks
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let no_spaces: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if no_spaces.len() < 3 {
        return false;
    }
    let first = no_spaces.as_bytes()[0];
    matches!(first, b'-' | b'*' | b'_') && no_spaces.bytes().all(|b| b == first)
}

fn parse_heading(trimmed: &str) -> Option<(u8, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
            return Some((hashes as u8, rest.trim()));
        }
    }
    None
}

fn parse_quote(line: &str) -> Option<(usize, &str)> {
    let mut rest = line.trim_start();
    let mut depth = 0;
    while let Some(after) = rest.strip_prefix('>') {
        depth += 1;
        rest = after.strip_prefix(' ').unwrap_or(after).trim_start_matches(' ');
    }
    if depth > 0 {
        Some((depth, rest))
    } else {
        None
    }
}

fn parse_list_item(line: &str) -> Option<(usize, String, bool, &str)> {
    let mut spaces = 0usize;
    let mut byte_idx = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => {
                spaces += 1;
                byte_idx += 1;
            }
            '\t' => {
                spaces += 2;
                byte_idx += 1;
            }
            _ => break,
        }
    }
    let rest = &line[byte_idx..];
    let indent = spaces / 2;

    // Unordered: `- `, `* `, `+ `
    if let Some(after) = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
    {
        return Some((indent, "•".into(), false, after));
    }

    // Ordered: `1. ` or `1) `
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 && digits <= 4 {
        let after_digits = &rest[digits..];
        if let Some(after) = after_digits
            .strip_prefix(". ")
            .or_else(|| after_digits.strip_prefix(") "))
        {
            let marker = format!("{}.", &rest[..digits]);
            return Some((indent, marker, true, after));
        }
    }

    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Inline {
    Text(String),
    Bold(Vec<Inline>),
    Italic(Vec<Inline>),
    Strike(Vec<Inline>),
    Code(String),
    Link { label: Vec<Inline>, url: String },
}

fn parse_inlines(s: &str) -> Vec<Inline> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let bytes = s.as_bytes();
    let mut i = 0;

    let flush = |buf: &mut String, out: &mut Vec<Inline>| {
        if !buf.is_empty() {
            out.push(Inline::Text(std::mem::take(buf)));
        }
    };

    while i < bytes.len() {
        // Backslash escape
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if matches!(
                next,
                b'\\' | b'*' | b'_' | b'`' | b'~' | b'[' | b']' | b'(' | b')' | b'#' | b'>' | b'-'
            ) {
                buf.push(next as char);
                i += 2;
                continue;
            }
        }

        // Inline code: `...`
        if bytes[i] == b'`' {
            if let Some(end_rel) = s[i + 1..].find('`') {
                flush(&mut buf, &mut out);
                out.push(Inline::Code(s[i + 1..i + 1 + end_rel].to_owned()));
                i = i + 1 + end_rel + 1;
                continue;
            }
        }

        // Link: [label](url)
        if bytes[i] == b'[' {
            if let Some((label_str, url_str, consumed)) = parse_md_link(&s[i..]) {
                flush(&mut buf, &mut out);
                out.push(Inline::Link {
                    label: parse_inlines(label_str),
                    url: url_str.to_owned(),
                });
                i += consumed;
                continue;
            }
        }

        // Strikethrough: ~~...~~
        if s[i..].starts_with("~~") {
            if let Some(end_rel) = find_closing_delim(&s[i + 2..], "~~") {
                flush(&mut buf, &mut out);
                out.push(Inline::Strike(parse_inlines(&s[i + 2..i + 2 + end_rel])));
                i = i + 2 + end_rel + 2;
                continue;
            }
        }

        // Bold + Italic: ***...***
        if s[i..].starts_with("***") {
            if let Some(end_rel) = find_closing_delim(&s[i + 3..], "***") {
                flush(&mut buf, &mut out);
                out.push(Inline::Bold(vec![Inline::Italic(parse_inlines(
                    &s[i + 3..i + 3 + end_rel],
                ))]));
                i = i + 3 + end_rel + 3;
                continue;
            }
        }

        // Bold: **...** or __...__
        if s[i..].starts_with("**") {
            if let Some(end_rel) = find_closing_delim(&s[i + 2..], "**") {
                flush(&mut buf, &mut out);
                out.push(Inline::Bold(parse_inlines(&s[i + 2..i + 2 + end_rel])));
                i = i + 2 + end_rel + 2;
                continue;
            }
        }
        if s[i..].starts_with("__") {
            let prev_alnum = i > 0 && s[..i].chars().next_back().is_some_and(|c| c.is_alphanumeric());
            if !prev_alnum {
                if let Some(end_rel) = find_closing_delim(&s[i + 2..], "__") {
                    flush(&mut buf, &mut out);
                    out.push(Inline::Bold(parse_inlines(&s[i + 2..i + 2 + end_rel])));
                    i = i + 2 + end_rel + 2;
                    continue;
                }
            }
        }

        // Italic: *...*
        if bytes[i] == b'*' && !s[i..].starts_with("**") {
            if let Some(end_rel) = find_single_delim(&s[i + 1..], b'*') {
                flush(&mut buf, &mut out);
                out.push(Inline::Italic(parse_inlines(&s[i + 1..i + 1 + end_rel])));
                i = i + 1 + end_rel + 1;
                continue;
            }
        }

        // Italic: _..._ (only at word boundaries so snake_case_ident stays intact)
        if bytes[i] == b'_' && !s[i..].starts_with("__") {
            let prev_alnum = i > 0 && s[..i].chars().next_back().is_some_and(|c| c.is_alphanumeric());
            if !prev_alnum {
                if let Some(end_rel) = find_single_underscore(&s[i + 1..]) {
                    flush(&mut buf, &mut out);
                    out.push(Inline::Italic(parse_inlines(&s[i + 1..i + 1 + end_rel])));
                    i = i + 1 + end_rel + 1;
                    continue;
                }
            }
        }

        let ch = s[i..].chars().next().unwrap();
        buf.push(ch);
        i += ch.len_utf8();
    }

    flush(&mut buf, &mut out);
    out
}

fn find_closing_delim(s: &str, delim: &str) -> Option<usize> {
    if s.is_empty() || s.starts_with(char::is_whitespace) {
        return None;
    }
    let mut start = 0;
    while let Some(pos) = s[start..].find(delim) {
        let abs = start + pos;
        if abs > 0 && !s[..abs].ends_with(char::is_whitespace) {
            return Some(abs);
        }
        start = abs + delim.len();
    }
    None
}

fn find_single_delim(s: &str, delim: u8) -> Option<usize> {
    if s.is_empty() || s.starts_with(char::is_whitespace) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == delim {
            let next_same = bytes.get(i + 1) == Some(&delim);
            if !next_same && i > 0 && !s[..i].ends_with(char::is_whitespace) {
                return Some(i);
            }
            while i < bytes.len() && bytes[i] == delim {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    None
}

fn find_single_underscore(s: &str) -> Option<usize> {
    if s.is_empty() || s.starts_with(char::is_whitespace) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'_' {
            let next_alnum = s[i + 1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            if !next_alnum && i > 0 && !s[..i].ends_with(char::is_whitespace) {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn parse_md_link(s: &str) -> Option<(&str, &str, usize)> {
    let close_bracket = s.find("](")?;
    let label = &s[1..close_bracket];
    if label.contains('\n') {
        return None;
    }
    let after_open = &s[close_bracket + 2..];
    let close_paren = after_open.find(')')?;
    let url = &after_open[..close_paren];
    if url.is_empty() || url.contains(char::is_whitespace) {
        return None;
    }
    Some((label, url, close_bracket + 2 + close_paren + 1))
}

// ---------------------------------------------------------------------------
// 3. Markdown -> RTF (for Win32 RichEdit dark-mode popup rendering)
// ---------------------------------------------------------------------------

/// Render Markdown into a dark-themed RTF 1.x document for Win32 `RICHEDIT50W`.
/// `font_family` is the primary UI/body font (e.g. `"Microsoft YaHei UI"`).
/// `base_pt` is the body font size in typographic points (e.g. `10` or `12`).
pub fn markdown_to_rtf(md: &str, font_family: &str, base_pt: i32) -> String {
    let family = if font_family.trim().is_empty() {
        "Microsoft YaHei UI"
    } else {
        font_family.trim()
    };
    let half_pt = (base_pt.clamp(8, 24) * 2) as u32;
    let code_half_pt = half_pt.saturating_sub(1).max(16);
    let h1_half_pt = half_pt + 6;
    let h2_half_pt = half_pt + 4;
    let h3_half_pt = half_pt + 2;

    // Color table:
    // \cf1 = primary text (#E5ECF2)
    // \cf2 = mint heading / bullet accent (#72E8BE)
    // \cf3 = muted quote / rule (#8799AD)
    // \cf4 = inline code & code block foreground (#A8D8FF)
    // \cf5 = link blue (#78B0FF)
    // \cb6 = code highlight background (#1B2A38)
    let mut rtf = String::with_capacity(md.len() * 2 + 256);
    let encoded_family = encode_rtf_font_name(family);
    rtf.push_str(r"{\rtf1\ansi\ansicpg65001\deff0{\fonttbl{\f0\fnil\fcharset134 ");
    rtf.push_str(&encoded_family);
    rtf.push_str(
        r";}{\f1\fmodern\fcharset0 Consolas;}}{\colortbl;\red229\green236\blue242;\red114\green232\blue190;\red135\green153\blue173;\red168\green216\blue255;\red120\green176\blue255;\red27\green42\blue56;}",
    );
    let _ = write!(rtf, r"\viewkind4\uc1\f0\fs{half_pt}\cf1 ");

    let blocks = parse_blocks(md);
    for (idx, block) in blocks.iter().enumerate() {
        let is_last = idx + 1 == blocks.len();
        match block {
            Block::Blank => {
                // Visual paragraph spacer
                let _ = write!(rtf, r"\pard\sa60\fs{half_pt}\cf1");
                if !is_last {
                    rtf.push_str(r"\par ");
                }
            }
            Block::Heading { level, text } => {
                let sz = match level {
                    1 => h1_half_pt,
                    2 => h2_half_pt,
                    _ => h3_half_pt,
                };
                let _ = write!(rtf, r"\pard\sb60\sa80\sl276\slmult1\f0\fs{sz}\b\cf2 ");
                emit_rtf_inlines(&mut rtf, &parse_inlines(text), code_half_pt, true);
                rtf.push_str(r"\b0\cf1");
                if !is_last {
                    rtf.push_str(r"\par ");
                }
            }
            Block::Paragraph(text) => {
                let _ = write!(rtf, r"\pard\sa60\sl276\slmult1\f0\fs{half_pt}\cf1 ");
                emit_rtf_inlines(&mut rtf, &parse_inlines(text), code_half_pt, false);
                if !is_last {
                    rtf.push_str(r"\par ");
                }
            }
            Block::ListItem {
                indent,
                marker,
                text,
                ..
            } => {
                // 1 twip = 1/20 pt. Hang list text cleanly at each indent level.
                let base_li = 280 + (*indent as u32) * 320;
                let fi: i32 = -200;
                let _ = write!(
                    rtf,
                    r"\pard\li{base_li}\fi{fi}\sa50\sl276\slmult1\f0\fs{half_pt}\cf2 "
                );
                emit_rtf_escaped(&mut rtf, marker);
                rtf.push_str(r" \cf1 ");
                emit_rtf_inlines(&mut rtf, &parse_inlines(text), code_half_pt, false);
                if !is_last {
                    rtf.push_str(r"\par ");
                }
            }
            Block::Quote { depth, text } => {
                let li = (*depth as u32) * 280;
                let _ = write!(
                    rtf,
                    r"\pard\li{li}\sa60\sl276\slmult1\f0\fs{half_pt}\cf3 "
                );
                for _ in 0..*depth {
                    emit_rtf_escaped(&mut rtf, "│ ");
                }
                emit_rtf_inlines(&mut rtf, &parse_inlines(text), code_half_pt, false);
                rtf.push_str(r"\cf1");
                if !is_last {
                    rtf.push_str(r"\par ");
                }
            }
            Block::CodeBlock { code } => {
                let _ = write!(
                    rtf,
                    r"\pard\li220\ri120\sb40\sa80\sl250\slmult1\f1\fs{code_half_pt}\cf4 "
                );
                let code_lines: Vec<&str> = code.split('\n').collect();
                for (li, line) in code_lines.iter().enumerate() {
                    emit_rtf_escaped(&mut rtf, line);
                    if li + 1 < code_lines.len() {
                        rtf.push_str(r"\line ");
                    }
                }
                rtf.push_str(r"\f0\cf1");
                if !is_last {
                    rtf.push_str(r"\par ");
                }
            }
            Block::Rule => {
                let _ = write!(rtf, r"\pard\sa60\f0\fs{half_pt}\cf3 ");
                emit_rtf_escaped(&mut rtf, "────────────────────────");
                rtf.push_str(r"\cf1");
                if !is_last {
                    rtf.push_str(r"\par ");
                }
            }
        }
    }

    rtf.push('}');
    rtf
}

fn emit_rtf_inlines(rtf: &mut String, nodes: &[Inline], code_half_pt: u32, inherit_bold: bool) {
    for node in nodes {
        match node {
            Inline::Text(t) => emit_rtf_escaped(rtf, t),
            Inline::Bold(children) => {
                rtf.push_str(r"{\b ");
                emit_rtf_inlines(rtf, children, code_half_pt, true);
                rtf.push('}');
            }
            Inline::Italic(children) => {
                rtf.push_str(r"{\i ");
                emit_rtf_inlines(rtf, children, code_half_pt, inherit_bold);
                rtf.push('}');
            }
            Inline::Strike(children) => {
                rtf.push_str(r"{\strike ");
                emit_rtf_inlines(rtf, children, code_half_pt, inherit_bold);
                rtf.push('}');
            }
            Inline::Code(code) => {
                let _ = write!(rtf, r"{{\f1\fs{code_half_pt}\cf4\highlight6 ");
                emit_rtf_escaped(rtf, code);
                rtf.push('}');
            }
            Inline::Link { label, .. } => {
                rtf.push_str(r"{\ul\cf5 ");
                emit_rtf_inlines(rtf, label, code_half_pt, inherit_bold);
                rtf.push('}');
            }
        }
    }
}

/// Encode a font family name for RTF `\fonttbl`.
/// Win32 `RICHEDIT50W` does not accept `\uN?` escapes inside `\fonttbl` (it breaks
/// out of the font table and renders the font name as body text). Non-ASCII font
/// names (e.g. `微软雅黑`) must be encoded as `\'xx` hex escapes in `CP_ACP`.
pub(crate) fn encode_rtf_font_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return crate::config::DEFAULT_POPUP_FONT_FAMILY.to_owned();
    }
    if trimmed.is_ascii() {
        let mut out = String::with_capacity(trimmed.len());
        for ch in trimmed.chars() {
            match ch {
                '\\' => out.push_str(r"\\"),
                '{' => out.push_str(r"\{"),
                '}' => out.push_str(r"\}"),
                ';' | '\r' | '\n' => {}
                c => out.push(c),
            }
        }
        return if out.is_empty() {
            crate::config::DEFAULT_POPUP_FONT_FAMILY.to_owned()
        } else {
            out
        };
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn WideCharToMultiByte(
            code_page: u32,
            flags: u32,
            wide_char_str: *const u16,
            wide_char_count: i32,
            multi_byte_str: *mut u8,
            multi_byte_count: i32,
            default_char: *const u8,
            used_default_char: *mut i32,
        ) -> i32;
    }

    const CP_ACP: u32 = 0;
    let utf16: Vec<u16> = trimmed.encode_utf16().collect();
    let mut used_default: i32 = 0;
    let needed = unsafe {
        WideCharToMultiByte(
            CP_ACP,
            0,
            utf16.as_ptr(),
            utf16.len() as i32,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
            &mut used_default,
        )
    };
    if needed <= 0 || used_default != 0 {
        return crate::config::DEFAULT_POPUP_FONT_FAMILY.to_owned();
    }
    let mut buf = vec![0u8; needed as usize];
    let written = unsafe {
        WideCharToMultiByte(
            CP_ACP,
            0,
            utf16.as_ptr(),
            utf16.len() as i32,
            buf.as_mut_ptr(),
            buf.len() as i32,
            std::ptr::null(),
            &mut used_default,
        )
    };
    if written <= 0 || used_default != 0 {
        return crate::config::DEFAULT_POPUP_FONT_FAMILY.to_owned();
    }
    let mut out = String::with_capacity(written as usize * 3);
    for &b in &buf[..written as usize] {
        match b {
            b'\\' => out.push_str(r"\\"),
            b'{' => out.push_str(r"\{"),
            b'}' => out.push_str(r"\}"),
            b';' | b'\r' | b'\n' => {}
            0x20..=0x7E => out.push(b as char),
            _ => {
                let _ = write!(out, r"\'{b:02x}");
            }
        }
    }
    if out.is_empty() {
        crate::config::DEFAULT_POPUP_FONT_FAMILY.to_owned()
    } else {
        out
    }
}

fn emit_rtf_escaped(rtf: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '\\' => rtf.push_str(r"\\"),
            '{' => rtf.push_str(r"\{"),
            '}' => rtf.push_str(r"\}"),
            '\t' => rtf.push_str(r"\tab "),
            '\n' => rtf.push_str(r"\line "),
            '\r' => {}
            c if c.is_ascii() => rtf.push(c),
            c => {
                // RTF \uN takes a signed 16-bit UTF-16 code unit
                let mut utf16 = [0u16; 2];
                for unit in c.encode_utf16(&mut utf16) {
                    let signed = *unit as i16;
                    let _ = write!(rtf, r"\u{signed}?");
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Markdown -> HTML fragment & CF_HTML clipboard payload
// ---------------------------------------------------------------------------

/// Render Markdown into a clean HTML fragment suitable for pasting into Slack,
/// Teams, Gmail, Notion, or Word.
pub fn markdown_to_html_fragment(md: &str) -> String {
    let blocks = parse_blocks(md);
    let mut html = String::with_capacity(md.len() * 2);
    let mut list_stack: Vec<(usize, bool)> = Vec::new(); // (indent, ordered)

    let close_lists_to = |html: &mut String, stack: &mut Vec<(usize, bool)>, target_len: usize| {
        while stack.len() > target_len {
            let (_, ordered) = stack.pop().unwrap();
            html.push_str(if ordered { "</ol>" } else { "</ul>" });
        }
    };

    for block in blocks {
        match block {
            Block::ListItem {
                indent,
                ordered,
                text,
                ..
            } => {
                // Close deeper lists
                while list_stack
                    .last()
                    .is_some_and(|&(top_indent, _)| top_indent > indent)
                {
                    let (_, top_ord) = list_stack.pop().unwrap();
                    html.push_str(if top_ord { "</ol>" } else { "</ul>" });
                }
                // Switch list type at same indent if needed
                if let Some(&(top_indent, top_ord)) = list_stack.last() {
                    if top_indent == indent && top_ord != ordered {
                        list_stack.pop();
                        html.push_str(if top_ord { "</ol>" } else { "</ul>" });
                    }
                }
                if list_stack
                    .last()
                    .is_none_or(|&(top_indent, _)| top_indent < indent)
                {
                    html.push_str(if ordered { "<ol>" } else { "<ul>" });
                    list_stack.push((indent, ordered));
                }
                html.push_str("<li>");
                emit_html_inlines(&mut html, &parse_inlines(&text));
                html.push_str("</li>");
            }
            other => {
                close_lists_to(&mut html, &mut list_stack, 0);
                match other {
                    Block::Blank => {}
                    Block::Heading { level, text } => {
                        let _ = write!(html, "<h{level}>");
                        emit_html_inlines(&mut html, &parse_inlines(&text));
                        let _ = write!(html, "</h{level}>");
                    }
                    Block::Paragraph(text) => {
                        html.push_str("<p>");
                        emit_html_inlines(&mut html, &parse_inlines(&text));
                        html.push_str("</p>");
                    }
                    Block::Quote { depth, text } => {
                        for _ in 0..depth {
                            html.push_str("<blockquote>");
                        }
                        emit_html_inlines(&mut html, &parse_inlines(&text));
                        for _ in 0..depth {
                            html.push_str("</blockquote>");
                        }
                    }
                    Block::CodeBlock { code } => {
                        html.push_str("<pre><code>");
                        emit_html_escaped(&mut html, &code);
                        html.push_str("</code></pre>");
                    }
                    Block::Rule => html.push_str("<hr>"),
                    Block::ListItem { .. } => unreachable!(),
                }
            }
        }
    }
    close_lists_to(&mut html, &mut list_stack, 0);
    html
}

fn emit_html_inlines(html: &mut String, nodes: &[Inline]) {
    for node in nodes {
        match node {
            Inline::Text(t) => emit_html_escaped(html, t),
            Inline::Bold(children) => {
                html.push_str("<strong>");
                emit_html_inlines(html, children);
                html.push_str("</strong>");
            }
            Inline::Italic(children) => {
                html.push_str("<em>");
                emit_html_inlines(html, children);
                html.push_str("</em>");
            }
            Inline::Strike(children) => {
                html.push_str("<del>");
                emit_html_inlines(html, children);
                html.push_str("</del>");
            }
            Inline::Code(code) => {
                html.push_str("<code>");
                emit_html_escaped(html, code);
                html.push_str("</code>");
            }
            Inline::Link { label, url } => {
                html.push_str("<a href=\"");
                emit_html_escaped(html, url);
                html.push_str("\">");
                emit_html_inlines(html, label);
                html.push_str("</a>");
            }
        }
    }
}

fn emit_html_escaped(html: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            '"' => html.push_str("&quot;"),
            _ => html.push(ch),
        }
    }
}

/// Wrap an HTML fragment in a Windows `HTML Format` (CF_HTML) header with exact UTF-8 byte offsets.
pub fn build_cf_html(fragment: &str) -> Vec<u8> {
    let prefix = "<html><body><!--StartFragment-->";
    let suffix = "<!--EndFragment--></body></html>";
    // Fixed-width 10-digit offsets make the header length deterministic (105 bytes).
    const HEADER_TEMPLATE_LEN: usize =
        "Version:0.9\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n"
            .len();
    let start_html = HEADER_TEMPLATE_LEN;
    let start_fragment = start_html + prefix.len();
    let end_fragment = start_fragment + fragment.len();
    let end_html = end_fragment + suffix.len();

    let payload = format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n{prefix}{fragment}{suffix}"
    );
    let mut bytes = payload.into_bytes();
    bytes.push(0); // Null-terminated for CF_HTML consumers
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slack_cf_html_preserves_bold_and_nested_lists() {
        let cf_html = "Version:0.9\r\nStartHTML:0000000097\r\nEndHTML:0000000350\r\nStartFragment:0000000133\r\nEndFragment:0000000314\r\n<html><body><!--StartFragment--><div>Please check <b>deployment</b>:<ul><li>Check <code>config.toml</code><ul><li>Verify <i>API key</i></li></ul></li><li>Restart service</li></ul></div><!--EndFragment--></body></html>";
        let md = cf_html_to_markdown(cf_html).unwrap();
        assert!(md.contains("Please check **deployment**:"), "got: {md}");
        assert!(md.contains("- Check `config.toml`"), "got: {md}");
        assert!(md.contains("  - Verify *API key*"), "got: {md}");
        assert!(md.contains("- Restart service"), "got: {md}");
    }

    #[test]
    fn plain_html_without_formatting_returns_none() {
        let cf_html = "<html><body><!--StartFragment--><span>just plain text</span><!--EndFragment--></body></html>";
        assert!(cf_html_to_markdown(cf_html).is_none());
    }

    #[test]
    fn markdown_to_rtf_handles_bold_lists_code_and_chinese() {
        let md = "# 标题\n\n请检查 **部署状态** 和 `config.toml`：\n- 第一项\n  - 嵌套子项\n> 引用内容";
        let rtf = markdown_to_rtf(md, "Microsoft YaHei UI", 10);
        assert!(rtf.starts_with(r"{\rtf1\ansi"));
        assert!(rtf.ends_with('}'));
        assert!(rtf.contains("Microsoft YaHei UI"));
        assert!(rtf.contains(r"{\b "));
        assert!(rtf.contains(r"\f1\fs"));
        assert!(rtf.contains(r"\li280\fi-200"));
        assert!(rtf.contains(r"\li600\fi-200"));
        assert!(rtf.contains(r"\u"));
    }

    #[test]
    fn markdown_to_html_and_cf_html_offsets_match_fragment() {
        let md = "请检查 **部署**：\n- 第一项\n  - 子项 `ok`";
        let frag = markdown_to_html_fragment(md);
        assert!(frag.contains("<strong>部署</strong>"));
        assert!(frag.contains("<ul><li>第一项</li><ul><li>子项 <code>ok</code></li></ul></ul>"));
        let cf = build_cf_html(&frag);
        let cf_str = std::str::from_utf8(&cf[..cf.len() - 1]).unwrap();
        assert_eq!(extract_cf_html_fragment(cf_str), Some(frag.as_str()));
    }

    #[test]
    fn snake_case_identifiers_are_not_italicized() {
        let inlines = parse_inlines("use_snake_case and _italic_");
        assert_eq!(
            inlines,
            vec![
                Inline::Text("use_snake_case and ".into()),
                Inline::Italic(vec![Inline::Text("italic".into())]),
            ]
        );
    }

    #[test]
    fn slack_data_indent_and_paragraph_break_convert_cleanly() {
        let html = "<html><body><!--StartFragment--><div><span style=\"font-weight: 700\">Summary</span><span data-stringify-type=\"paragraph-break\"></span><ul><li data-indent=\"0\">Parent</li><li data-indent=\"1\">Child</li></ul></div><!--EndFragment--></body></html>";
        let md = cf_html_to_markdown(html).unwrap();
        assert!(md.contains("**Summary**"), "got: {md}");
        assert!(md.contains("- Parent"), "got: {md}");
        assert!(md.contains("  - Child"), "got: {md}");
    }

    #[test]
    fn emoji_in_rtf_uses_signed_utf16_surrogates() {
        let rtf = markdown_to_rtf("完成 🚀", "Segoe UI", 12);
        // 🚀 is U+1F680 -> UTF-16 surrogates 0xD83D (-10179), 0xDE80 (-8576)
        assert!(rtf.contains("Segoe UI"), "got: {rtf}");
        assert!(rtf.contains(r"\fs24"), "got: {rtf}");
        assert!(rtf.contains(r"\u-10179?\u-8576?"), "got: {rtf}");
    }
}
