use super::*;
use pulldown_cmark::{html, TagEnd};
use std::fmt::Write as _;

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
fn html_body(md: &str) -> String {
    let events = parser(md).map(|e| match e {
        Event::Html(s) | Event::InlineHtml(s) => Event::Text(s),
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) if !dest_url.starts_with("https://")
            && !dest_url.starts_with("http://")
            && !dest_url.starts_with('#') =>
        {
            Event::Start(Tag::Link {
                link_type,
                dest_url: "#".into(),
                title,
                id,
            })
        }
        Event::SoftBreak => Event::HardBreak,
        e => e,
    });
    let mut out = String::new();
    html::push_html(&mut out, events);
    out
}
fn plain(md: &str) -> String {
    let mut out = String::new();
    let mut links = Vec::new();
    for e in parser(md) {
        match e {
            Event::Text(s) | Event::Code(s) | Event::Html(s) | Event::InlineHtml(s) => {
                out.push_str(&s)
            }
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                links.push(dest_url)
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                if let Some(url) = links.pop() {
                    let _ = write!(out, " ({url})");
                }
            }
            Event::Start(Tag::Item) => out.push_str("• "),
            Event::End(TagEnd::TableCell) => out.push('\t'),
            Event::End(
                TagEnd::Paragraph
                | TagEnd::TableHead
                | TagEnd::TableRow
                | TagEnd::Heading(_)
                | TagEnd::CodeBlock
                | TagEnd::Item,
            )
            | Event::SoftBreak
            | Event::HardBreak => out.push('\n'),
            Event::Rule => out.push_str("\n────────────\n"),
            Event::TaskListMarker(done) => out.push_str(if done { "[x] " } else { "[ ] " }),
            _ => {}
        }
    }
    out.trim().into()
}

pub(super) fn document(title: &str, chat: &Chat, format: Format, zh: bool) -> String {
    let html = matches!(format, Format::Pdf | Format::Html);
    let txt = format == Format::Text;
    let mut out = String::new();
    let title = title.replace(['\n', '\r'], " ");
    let n = chat.messages.len();
    let pics = chat.media.files.len();
    let mut meta = if zh {
        format!("Antigravity · {n} 条消息 · {pics} 张图片")
    } else {
        format!("Antigravity · {n} messages · {pics} images")
    };
    if chat.legacy {
        meta.push_str(if zh {
            " · 来自本地索引，可能缺少历史内容或附件"
        } else {
            " · Local index, history or images may be incomplete"
        });
    }
    if chat.media.missing > 0 {
        meta.push_str(&format!(
            " · {} {}",
            chat.media.missing,
            if zh {
                "处图片无法读取"
            } else {
                "unavailable images"
            }
        ));
    }
    if html {
        let _ = write!(
            out,
            r#"<!doctype html><html lang="{}"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"><title>{}</title><style>{}</style><body><main id="top"><header><h1>{}</h1><div>{}</div></header>"#,
            if zh { "zh-CN" } else { "en" },
            escape(&title),
            include_str!("print.css"),
            escape(&title),
            meta
        );
    } else {
        let _ = writeln!(
            out,
            "{}{}\n\n{}\n",
            if txt { "" } else { "# " },
            title,
            meta
        );
    }
    let mut turn = 0;
    for msg in &chat.messages {
        if msg.user {
            turn += 1;
        }
        let label = if msg.user {
            if zh {
                "我的提问"
            } else {
                "You"
            }
        } else {
            "Antigravity"
        };
        let info = [msg.time.as_str(), msg.model.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        let num = if msg.user {
            format!("{turn:02}   ")
        } else {
            String::new()
        };
        if html {
            let _=write!(out,"<article class=\"{}\"><div class=\"role\"><b>{num}{label}</b> <span>{}</span></div>",if msg.user{"user"}else{"assistant"},escape(&info));
        } else if txt {
            let _ = writeln!(
                out,
                "────────────────────────────────────────\n{num}{label}  {info}\n"
            );
        } else {
            let _ = writeln!(out, "## {num}{label}  {info}\n");
        }
        for body in std::iter::once(&msg.body).chain(&msg.images) {
            if html {
                out.push_str(&html_body(body));
            } else if txt {
                let _ = writeln!(out, "{}\n", plain(body));
            } else {
                let _ = writeln!(out, "{body}\n");
            }
        }
        if html {
            out.push_str("</article>\n");
        }
    }
    if !chat.extra.is_empty() {
        let label = if zh {
            "会话目录中的其他图片（无法确定所属轮次）"
        } else {
            "Other images in this chat folder (turn unknown)"
        };
        if html {
            let _ = write!(out, "<h2>{label}</h2>");
        } else {
            let _ = writeln!(out, "{}{}\n", if txt { "" } else { "## " }, label);
        }
        for item in &chat.extra {
            if html {
                out.push_str(&html_body(item));
            } else if txt {
                let _ = writeln!(out, "{}\n", plain(item));
            } else {
                let _ = writeln!(out, "{item}\n");
            }
        }
    }
    if html {
        out.push_str("</main></body></html>");
    }
    out
}
