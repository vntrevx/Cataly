//! Source-span edits shared by configuration writers that must preserve a table's spelling.

use std::ops::Range;

use toml::Spanned;
use toml::de::{DeTable, DeValue};
use toml_parser::Source;
use toml_parser::lexer::TokenKind;

pub(super) fn document(text: &str) -> Result<Spanned<DeTable<'_>>, String> {
    DeTable::parse(text).map_err(|e| format!("cannot read config ({})", e.message()))
}

/// Writes an already rendered TOML value, preserving the existing key and table syntax.
pub(super) fn set_table_setting(
    text: &str,
    settings: &DeTable<'_>,
    layout: Range<usize>,
    key: &str,
    rendered: &str,
    anchor: &str,
) -> Result<String, String> {
    let (range, contents) = if let Some(value) = settings.get(key) {
        (value.span(), rendered.to_owned())
    } else if let Some((anchor_key, anchor_value)) = settings
        .get_key_value(anchor)
        .into_iter()
        .chain(settings.iter())
        // A nested table can be an assignment (including a dotted key), but not a
        // child header: inserting beside its key would write inside the brackets.
        .find(|(name, _)| {
            line_prefix(text, name.span().start).is_some_and(|prefix| !prefix.starts_with('['))
        })
    {
        insert_setting(
            text,
            layout,
            anchor_key.span().start,
            anchor_value.span().end,
            key,
            rendered,
        )?
    } else {
        let source = text
            .get(layout.clone())
            .ok_or("invalid config table span")?;
        if !source.starts_with(['[', '{']) {
            // Only child headers, e.g. [lanes.oversight]. The implicit parent's
            // span is its key, including quotes, and it may now be declared.
            return Ok(super::append_setting(text, source, key, rendered));
        }
        insert_in_empty_table(text, layout, source, key, rendered)
    };
    let mut output = text.to_owned();
    output.replace_range(range, &contents);
    Ok(output)
}

fn insert_in_empty_table(
    text: &str,
    table: Range<usize>,
    source: &str,
    key: &str,
    rendered: &str,
) -> (Range<usize>, String) {
    if source.starts_with('{') {
        let start = table.start + 1;
        return (start..start, format!("{key} = {rendered}"));
    }
    let newline = newline(text);
    if let Some(line_end) = text.get(table.end..).and_then(|after| after.find('\n')) {
        let start = table.end + line_end + 1;
        return (start..start, format!("{key} = {rendered}{newline}"));
    }
    let end = text.len();
    (end..end, format!("{newline}{key} = {rendered}{newline}"))
}

fn line_prefix(text: &str, key_start: usize) -> Option<&str> {
    let line = text.get(..key_start)?.rsplit('\n').next()?;
    Some(line.trim_start_matches(['\u{feff}', ' ', '\t']))
}

pub(super) fn insert_setting(
    text: &str,
    table: Range<usize>,
    anchor_start: usize,
    anchor_end: usize,
    key: &str,
    rendered: &str,
) -> Result<(Range<usize>, String), String> {
    let site = assignment(text, table, anchor_start, anchor_end)?;
    let start = site.prefix.start;
    let prefix = text.get(site.prefix).ok_or("invalid config key span")?;
    let insertion = match site.layout {
        Layout::Inline(_) => format!("{prefix}{key} = {rendered}, "),
        Layout::Line => {
            let before = text.get(..start).ok_or("invalid config key span")?;
            let indent = before.rsplit('\n').next().unwrap_or_default();
            let indent = indent.trim_start_matches('\u{feff}');
            let newline = newline(text);
            format!("{prefix}{key} = {rendered}{newline}{indent}")
        }
    };
    Ok((start..start, insertion))
}

/// Removes one parsed assignment and its inline separator, if any.
pub(super) fn remove_assignment(
    text: &str,
    table: Range<usize>,
    key_start: usize,
    value_end: usize,
) -> Result<String, String> {
    let site = assignment(text, table, key_start, value_end)?;
    let start = site.prefix.start;
    let range = start..value_end;
    let mut output = text.to_owned();
    match site.layout {
        Layout::Inline(Some(comma)) if comma.start > start => {
            output.replace_range(comma, "");
            output.replace_range(range, "");
        }
        Layout::Inline(Some(comma)) => {
            output.replace_range(range, "");
            output.replace_range(comma, "");
        }
        Layout::Inline(None) | Layout::Line => output.replace_range(range, ""),
    }
    Ok(output)
}

/// Removes a named table's header and assignments, leaving following comments and tables intact.
pub(super) fn remove_header_table(
    text: &str,
    table: &Spanned<DeValue<'_>>,
) -> Result<String, String> {
    let span = table.span();
    let settings = table
        .get_ref()
        .as_table()
        .ok_or("expected a config table")?;
    let last = settings
        .values()
        .map(|value| value.span().end)
        .max()
        .unwrap_or(span.end);
    let before = text.get(..span.start).ok_or("invalid config table span")?;
    let after = text.get(last..).ok_or("invalid config table span")?;
    let bom = '\u{feff}';
    let start = before.rfind('\n').map_or_else(
        || {
            if before.starts_with(bom) {
                bom.len_utf8()
            } else {
                0
            }
        },
        |line| line + 1,
    );
    let end = after.find('\n').map_or(text.len(), |line| last + line + 1);
    let mut output = text.to_owned();
    output.replace_range(start..end, "");
    Ok(output)
}

pub(super) fn newline(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

pub(super) struct Assignment {
    /// Text preceding the leaf key, e.g. the quoted or spaced prefix of a dotted key.
    pub(super) prefix: Range<usize>,
    pub(super) layout: Layout,
}

pub(super) enum Layout {
    Line,
    Inline(Option<Range<usize>>),
}

/// Finds the source around a setting whose key and value spans are already known.
pub(super) fn assignment(
    text: &str,
    table: Range<usize>,
    key_start: usize,
    value_end: usize,
) -> Result<Assignment, String> {
    use TokenKind::{Comma, Comment, Dot, Newline, Whitespace};

    let invalid_span = "invalid config key span";
    // An inline table span covers its entries. Standard and dotted table spans
    // cover the header or the parent key, respectively.
    if !table.contains(&key_start) {
        let prefix = line_prefix(text, key_start).ok_or(invalid_span)?;
        return Ok(Assignment {
            prefix: key_start - prefix.len()..key_start,
            layout: Layout::Line,
        });
    }

    let table_start = table.start;
    let inline = text.get(table).ok_or(invalid_span)?;
    let key_offset = key_start - table_start;
    let value_end = value_end - table_start;
    let mut tokens = Source::new(inline)
        .lex()
        .filter(|token| !matches!(token.kind(), Whitespace | Comment | Newline));
    let preceding: Vec<_> = tokens
        .by_ref()
        .take_while(|token| token.span().start() < key_offset)
        .collect();
    let mut preceding = preceding.into_iter().rev();
    let mut previous = preceding.next();
    let mut prefix = key_start;
    while previous.is_some_and(|token| token.kind() == Dot) {
        let token = preceding.next().ok_or(invalid_span)?;
        prefix = table_start + token.span().start();
        previous = preceding.next();
    }
    let comma = match previous {
        Some(token) if token.kind() == Comma => Some(token),
        _ => tokens
            .find(|token| token.span().start() >= value_end)
            .filter(|token| token.kind() == Comma),
    };
    Ok(Assignment {
        prefix: prefix..key_start,
        layout: Layout::Inline(comma.map(|token| {
            let span = token.span() + table_start;
            span.start()..span.end()
        })),
    })
}
