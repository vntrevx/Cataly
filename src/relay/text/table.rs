use unicode_width::UnicodeWidthStr;

use super::backtick_run;

/// A rendered table row wider than this leaves the table as it was.
const TABLE_WIDTH_MAX: usize = 80;
/// Even empty columns use one display cell, plus three between columns.
const TABLE_COLUMNS_MAX: usize = TABLE_WIDTH_MAX.div_ceil(4);
/// A message longer than this after rendering is left as it was.
const RENDERED_MAX: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Center,
    Right,
}

/// A line's cells, `Err(())` when the line looks like a row but is ambiguous, `Ok(None)` when it is
/// not a row at all.
fn cells(line: &str) -> Result<Option<Vec<String>>, ()> {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || line.starts_with("    ")
        || line.starts_with('\t')
        || ["#", ">", "- ", "* ", "+ "]
            .iter()
            .any(|m| trimmed.starts_with(m))
        || trimmed
            .split_once(". ")
            .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    {
        return Ok(None);
    }
    let mut out = Vec::new();
    let mut cell = String::new();
    let mut code: Option<usize> = None;
    let mut pipes = 0;
    let mut chars = trimmed.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c.is_control() {
            return if trimmed.contains('|') {
                Err(())
            } else {
                Ok(None)
            };
        }
        match c {
            '\\' if chars.peek().is_some_and(|(_, n)| *n == '|') && code.is_none() => {
                chars.next();
                cell.push('|');
            }
            '`' => {
                let run = backtick_run(trimmed, i);
                if run >= 3 {
                    return Err(());
                }
                for _ in 1..run {
                    chars.next();
                }
                code = match code {
                    Some(n) if n == run => None,
                    None => Some(run),
                    other => other,
                };
                cell.push_str(&"`".repeat(run));
            }
            '|' if code.is_none() => {
                pipes += 1;
                out.push(std::mem::take(&mut cell));
            }
            c => cell.push(c),
        }
    }
    if code.is_some() {
        return if pipes > 0 { Err(()) } else { Ok(None) };
    }
    if pipes == 0 {
        return Ok(None);
    }
    out.push(cell);
    if trimmed.starts_with('|') {
        out.remove(0);
    }
    if trimmed.ends_with('|') && !trimmed.ends_with("\\|") {
        out.pop();
    }
    Ok(Some(
        out.into_iter().map(|c| c.trim().to_string()).collect(),
    ))
}

fn delimiter(cells: &[String]) -> Option<Vec<Align>> {
    cells
        .iter()
        .map(|c| {
            let inner = c.trim_start_matches(':').trim_end_matches(':');
            if inner.is_empty() || !inner.bytes().all(|b| b == b'-') {
                return None;
            }
            Some(
                match (c.starts_with(':'), c.ends_with(':') && c.len() > 1) {
                    (true, true) => Align::Center,
                    (false, true) => Align::Right,
                    _ => Align::Left,
                },
            )
        })
        .collect()
}

fn pad(cell: &str, width: usize, align: Align) -> String {
    let gap = width.saturating_sub(cell.width());
    let (left, right) = match align {
        Align::Left => (0, gap),
        Align::Right => (gap, 0),
        Align::Center => (gap / 2, gap - gap / 2),
    };
    format!("{}{cell}{}", " ".repeat(left), " ".repeat(right))
}

struct Row<'a> {
    source: &'a str,
    cells: Vec<String>,
}

fn widen(widths: &mut [usize], row: &Row<'_>) {
    for (width, cell) in widths.iter_mut().zip(&row.cells) {
        *width = (*width).max(cell.width().min(TABLE_WIDTH_MAX + 1));
    }
}

fn fits(widths: &[usize]) -> bool {
    // ASCII spaces and pipes reset Unicode width context, so padding and joining
    // cannot make a data row wider than the full rule.
    widths.iter().sum::<usize>() + 3 * widths.len().saturating_sub(1) <= TABLE_WIDTH_MAX
}

struct Table {
    start: usize,
    widths: [usize; TABLE_COLUMNS_MAX],
    aligns: Vec<Align>,
}

impl Table {
    /// Every candidate in this run ends at the same row. Walk backward to
    /// reuse the body maxima, but remember the first fitting start in input order.
    fn find(rows: &[Row<'_>]) -> Option<Self> {
        let columns = rows.first()?.cells.len();
        if columns > TABLE_COLUMNS_MAX {
            return None;
        }
        let mut body = [1; TABLE_COLUMNS_MAX];
        let mut first = None;
        for (start, (header, rule)) in rows.iter().zip(rows.iter().skip(1)).enumerate().rev() {
            if let Some(aligns) = delimiter(&rule.cells) {
                let mut widths = body;
                widen(&mut widths, header);
                if fits(widths.get(..columns)?) {
                    first = Some(Self {
                        start,
                        widths,
                        aligns,
                    });
                }
            }
            // This rule is excluded above, but becomes a body row at the next start.
            widen(&mut body, rule);
            if !fits(body.get(..columns)?) {
                break;
            }
        }
        first
    }

    fn write(&self, out: &mut String, rows: &[Row<'_>]) {
        let widths = self.widths.iter().take(self.aligns.len());
        out.push_str("```\n");
        for (n, row) in rows.iter().enumerate() {
            let line = if n == 1 {
                widths
                    .clone()
                    .map(|w| "-".repeat(*w))
                    .collect::<Vec<_>>()
                    .join(" | ")
            } else {
                row.cells
                    .iter()
                    .zip(widths.clone())
                    .zip(&self.aligns)
                    .map(|((c, w), a)| pad(c, *w, *a))
                    .collect::<Vec<_>>()
                    .join(" | ")
            };
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out.push_str("```");
        if rows.last().is_some_and(|row| row.source.ends_with('\n')) {
            out.push('\n');
        }
    }
}

fn write_run(out: &mut String, rows: &[Row<'_>], clean_end: bool) {
    // An ambiguous or different-arity row rejects all candidates in this run.
    let table = clean_end.then(|| Table::find(rows)).flatten();
    let start = table.as_ref().map_or(rows.len(), |table| table.start);
    let (prefix, suffix) = rows.split_at(start);
    for row in prefix {
        out.push_str(row.source);
    }
    if let Some(table) = table {
        table.write(out, suffix);
    }
}

/// Rewrites GitHub-style pipe tables outside code blocks into aligned monospace blocks. A table with
/// an ambiguous row or a row over 80 columns is left as it is; a message with an unbalanced fence,
/// or one over 64 KiB after rendering, is left whole. Applying it to its own output changes nothing.
pub(crate) fn render_tables(text: &str) -> String {
    if !text.contains('|') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len().min(RENDERED_MAX));
    let mut rows: Vec<Row<'_>> = Vec::new();
    let mut in_block = false;
    for source in text.split_inclusive('\n') {
        let line = source.strip_suffix('\n').unwrap_or(source);
        let toggles = line
            .as_bytes()
            .split(|b| *b != b'`')
            .filter(|run| run.len() >= 3)
            .count();
        // An opening fence still matters to the preceding run: depending on
        // its prefix, it is either ambiguous or an ordinary non-row.
        let parsed = if in_block { Ok(None) } else { cells(line) };
        in_block ^= toggles % 2 == 1;
        match parsed {
            Ok(Some(cells)) => {
                if rows
                    .last()
                    .is_some_and(|row| row.cells.len() != cells.len())
                {
                    write_run(&mut out, &rows, false);
                    rows.clear();
                }
                rows.push(Row { source, cells });
            }
            end @ (Ok(None) | Err(())) => {
                write_run(&mut out, &rows, end.is_ok());
                rows.clear();
                out.push_str(source);
            }
        }
        if out.len() > RENDERED_MAX {
            return text.to_string();
        }
    }
    if in_block {
        return text.to_string();
    }
    write_run(&mut out, &rows, true);
    if out.len() > RENDERED_MAX {
        text.to_string()
    } else {
        out
    }
}
