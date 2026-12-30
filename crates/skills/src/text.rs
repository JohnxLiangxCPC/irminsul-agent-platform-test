use crate::Error;
use definition::sensitive_text;
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};

// The schema admits only canonical lowercase ASCII paths under references/.
// Reject device names even on systems that would treat them as ordinary files.
pub(super) fn reserved(path: &str) -> bool {
    path.split('/').any(|part| {
        let name = part.split('.').next().unwrap_or_default();
        matches!(name, "con" | "prn" | "aux" | "nul")
            || name
                .strip_prefix("com")
                .or_else(|| name.strip_prefix("lpt"))
                .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']))
    })
}

// Resolve in the declared file set only. Never expand escapes or walk a
// filesystem. Relative links in a reference are local to its directory.
fn link(origin: &str, dest: &str, references: &[String]) -> Result<(), Error> {
    let (path, fragment) = dest.split_once('#').unwrap_or((dest, ""));
    if dest.is_empty()
        || !fragment
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(Error::Reference);
    }
    if !path.is_empty() {
        let base = origin.rsplit_once('/').map_or("", |(base, _)| base);
        let target = if base.is_empty() {
            path.to_owned()
        } else {
            format!("{base}/{path}")
        };
        if !references.contains(&target) {
            return Err(Error::Reference);
        }
    }
    Ok(())
}

fn unsafe_text(s: &str) -> bool {
    s.chars().any(|c| {
        (c.is_control() && !matches!(c, '\n' | '\t'))
            || matches!(c, '\u{feff}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }) || s.lines().any(|line| line.trim_start().starts_with("#!"))
        || sensitive_text(s)
}

pub(super) fn validate(
    content: &mut String,
    path: &str,
    references: &[String],
) -> Result<(), Error> {
    *content = content.replace("\r\n", "\n").replace('\r', "\n");
    if unsafe_text(content) {
        return Err(Error::Content);
    }

    let parser = Parser::new(content);
    for (_, def) in parser.reference_definitions().iter() {
        link(path, &def.dest, references)?;
        if def.title.as_deref().is_some_and(unsafe_text) {
            return Err(Error::Content);
        }
    }
    // Inspect decoded text as well as the original bytes. Entity references
    // and emphasis can split a credential marker in the Markdown source.
    let mut visible = String::new();
    for event in parser {
        match event {
            Event::Start(Tag::Link {
                dest_url, title, ..
            }) => {
                link(path, &dest_url, references)?;
                if unsafe_text(&title) {
                    return Err(Error::Content);
                }
            }
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info)))
                if !matches!(info.as_ref(), "" | "text") =>
            {
                return Err(Error::Content);
            }
            Event::Start(Tag::Image { .. }) | Event::Html(_) | Event::InlineHtml(_) => {
                return Err(Error::Content);
            }
            Event::Text(s) | Event::Code(s) => visible.push_str(&s),
            Event::SoftBreak
            | Event::HardBreak
            | Event::End(TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::CodeBlock) => {
                visible.push('\n')
            }
            _ => {}
        }
    }
    if unsafe_text(&visible) {
        return Err(Error::Content);
    }
    Ok(())
}
