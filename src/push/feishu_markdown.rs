//! Formats bounded conversation excerpts for Feishu's Markdown component.
use unicode_segmentation::UnicodeSegmentation;

const LINK_BUDGET: usize = 1024;

fn link(source: &str) -> Option<(&str, &str, &str, bool)> {
    let (source, image) = match source.strip_prefix("![") {
        Some(source) => (source, true),
        None => (source.strip_prefix('[')?, false),
    };
    let (label, target) = source.split_once("](")?;
    if label.contains(['[', ']', '\n']) { return None; }
    let mut depth = 0;
    for (index, ch) in target.char_indices() {
        match ch {
            '\n' => return None,
            '(' => depth += 1,
            ')' if depth == 0 => return Some((label, target[..index].trim(), &target[index + 1..], image)),
            ')' => depth -= 1,
            _ => {}
        }
    }
    None
}

fn web_destination(target: &str) -> bool {
    let site = target.strip_prefix("https://").or_else(|| target.strip_prefix("http://"));
    site.is_some_and(|site| !site.is_empty() && !site.starts_with(['/', '#', '?']))
        && !target.chars().any(|ch| ch.is_whitespace() || ch.is_control() || "<>\\\"'".contains(ch))
}

fn image_key(target: &str) -> bool {
    target.strip_prefix("img_").is_some_and(|id| !id.is_empty()
        && id.len() <= 128 && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)))
}

fn text_chars(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t')).map(|ch| match ch {
        '<' => '＜',
        ch => ch,
    })
}

pub(super) fn excerpt(raw: &str, budget: usize, image_label: &str) -> String {
    render(raw, budget, LINK_BUDGET, image_label, |_, _| false)
}

pub(super) fn full_reply(raw: &str, image_label: &str, attach_image: impl FnMut(&str, &str) -> bool) -> String {
    render(raw, usize::MAX, usize::MAX, image_label, attach_image)
}

fn render(raw: &str, mut budget: usize, mut destination_budget: usize, image_label: &str, mut attach_image: impl FnMut(&str, &str) -> bool) -> String {
    let raw = raw.replace("\r\n", "\n");
    let original = raw.trim_matches(['\r', '\n']);
    let mut source = original;
    let mut output = String::new();
    let mut code_fence: Option<&str> = None;
    let mut inline_ticks = 0;
    while !source.is_empty() && budget > 0 {
        let previous = &original[..original.len() - source.len()];
        if inline_ticks == 0 && (previous.is_empty() || previous.ends_with('\n')) {
            let line = source.trim_start_matches([' ', '\t']);
            let marker = line.as_bytes().first().copied().filter(|ch| matches!(ch, b'`' | b'~'));
            let count = marker.map_or(0, |ch| line.bytes().take_while(|byte| *byte == ch).count());
            let end = source.len() - line.len() + count;
            if count >= 3 && end <= budget {
                let fence = &line[..count];
                let recognized = match code_fence {
                    None => { code_fence = Some(fence); true }
                    Some(open) if fence.starts_with(open)
                        && line[count..].lines().next().is_none_or(|tail| tail.trim().is_empty()) =>
                    {
                        code_fence = None;
                        true
                    }
                    _ => false,
                };
                if recognized {
                    output.push_str(&source[..end]);
                    source = &source[end..];
                    budget -= end;
                    continue;
                }
            }
        }
        let escaped = || previous.bytes().rev().take_while(|&byte| byte == b'\\').count() % 2 != 0;
        if code_fence.is_none() && source.starts_with('`') && !escaped() {
            let ticks = source.bytes().take_while(|&byte| byte == b'`').count();
            if ticks > budget { break; }
            inline_ticks = if inline_ticks == 0 { ticks } else if inline_ticks == ticks { 0 } else { inline_ticks };
            output.push_str(&source[..ticks]);
            source = &source[ticks..];
            budget -= ticks;
            continue;
        }
        if code_fence.is_none() && inline_ticks == 0 && !escaped() {
            if let Some((label, target, rest, image)) = link(source) {
                let label = if image && label.is_empty() { image_label } else { label };
                let length = label.chars().count().max(1);
                if length > budget { break; }
                budget -= length;
                let embed = image && image_key(target);
                let web = web_destination(target);
                if image && !embed && !web && target.len() <= LINK_BUDGET && attach_image(target, label) {
                    // The caller adds the uploaded image as a card component.
                    if !output.ends_with([' ', '\n']) && !rest.starts_with('\n') { output.push(' '); }
                } else if (embed || web) && target.len() <= LINK_BUDGET && target.len() <= destination_budget {
                    destination_budget -= target.len();
                    if embed { output.push('!'); }
                    output.push('[');
                    output.extend(text_chars(label));
                    output.push_str("](");
                    output.push_str(target);
                    output.push(')');
                } else {
                    output.extend(text_chars(label));
                }
                source = rest;
                continue;
            }
            if source.starts_with("![") {
                source = &source[1..];
            }
        }
        let grapheme = source.graphemes(true).next().unwrap();
        let length = grapheme.chars().count();
        if length > budget { break; }
        budget -= length;
        output.extend(text_chars(grapheme));
        source = &source[grapheme.len()..];
    }
    output.truncate(output.trim_end().len());
    if let Some(fence) = code_fence {
        output.push('\n');
        output.push_str(fence);
        if !source.is_empty() { output.push('\n'); }
    }
    if !source.is_empty() { output.push('…'); }
    output
}

pub(super) fn json_text_bytes(text: &str) -> usize {
    text.bytes().map(|byte| match byte {
        b'\n' | b'\r' | b'\t' | 8 | 12 | b'"' | b'\\' => 2,
        0..=31 => 6,
        _ => 1,
    }).sum()
}

// Ordinary line boundaries preserve Markdown blocks and links. A single
// oversized line can still be split without dividing a Unicode character.
fn page_end(text: &str, budget: usize) -> usize {
    let mut bytes = 0;
    let mut end = 0;
    let mut newline = 0;
    while end < text.len() {
        let rest = &text[end..];
        let token = link(rest).map(|(_, _, tail, _)| &rest[..rest.len() - tail.len()]);
        let token = token.filter(|token| json_text_bytes(token) <= budget)
            .unwrap_or_else(|| rest.graphemes(true).next().unwrap());
        let length = json_text_bytes(token);
        if bytes + length > budget { break; }
        bytes += length;
        end += token.len();
        if token == "\n" && bytes >= budget / 2 { newline = end; }
    }
    if end == text.len() || newline == 0 { end.max(text.chars().next().unwrap().len_utf8()) }
    else { newline }
}

fn code_fence(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    let mark = line.as_bytes().first().copied()
        .filter(|byte| matches!(*byte, 96 | b'~'))?;
    let length = line.bytes().take_while(|&byte| byte == mark).count();
    (length >= 3 && line.len() <= 96).then(|| (&line[..length], line))
}

pub(super) fn pages(mut text: &str, budget: usize) -> Vec<String> {
    // The size check on each serialized card also accounts for the
    // reopening and closing markers added by this function.
    const FENCE_SPACE: usize = 300;
    debug_assert!(budget > FENCE_SPACE);
    let mut pages = Vec::new();
    let mut active_fence: Option<(&str, &str)> = None;
    let mut at_line_start = true;
    while !text.is_empty() {
        let end = page_end(text, budget - FENCE_SPACE);
        let (content, rest) = text.split_at(end);
        let mut page = String::new();
        if let Some((_, opener)) = active_fence {
            page.push_str(opener);
            page.push('\n');
        }
        for line in content.lines().skip(usize::from(!at_line_start)) {
            if let Some((marker, line)) = code_fence(line) {
                match active_fence {
                    None => active_fence = Some((marker, line)),
                    Some((open, _)) if marker.starts_with(open) && marker.len() == line.len() => active_fence = None,
                    _ => {}
                }
            }
        }
        page.push_str(content);
        if let Some((marker, _)) = active_fence {
            if !page.ends_with('\n') { page.push('\n'); }
            page.push_str(marker);
        }
        pages.push(page);
        at_line_start = content.ends_with('\n');
        text = rest;
    }
    pages
}
