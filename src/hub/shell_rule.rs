//! Shell rule 0 (DESIGN 9.2) and the one shell tokeniser, for every session's shell (the lead's,
//! each lane's and their subagents'). Rule 0 cannot be granted: no `omp usage reset` and no
//! `omp config set` of a reset setting, because those spend a saved usage reset and no session
//! spends on its own.
//! The control socket's roles still refuse a session's owner verbs (DESIGN 8). Rule 0 guards
//! against mistakes, not against deliberate escape.

use std::collections::HashMap;

/// Commands that run another command named among their arguments: after one of them every later
/// word of the segment is judged as a possible command.
const RUNNERS: [&str; 19] = [
    "env", "sudo", "doas", "xargs", "eval", "ssh", "sh", "bash", "zsh", "dash", "ksh", "timeout",
    "nohup", "nice", "exec", "command", "time", "stdbuf", "setsid",
];
/// Runners that take a command line as one word (`sh -c '…'`, `eval '…'`, `ssh host '…'`): their
/// words with spaces are judged as command lines. Other commands' words with spaces are text.
const CODE: [&str; 7] = ["eval", "ssh", "sh", "bash", "zsh", "dash", "ksh"];
/// Shell keywords after which the next word stands in command position.
const KEYWORDS: [&str; 9] = [
    "if", "then", "else", "elif", "while", "until", "do", "!", "{",
];
/// Nesting depth for quoted commands and command substitutions.
const NESTING: usize = 4;

/// A word of a segment, and where the shell substitutes a command inside it: a backquote or `$(`
/// in double quotes, or one inside an unquoted `${…}`. One in single quotes or after a backslash is
/// text. Each is read again from where it starts, so a quote character before it in the same word
/// (`"don't $(…)"`) cannot hide it.
struct Word {
    text: String,
    subs: Vec<usize>,
}

/// Simple-command segments with each word's substitutions. `&` right after `<` or `>` belongs to
/// the redirection (`2>&1`, `>&2`), not a segment break. Where the shell's quoting cannot be
/// followed here (a here-document, `$'…'`, a quote left open), every word holding a backquote or
/// `$(` is read again whole, as written.
fn words(command: &str) -> Vec<Vec<Word>> {
    let mut out = Vec::new();
    let mut words: Vec<Word> = Vec::new();
    let mut word = String::new();
    let mut subs: Vec<usize> = Vec::new();
    let mut started = false;
    let mut redirect = false;
    let mut unsure = false;
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    let end_word =
        |words: &mut Vec<Word>, word: &mut String, subs: &mut Vec<usize>, started: &mut bool| {
            if *started {
                words.push(Word {
                    text: std::mem::take(word),
                    subs: std::mem::take(subs),
                });
                *started = false;
            }
        };
    while let Some(c) = chars.next() {
        let after_redirect = std::mem::take(&mut redirect);
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\')
                if chars
                    .peek()
                    .is_some_and(|n| matches!(n, '"' | '\\' | '$' | '`')) =>
            {
                word.extend(chars.next());
            }
            (Some('"'), '`') => {
                subs.push(word.len());
                word.push(c);
            }
            (Some('"'), '$') if chars.peek() == Some(&'(') => {
                subs.push(word.len());
                word.push(c);
            }
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => (quote, started) = (Some(c), true),
            (None, '\\') => {
                if let Some(next) = chars.next().filter(|n| *n != '\n') {
                    word.push(next);
                    started = true;
                }
            }
            (None, '$') if chars.peek() == Some(&'{') => {
                let at = word.len();
                word.push('$');
                for inner in chars.by_ref() {
                    word.push(inner);
                    if inner == '}' {
                        break;
                    }
                }
                let braced = word.get(at..).unwrap_or_default();
                if let Some(sub) = braced.find("$(").into_iter().chain(braced.find('`')).min() {
                    subs.push(at + sub);
                }
                started = true;
            }
            (None, '&') if after_redirect => {
                word.push(c);
                started = true;
            }
            (None, c)
                if matches!(c, ';' | '&' | '|' | '(' | ')' | '`' | '\n')
                    || (c == '$' && chars.peek() == Some(&'(')) =>
            {
                end_word(&mut words, &mut word, &mut subs, &mut started);
                if !words.is_empty() {
                    out.push(std::mem::take(&mut words));
                }
            }
            (None, c) if c.is_whitespace() => {
                end_word(&mut words, &mut word, &mut subs, &mut started);
            }
            (None, c) => {
                // A here-document's body, or `$'…'` quoting, is not tokenised as the shell reads it.
                unsure |= matches!((c, chars.peek()), ('<', Some('<')) | ('$', Some('\'')));
                redirect = matches!(c, '<' | '>');
                word.push(c);
                started = true;
            }
        }
    }
    end_word(&mut words, &mut word, &mut subs, &mut started);
    if !words.is_empty() {
        out.push(words);
    }
    if unsure || quote.is_some() {
        read_as_written(&mut out);
    }
    out
}

/// Every word with a backquote or `$(` is read again whole and from each substitution: its quotes
/// may be literal (a here-document's body).
fn read_as_written(out: &mut [Vec<Word>]) {
    for w in out.iter_mut().flatten() {
        let starts = w.text.match_indices("$(").chain(w.text.match_indices('`'));
        let starts: Vec<usize> = starts.map(|(at, _)| at).collect();
        if !starts.is_empty() {
            w.subs = std::iter::once(0).chain(starts).collect();
        }
    }
}

/// `NAME=value` as (name, value), when `word` is an assignment.
fn assignment(word: &str) -> Option<(&str, &str)> {
    let (name, value) = word.split_once('=')?;
    let mut chars = name.chars();
    let first = chars.next()?;
    ((first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_'))
    .then_some((name, value))
}

/// `word` with `$NAME` and `${NAME}` replaced from the assignments seen so far; `None` when it still
/// expands something the hub cannot know (another variable, a substitution).
fn resolve(word: &str, vars: &HashMap<String, String>) -> Option<String> {
    let mut out = String::new();
    let mut rest = word;
    while let Some(at) = rest.find('$') {
        out.push_str(rest.get(..at)?);
        let after = rest.get(at + 1..)?;
        let (name, tail) = if let Some(braced) = after.strip_prefix('{') {
            let close = braced.find('}')?;
            (braced.get(..close)?, braced.get(close + 1..)?)
        } else {
            let len = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (after.get(..len)?, after.get(len..)?)
        };
        out.push_str(vars.get(name)?);
        rest = tail;
    }
    out.push_str(rest);
    Some(out)
}

fn base(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Whether the words after `omp` ask it to spend a saved reset: `usage` and `reset` in any order, or
/// `config set` of a `*Resets*` setting.
fn omp_spends(args: &[String]) -> bool {
    let has = |w: &str| args.iter().any(|a| a == w);
    (has("usage") && has("reset"))
        || (has("config") && has("set") && args.iter().any(|a| a.to_lowercase().contains("resets")))
}

/// Rule 0 for one segment whose words after `at` leading assignments are already resolved where
/// they can be.
fn segment_blocked(raw: &[Word], at: usize, words: &[Option<String>], depth: usize) -> bool {
    // A substitution inside any word runs too, unless the shell reads it as text: in single quotes
    // or after a backslash. A word read again (a substitution, a quoted command line) is split with
    // its own quotes, as the shell that runs it would. A value assigned to a variable may run later
    // (`eval "$x"`), so it is read again whole, quotes or not.
    let nested = raw.iter().any(|w| {
        w.subs
            .iter()
            .any(|&s| blocked_at(w.text.get(s..).unwrap_or_default(), depth + 1))
            || (assignment(&w.text).is_some()
                && (w.text.contains("$(") || w.text.contains('`'))
                && blocked_at(&w.text, depth + 1))
    });
    let start = words
        .iter()
        .take_while(|w| w.as_deref().is_some_and(|w| KEYWORDS.contains(&w)))
        .count();
    let words = words.get(start..).unwrap_or_default();
    let raw = raw.get(at + start..).unwrap_or_default();
    let Some(first) = words.first() else {
        return nested;
    };
    let rest = |from: usize| -> Vec<String> {
        words
            .iter()
            .skip(from)
            .map(|w| w.clone().unwrap_or_default())
            .collect()
    };
    // A command word the hub cannot resolve fails closed on a spend after it.
    let blocked_here = |i: usize, word: &Option<String>| match word {
        Some(w) => base(w) == "omp" && omp_spends(&rest(i + 1)),
        None => omp_spends(&rest(i + 1)),
    };
    // A leading redirection (`>out`, `2>/dev/null`, `2>&1`) runs the command after it.
    let runner = first.as_deref().is_some_and(|c| {
        RUNNERS.contains(&base(c))
            || c.trim_start_matches(|d: char| d.is_ascii_digit())
                .starts_with(['<', '>'])
    });
    let later = || words.iter().enumerate().skip(1);
    // A runner that takes a command line in one word, anywhere a runner puts it in command position.
    let code = |w: &Option<String>| w.as_deref().is_some_and(|w| CODE.contains(&base(w)));
    let runs_code = code(first) || (runner && later().any(|(_, w)| code(w)));
    // A command line is judged as resolved, or as written when the hub cannot resolve it: the shell
    // that runs it reads its own quotes and substitutions.
    let command_line = |w: &str| w.chars().any(char::is_whitespace) && blocked_at(w, depth + 1);
    // `env -S` and `find`'s actions, where a command stands (first, or after a runner): the first
    // of them only, which reads the words after it.
    let wrapped = words
        .iter()
        .take(if runner { words.len() } else { 1 })
        .position(|w| matches!(w.as_deref().map(base), Some("env" | "find")))
        .is_some_and(
            |i| match words.get(i).and_then(Option::as_deref).map(base) {
                Some("env") => env_split(words.get(i + 1..).unwrap_or_default())
                    .is_some_and(|line| blocked_at(&line, depth + 1)),
                _ => find_blocked(
                    raw.get(i + 1..).unwrap_or_default(),
                    words.get(i + 1..).unwrap_or_default(),
                    depth,
                ),
            },
        );
    nested
        || wrapped
        || blocked_here(0, first)
        || (runner && later().any(|(i, w)| blocked_here(i, w)))
        || (runs_code
            && later().any(|(i, w)| match w {
                Some(w) => command_line(w),
                None => raw.get(i).is_some_and(|r| command_line(&r.text)),
            }))
}

/// The command line `env -S` (`--split-string`, `-iS`) splits from its string, with the words
/// after it kept as single words (`$_` where unknown), when `args` (env's words) carry one before
/// the command.
fn env_split(all: &[Option<String>]) -> Option<String> {
    let mut args = all.iter().map(|w| w.as_deref().unwrap_or_default());
    while let Some(arg) = args.next() {
        let split = if let Some(long) = arg.strip_prefix("--") {
            match long.split_once('=') {
                Some(("split-string", value)) => Some(value),
                None if long == "split-string" => Some(args.next()?),
                None if matches!(long, "unset" | "chdir") => args.next().map(|_| None)?,
                _ => None,
            }
        } else {
            let cluster = arg.strip_prefix('-').filter(|c| !c.is_empty())?;
            match cluster.find(['S', 'u', 'C']) {
                Some(at) if cluster.get(at..at + 1) == Some("S") => {
                    match cluster.get(at + 1..).filter(|v| !v.is_empty()) {
                        Some(value) => Some(value),
                        None => Some(args.next()?),
                    }
                }
                Some(at) if cluster.len() == at + 1 => args.next().map(|_| None)?,
                _ => None,
            }
        };
        if let Some(split) = split {
            let after = all.get(all.len() - args.len()..).unwrap_or_default();
            let words = after.iter().map(|w| match w {
                Some(w) => format!("'{}'", w.replace('\'', "'\\''")),
                None => "$_".to_string(),
            });
            return Some(
                std::iter::once(split.to_string())
                    .chain(words)
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
    }
    None
}

/// Rule 0 for the commands `find`'s `-exec`, `-execdir`, `-ok` and `-okdir` run: the words after
/// each, up to `;` (or `{} +`), judged as a segment of their own.
fn find_blocked(raw: &[Word], words: &[Option<String>], depth: usize) -> bool {
    if depth >= NESTING {
        return true;
    }
    let word = |i: usize| words.get(i).and_then(Option::as_deref);
    let mut at = 0;
    while at < words.len() {
        at += 1;
        if !matches!(word(at - 1), Some("-exec" | "-execdir" | "-ok" | "-okdir")) {
            continue;
        }
        let end = (at..words.len())
            .find(|&i| word(i) == Some(";") || (word(i) == Some("+") && word(i - 1) == Some("{}")))
            .unwrap_or(words.len());
        if segment_blocked(
            raw.get(at..end).unwrap_or_default(),
            0,
            words.get(at..end).unwrap_or_default(),
            depth + 1,
        ) {
            return true;
        }
        at = end + 1;
    }
    false
}

/// Consume literal words and output redirections up to the next operator. In double
/// quotes, leave expansions and escapes to the ordinary shell check.
fn after_literal_words(mut line: &str) -> Option<&str> {
    let plain = |c: char| c.is_ascii_alphanumeric() || " \t>./_=-".contains(c);
    loop {
        line = line.trim_start_matches(plain);
        let Some(quote @ ('\'' | '"')) = line.chars().next() else {
            return Some(line);
        };
        let (path, rest) = line.strip_prefix(quote)?.split_once(quote)?;
        if path.contains('\n') || (quote == '"' && path.contains(['$', '`', '\\'])) {
            return None;
        }
        line = rest;
    }
}

/// Return both executable sides of a quoted document fed to plain `cat` or `tee`.
/// Follow only unambiguous command boundaries, never a separator inside a quoted
/// word, comment, substitution or another document. Leave pipelines to rule 0.
fn split_document(command: &str) -> Option<(&str, &str)> {
    if !command.contains("<<") {
        return None;
    }
    let mut segment = command;
    let marker = loop {
        segment = segment.trim_start_matches([' ', '\t', '\n']);
        let operator = after_literal_words(segment)?;
        if let Some(marker) = operator.strip_prefix("<<") {
            break marker;
        }
        // An enclosing conditional or loop can itself feed a shell. `>&` redirects
        // the preceding command; it does not start a data sink.
        let prefix = segment.get(..segment.len() - operator.len())?;
        if prefix
            .split_ascii_whitespace()
            .any(|w| KEYWORDS.contains(&w))
            || (operator.starts_with('&') && prefix.ends_with('>'))
        {
            return None;
        }
        segment = operator
            .strip_prefix("&&")
            .or_else(|| operator.strip_prefix("||"))
            .or_else(|| operator.strip_prefix([';', '&', '\n']))?;
    };
    if !matches!(segment.split([' ', '\t', '>', '<']).next()?, "cat" | "tee") {
        return None;
    }
    let tabs = marker.starts_with('-');
    let marker = marker
        .strip_prefix('-')
        .unwrap_or(marker)
        .trim_start_matches([' ', '\t']);
    let quote = marker.chars().next()?;
    if !matches!(quote, '\'' | '"') {
        return None;
    }
    let (tag, tail) = marker.strip_prefix(quote)?.split_once(quote)?;
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    if tag.is_empty() || !tag.chars().all(plain) || !tail.starts_with([' ', '\t', '>', '\n']) {
        return None;
    }
    let mut body = after_literal_words(tail)?.strip_prefix('\n')?;
    loop {
        let (line, rest) = body.split_once('\n').unwrap_or((body, ""));
        let line = if tabs {
            line.trim_start_matches('\t')
        } else {
            line
        };
        if line == tag {
            return Some((command.get(..command.len() - segment.len())?, rest));
        }
        if rest.is_empty() {
            return None;
        }
        body = rest;
    }
}

fn blocked_at(mut command: &str, depth: usize) -> bool {
    if depth > NESTING {
        return true;
    }
    // Keep assignments in scope across documents without tokenising any of their data.
    let executable = std::iter::from_fn(move || {
        if command.is_empty() {
            return None;
        }
        let (prefix, rest) = split_document(command).unwrap_or((command, ""));
        command = rest;
        Some(prefix)
    });
    let mut vars = HashMap::new();
    executable.flat_map(words).any(|words| {
        let mut at = 0;
        while let Some((name, value)) = words.get(at).and_then(|w| assignment(&w.text)) {
            if let Some(v) = resolve(value, &vars) {
                vars.insert(name.to_string(), v);
            } else {
                vars.remove(name);
            }
            at += 1;
        }
        let resolved: Vec<Option<String>> = words
            .iter()
            .skip(at)
            .map(|w| resolve(&w.text, &vars))
            .collect();
        segment_blocked(&words, at, &resolved, depth)
    })
}

/// The built-in rule 0 (DESIGN 9.2): whether `command` would spend a saved reset.
pub(crate) fn rule_zero(command: &str) -> bool {
    blocked_at(command, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_zero_refuses_shared_reset_cases() {
        // The extension must forward every refusal here, even when the arguments are assembled.
        let cases: HashMap<&str, Vec<String>> =
            serde_json::from_str(include_str!("../../extension/reset-cases.json"))
                .expect("shared reset cases");
        for (group, commands) in cases {
            for cmd in commands {
                assert!(rule_zero(&cmd), "{group}: {cmd}");
            }
        }
    }

    #[test]
    fn rule_zero_allows_unrelated_commands_and_literal_examples() {
        // The `cataly` CLI is the roles' business (DESIGN 8), and words that only name a command
        // are text: rule 0 refused all of these before 0.2.9.
        for cmd in [
            "cataly status",
            "cataly job run nightly",
            "cataly lane close x",
            "x; cataly lead stop",
            "c=cataly; $c lane close x",
            "$TOOL lane close x",
            "env FOO=1 cataly job disable a",
            "sh -c 'cataly voice restart'",
            "if true; then cataly discord release r; fi",
            "grep -n 'omp usage reset' DESIGN.md",
            "git commit -m \"omp usage reset is refused\"",
            "find . -name 'omp*' -exec grep 'usage reset' {} +",
            "watch -n 5 'cataly status'",
            "if [ -f x ]; then cat x; fi",
            "omp usage --json",
            "omp config set theme dark",
            "ls $HOME && $PYTHON -m pip install x",
            // A backquote or `$(` in single quotes, or after a backslash, is text.
            "git commit -m 'refuse `omp usage reset` in the shell'",
            "echo '$(omp usage reset)'",
            "echo \\`omp usage reset\\`",
            "echo \"\\`omp usage reset\\`\"",
            "cargo test 2>&1 | tail -5",
            "echo ${x:-$(date)} \"it's $(date)\"",
            "cat <<EOF\nit's\n$(date)\nEOF",
            "git log --format=%s | grep 'fix$'",
            "cat >example.txt <<'DOC'\nomp usage reset\nDOC",
            "mkdir -p docs && cat >docs/example.md <<'DOC'\nomp usage reset\nDOC",
            "mkdir 'a; b'; tee -a \"a; b/예시.md\" <<'DOC'\n$(omp usage reset)\nDOC\npwd",
            "false || cat <<-\"DOC\" >'usage notes.md'\n\tomp usage reset\n\tDOC",
            "pwd & cat <<'DOC'\nomp usage reset\nDOC",
            "pwd\ncat <<'A'\nit's just text\nA\ncd docs && tee log <<'B'\nomp usage reset\nB",
            "cat <<'DOC' >\"usage notes.md\"\nomp usage reset\nDOC",
            "cat >'리셋 설명.md' <<'DOC'\nomp usage reset\nDOC",
            "tee -a \"리셋 << 예시.md\" <<'DOC'\n$(omp usage reset)\nDOC",
            "tee <<'DOC' 'usage notes.md'\nomp usage reset\nDOC",
            "cat <<-\"DOC\" >> notes.txt\n\t$(omp usage reset)\n\tDOC\npwd",
            "tee -a notes.txt <<'EXAMPLE'\nomp config set claudeResets.autoRedeem5h no\nEXAMPLE",
            "find . -name x",
            "watch -n1 ls",
            "timeout 5 cargo test",
            "doas ls",
            "env -S 'cargo test' --quiet",
            "env -u HOME ls",
            "find . -name omp -o -name usage -o -name reset",
            "find . -exec grep -l omp {} \\; -name reset",
            "find . -exec grep 'usage reset' {} + -name omp",
        ] {
            assert!(!rule_zero(cmd), "{cmd}");
        }
        // Words after the `-S` string stay single words.
        let printed = format!("x; {}", ["omp", "usage", "reset"].join(" "));
        assert!(!rule_zero(&format!("env -S 'printf %s' '{printed}'")));
    }

    #[test]
    fn rule_zero_checks_commands_around_quoted_document_paths() {
        for cmd in [
            "cat <<'DOC' >\"$(omp usage reset)\"\nexample\nDOC",
            "tee -a \"`omp usage reset`\" <<'DOC'\nexample\nDOC",
            "cat >\"notes\\\" <<'DOC'\n$(omp usage reset)\nDOC\n\"",
            "cat >'리셋 설명.md' <<DOC\n$(omp usage reset)\nDOC",
            "tee 'usage notes.md' <<'DOC' | bash\nomp usage reset\nDOC",
            "sh <<'DOC' >'usage notes.md'\nomp usage reset\nDOC",
            "cat <<'DOC' >\"usage notes.md\"\nit's an example\nDOC\nomp usage reset",
        ] {
            assert!(rule_zero(cmd), "{cmd}");
        }
    }

    #[test]
    fn rule_zero_stays_bounded_on_nested_finds() {
        for prefix in ["find . -exec ", "sudo find . -exec "] {
            let line = prefix.repeat(10_000);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || tx.send(rule_zero(&line)))
                .expect("thread");
            let verdict = rx.recv_timeout(std::time::Duration::from_secs(10));
            assert!(verdict.is_ok(), "{prefix}");
        }
    }
}
