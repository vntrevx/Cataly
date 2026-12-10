//! The follow-ups Cataly promises the owner (WS req. 75f-75k): read from the words of each answer it
//! posts, kept in the store, and checked against what it posts afterwards. A promise to come back
//! at a time, after a delay, on a repeat, or when work ends that passes with nothing posted becomes
//! an urgent `promise.due` event, so Cataly is woken to keep it instead of the owner having to ask.
//!
//! Reading leans towards finding a promise: a missed one costs the owner a silent room, a false
//! one a single extra wake. A sentence promises only with a first-person commitment (`할게`,
//! `하겠습니다`, `I'll`); a time in a clause told in the past, or given only as an estimate
//! (`ETA 23:00`), promises nothing.

use std::sync::LazyLock;

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::jobs::Jobs;
use crate::jobs::event::{Emit, EventKind, Severity, one_line};
use crate::log;
use crate::store::Store;
use crate::store::coord::{CoordWrite, PROMISE};
use crate::sys::now_ms;

/// How long past its time a promise waits for the follow-up before Cataly is woken.
pub(crate) const GRACE_MS: i64 = 10 * 60_000;
/// The longest a repeat, or a wait for work to end, is watched.
const WATCH_MS: i64 = 24 * 3_600_000;
/// How long a promise to tell when something ends waits for a work session to name it.
const UNKNOWN_WAIT_MS: i64 = 3_600_000;
/// The furthest ahead a time is taken as a promise.
const AHEAD_MAX_MS: i64 = 36 * 3_600_000;
/// The shortest and longest repeat taken.
const EVERY_MIN_MS: i64 = 5 * 60_000;
const EVERY_MAX_MS: i64 = 12 * 3_600_000;
/// How much of the promising sentence is kept, in characters.
const SAID_MAX: usize = 200;
/// How often the kept promises are checked.
const CHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// What a sentence promises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A follow-up by this instant (a time of day, or a delay from the answer), epoch ms.
    By(i64),
    /// A follow-up every this many milliseconds.
    Every(i64),
    /// A follow-up when the work it is about ends.
    When,
}

/// One promise read from an answer, with the sentence that made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Promise {
    pub(crate) kind: Kind,
    pub(crate) said: String,
}

/// The fixed patterns, compiled once.
struct Patterns {
    /// Korean first-person commitments other than the `ㄹ게` and `겠` endings ([`commits`]):
    /// `할 예정`, `올릴 거예요`, `볼 테니`.
    ko_commit: Regex,
    en_commit: Regex,
    en_past: Regex,
    estimate: Regex,
    /// `22:25`, `9:05 pm`.
    clock: Regex,
    /// `10시`, `10시 반`, `10시 30분`; `시간` (hours) is no time of day.
    ko_hour: Regex,
    /// `at 10`, `by 10pm`, `around 9 am`; a bare hour needs its preposition.
    en_hour: Regex,
    /// `30분 후`, `한 시간 반 뒤`, `1시간 30분 안에`.
    ko_after: Regex,
    /// `in 30 minutes`, `within an hour`, `in about half an hour`.
    en_after: Regex,
    /// `30분마다`, `1시간 간격으로`, `시간마다`, `매시간`, `매 30분`.
    ko_every: Regex,
    /// `every 30 minutes`, `every hour`, `hourly`.
    en_every: Regex,
    /// `끝나면`, `나오는 대로`, `완료되자마자`.
    ko_when: Regex,
    /// `when it finishes`, `once the run is done`, `as soon as CI passes`, `if it ends early`.
    en_when: Regex,
    /// The end of a repeat: `보고 그만`, `마지막 보고`, `final update`.
    stops: Regex,
}

static PATTERNS: LazyLock<Result<Patterns, String>> = LazyLock::new(|| {
    let re = |p: &str| Regex::new(p).map_err(|e| e.to_string());
    Ok(Patterns {
        ko_commit: re(r"(할|릴|볼|줄|올)\s?(거예요|거에요|거야|겁니다|것입니다|예정|테니)")?,
        en_commit: re(
            r"\b(i'll|i will|i'm going to|i am going to|i shall|we'll|we will|let you know|get back to you|will (check|report|update|post|send|ping|follow up|look|share|confirm|reply|answer|circle back|come back|write))\b",
        )?,
        en_past: re(
            r"\b(was|were|did|had|finished|started|ended|completed|posted|sent|ago|yesterday)\b",
        )?,
        estimate: re(
            r"\beta\b|예상|expected|estimated|projected|(종료|완료|끝날|마칠|도착|될)\s?예정",
        )?,
        clock: re(r"(\d{1,2}):(\d{2})(\s*(am|pm))?")?,
        ko_hour: re(r"(\d{1,2})\s?시(간)?(\s?(\d{1,2})\s?분|\s?(반))?")?,
        en_hour: re(r"(\b(at|by|around|before|until|till)\s+)?\b(\d{1,2})\s*(am|pm)?\b")?,
        ko_after: re(
            r"(?:(\d+(?:\.\d+)?|한|두|세|네|다섯|여섯)\s?시간(\s?반)?)?\s?(?:(\d+)\s?분)?\s?(?:정도|쯤|가량)?\s?(후|뒤|안|내로|이내|있다가)",
        )?,
        en_after: re(
            r"\b(in|within)\s+(about\s+|around\s+|roughly\s+|~\s*)?(\d+(?:\.\d+)?|an?|one|two|three|four|five|ten|fifteen|twenty|thirty|forty|half an?|a few)\s*(minutes?|mins?|hours?|hrs?)\b",
        )?,
        ko_every: re(
            r"(?:(\d+(?:\.\d+)?|한|두|세|네|다섯|여섯)\s?)?(시간|분)\s?(마다|간격|에\s?한\s?번)|매\s?(\d+)?\s?(시간|분)",
        )?,
        en_every: re(
            r"\bevery\s+(\d+(?:\.\d+)?|an?|one|two|three|four|six|twelve|half an?)?\s*(minutes?|mins?|hours?|hrs?)\b|\b(half-hourly|hourly)\b",
        )?,
        ko_when: re(
            r"(끝나|끝내|마치|마무리되|완료되|완료하|나오|올라오|들어오|도착하|통과하|제출되|머지되|배포되|준비되|돌아오|뜨)(면|는\s?대로|자마자)",
        )?,
        en_when: re(
            r"\b(when|once|as soon as|after|if)\b[^,;]{0,60}?\b(finish(es|ed)?|done|complete[sd]?|lands?|ready|pass(es)?|merged?|ends?|comes? (back|in|out)|results?|is up|goes through)\b",
        )?,
        stops: re(
            r"(보고|업데이트)[^.!?\n]{0,12}?(그만|멈추|멈출|중단|끝낼|마칠)|더\s?(이상|는)\s?(보고|알림)|마지막\s?(보고|업데이트)|\b(final update|last update|stop (the )?updates|no more updates)\b",
        )?,
    })
});

/// The patterns; `None` (logged) if one did not compile, which the tests rule out.
fn patterns() -> Option<&'static Patterns> {
    match &*PATTERNS {
        Ok(p) => Some(p),
        Err(e) => {
            log::warn("promise patterns not compiled", &[("error", e)]);
            None
        }
    }
}

/// The promises in `text`, an answer posted at `now` (epoch ms) on a machine in `zone`: at most one
/// of each kind, the earliest time and the shortest repeat.
pub(crate) fn read(text: &str, now: i64, zone: &TimeZone) -> Vec<Promise> {
    let Some(pat) = patterns() else {
        return Vec::new();
    };
    let mut by: Option<Promise> = None;
    let mut every: Option<Promise> = None;
    let mut when: Option<Promise> = None;
    for sentence in sentences(&normal(text)) {
        if !commits(pat, &sentence) {
            continue;
        }
        let said = || one_line(sentence.trim(), SAID_MAX);
        for clause in clauses(&sentence) {
            if !past(pat, clause)
                && !pat.estimate.is_match(clause)
                && let Some(at) = due(pat, clause, now, zone)
                && by
                    .as_ref()
                    .is_none_or(|p| matches!(p.kind, Kind::By(t) if at < t))
            {
                by = Some(Promise {
                    kind: Kind::By(at),
                    said: said(),
                });
            }
            if let Some(period) = period(pat, clause)
                && every
                    .as_ref()
                    .is_none_or(|p| matches!(p.kind, Kind::Every(t) if period < t))
            {
                every = Some(Promise {
                    kind: Kind::Every(period),
                    said: said(),
                });
            }
            if when.is_none() && (ko_when(pat, clause) || pat.en_when.is_match(clause)) {
                when = Some(Promise {
                    kind: Kind::When,
                    said: said(),
                });
            }
        }
    }
    [by, every, when].into_iter().flatten().collect()
}

/// Whether `text` ends the promised repeats in its room.
pub(crate) fn stops(text: &str) -> bool {
    patterns().is_some_and(|pat| pat.stops.is_match(&normal(text)))
}

/// Lower case, straight apostrophes, `a.m.`/`p.m.` as `am`/`pm`, no emphasis marks.
fn normal(text: &str) -> String {
    text.to_lowercase()
        .replace(['’', '‘'], "'")
        .replace("a.m.", "am")
        .replace("p.m.", "pm")
        .replace(['*', '_', '`'], "")
}

/// Sentences: lines, cut after `.`, `!`, `?` or `。` that ends a word.
fn sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\n' {
            out.push(std::mem::take(&mut current));
            continue;
        }
        current.push(c);
        if matches!(c, '.' | '!' | '?' | '。') && chars.peek().is_none_or(|n| n.is_whitespace()) {
            out.push(std::mem::take(&mut current));
        }
    }
    out.push(current);
    out.retain(|s| !s.trim().is_empty());
    out
}

/// Clauses of a sentence: cut after `,` and `;`, and after `and`, `but`, `then`, `고`, `는데`, `지만`,
/// `며`.
fn clauses(sentence: &str) -> Vec<&str> {
    let mut cuts = vec![0];
    for (at, c) in sentence.char_indices() {
        if matches!(c, ',' | ';' | '，') {
            cuts.push(at + c.len_utf8());
        }
    }
    for joint in [" and ", " but ", " then ", "고 ", "는데 ", "지만 ", "며 "] {
        for (at, _) in sentence.match_indices(joint) {
            cuts.push(at + joint.len());
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    cuts.push(sentence.len());
    cuts.iter()
        .zip(cuts.iter().skip(1))
        .filter_map(|(from, to)| sentence.get(*from..*to))
        .filter(|c| !c.trim().is_empty())
        .collect()
}

/// The final consonant of a Hangul syllable (0 none, 8 ㄹ, 20 ㅆ), `None` for anything else.
fn final_of(c: char) -> Option<u32> {
    let code = u32::from(c);
    (0xAC00..=0xD7A3)
        .contains(&code)
        .then(|| (code - 0xAC00) % 28)
}

/// Whether `sentence` commits its speaker: a Korean `ㄹ게`/`ㄹ께` ending (`할게`, `드릴게`), `겠` after
/// a verb of doing (`하겠`, `드리겠`, `보겠`), the other Korean forms of `ko_commit`, or an English
/// first-person future.
fn commits(pat: &Patterns, sentence: &str) -> bool {
    if pat.ko_commit.is_match(sentence) || pat.en_commit.is_match(sentence) {
        return true;
    }
    let chars: Vec<char> = sentence.chars().collect();
    chars
        .iter()
        .zip(chars.iter().skip(1))
        .enumerate()
        .any(|(i, (&before, &at))| {
            let after = chars.get(i + 2).copied();
            let rieul = final_of(before) == Some(8) && !matches!(before, '알' | '될' | '길' | '멀');
            let ending = after.is_none_or(|a| a == '요' || final_of(a).is_none());
            ((at == '게' || at == '께') && rieul && ending)
                || (at == '겠' && matches!(before, '하' | '리' | '보' | '주' | '오' | '가'))
        })
}

/// Whether `clause` is told in the past: a Korean syllable ending in ㅆ (not `있` or `겠`), or an
/// English past form.
fn past(pat: &Patterns, clause: &str) -> bool {
    clause
        .chars()
        .any(|c| final_of(c) == Some(20) && !matches!(c, '있' | '겠'))
        || pat.en_past.is_match(clause)
}

/// Whether `clause` promises to tell when something ends (`끝나면`, not `끝나면서`).
fn ko_when(pat: &Patterns, clause: &str) -> bool {
    pat.ko_when
        .find_iter(clause)
        .any(|m| !clause.get(m.end()..).unwrap_or("").starts_with('서'))
}

/// A number in words or digits; `None` when it is neither.
fn amount(word: &str) -> Option<f64> {
    Some(match word.trim() {
        "" | "a" | "an" | "one" | "한" => 1.0,
        "two" | "두" => 2.0,
        "three" | "세" => 3.0,
        "four" | "네" => 4.0,
        "five" | "다섯" | "a few" => 5.0,
        "six" | "여섯" => 6.0,
        "ten" => 10.0,
        "twelve" => 12.0,
        "fifteen" => 15.0,
        "twenty" => 20.0,
        "thirty" => 30.0,
        "forty" => 40.0,
        "half a" | "half an" => 0.5,
        digits => digits.parse().ok()?,
    })
}

/// Milliseconds in `amount` of `unit` (minutes or hours, in either language).
#[allow(clippy::cast_possible_truncation)]
fn span(amount: f64, unit: &str) -> i64 {
    let minutes = if unit.starts_with('h') || unit == "시간" {
        amount * 60.0
    } else {
        amount
    };
    (minutes * 60_000.0).round() as i64
}

/// The text of group `i`, or "".
fn group<'t>(c: &Captures<'t>, i: usize) -> &'t str {
    c.get(i).map_or("", |m| m.as_str())
}

/// The instant `clause` promises, if any: the earliest time of day it names, or the end of the
/// delay it names from `now`.
fn due(pat: &Patterns, clause: &str, now: i64, zone: &TimeZone) -> Option<i64> {
    let mut found: Vec<i64> = Vec::new();
    let tomorrow = clause.contains("내일") || clause.contains("tomorrow");
    let clock = |h: &str, m: u32, meridiem: Meridiem| {
        // `09:00` is a 24-hour time; `9:00` and `9시` may be either half of the day.
        at_time(num(h), m, meridiem, h.len() == 2, tomorrow, now, zone)
    };
    let before = |at: usize| clause.get(..at).unwrap_or("");
    let mut covered: Vec<std::ops::Range<usize>> = Vec::new();
    for c in pat.clock.captures_iter(clause) {
        let (Some(whole), Some(hour)) = (c.get(0), c.get(1)) else {
            continue;
        };
        if bounded(clause, &whole.range()) {
            let meridiem = Meridiem::of(c.get(4).map(|m| m.as_str()), before(whole.start()));
            found.extend(clock(hour.as_str(), num(group(&c, 2)), meridiem));
        }
        covered.push(whole.range());
    }
    for c in pat.ko_hour.captures_iter(clause) {
        let Some(hour) = c.get(1) else {
            continue;
        };
        if c.get(2).is_some() || !bounded(clause, &hour.range()) {
            continue;
        }
        let minute = if c.get(5).is_some() {
            30
        } else {
            num(group(&c, 4))
        };
        let meridiem = Meridiem::of(None, before(hour.start()));
        // `시` hours are never written with a leading zero for the 24-hour clock.
        found.extend(at_time(
            num(hour.as_str()),
            minute,
            meridiem,
            false,
            tomorrow,
            now,
            zone,
        ));
    }
    for c in pat.en_hour.captures_iter(clause) {
        let (Some(whole), Some(hour)) = (c.get(0), c.get(3)) else {
            continue;
        };
        if covered.iter().any(|r| r.contains(&hour.start())) || !bounded(clause, &hour.range()) {
            continue;
        }
        let rest = clause.get(whole.end()..).unwrap_or("").trim_start();
        let named = c.get(4).is_some()
            || (c.get(1).is_some()
                && (rest.is_empty()
                    || rest.starts_with(|ch: char| ch.is_ascii_punctuation())
                    || [
                        "o'clock", "today", "tonight", "tomorrow", "and ", "then", "kst", "utc",
                    ]
                    .iter()
                    .any(|w| rest.starts_with(w))));
        if named {
            let meridiem = Meridiem::of(c.get(4).map(|m| m.as_str()), before(whole.start()));
            found.extend(at_time(
                num(hour.as_str()),
                0,
                meridiem,
                false,
                tomorrow,
                now,
                zone,
            ));
        }
    }
    for c in pat.ko_after.captures_iter(clause) {
        let hours = c
            .get(1)
            .and_then(|m| amount(m.as_str()))
            .map(|h| span(h, "시간"));
        let half = c.get(2).map(|_| span(0.5, "시간"));
        let minutes = c
            .get(3)
            .and_then(|m| m.as_str().parse::<f64>().ok())
            .map(|m| span(m, "분"));
        if hours.is_some() || minutes.is_some() {
            found.push(now + hours.unwrap_or(0) + half.unwrap_or(0) + minutes.unwrap_or(0));
        }
    }
    for c in pat.en_after.captures_iter(clause) {
        if let Some(n) = amount(group(&c, 3)) {
            found.push(now + span(n, group(&c, 4)));
        }
    }
    found
        .into_iter()
        .filter(|t| *t > now && *t - now <= AHEAD_MAX_MS)
        .min()
}

/// Whether the number at `range` of `text` stands alone: no letter, digit, `:`, `.` or `+` right
/// before it (`v1`, `12:30:45`, `+09:00`), and no digit right after it.
fn bounded(text: &str, range: &std::ops::Range<usize>) -> bool {
    let before = text.get(..range.start).and_then(|t| t.chars().next_back());
    let after = text.get(range.end..).and_then(|t| t.chars().next());
    before.is_none_or(|c| !c.is_ascii_alphanumeric() && !matches!(c, ':' | '.' | '+'))
        && after.is_none_or(|c| !c.is_ascii_digit())
}

fn num(text: &str) -> u32 {
    text.parse().unwrap_or(0)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Meridiem {
    Am,
    Pm,
    Either,
}

impl Meridiem {
    /// From an English `am`/`pm`, else a word just before the time (`오후 3시`, `tonight at 10`).
    fn of(english: Option<&str>, before: &str) -> Self {
        match english.map(str::trim) {
            Some("am") => return Self::Am,
            Some("pm") => return Self::Pm,
            _ => {}
        }
        let skip = before.chars().count().saturating_sub(12);
        let tail: String = before.chars().skip(skip).collect();
        if ["오후", "저녁", "밤", "tonight", "evening"]
            .iter()
            .any(|w| tail.contains(w))
        {
            Self::Pm
        } else if ["오전", "아침", "새벽", "morning"]
            .iter()
            .any(|w| tail.contains(w))
        {
            Self::Am
        } else {
            Self::Either
        }
    }
}

/// The first instant after `now` at `h:m` in `zone` (tomorrow's with `tomorrow`). An hour without
/// a half of the day, not written as a 24-hour `HH`, may be either half.
fn at_time(
    h: u32,
    m: u32,
    meridiem: Meridiem,
    two_digits: bool,
    tomorrow: bool,
    now: i64,
    zone: &TimeZone,
) -> Option<i64> {
    if h > 23 || m > 59 {
        return None;
    }
    let hours: Vec<u32> = match meridiem {
        Meridiem::Pm if h < 12 => vec![h + 12],
        Meridiem::Am if h == 12 => vec![0],
        Meridiem::Either if h <= 12 && !two_digits => vec![h % 12, h % 12 + 12],
        _ => vec![h],
    };
    let today: Date = Timestamp::from_millisecond(now)
        .ok()?
        .to_zoned(zone.clone())
        .date();
    let days: Vec<Date> = if tomorrow {
        vec![today.tomorrow().ok()?]
    } else {
        vec![today, today.tomorrow().ok()?]
    };
    days.iter()
        .flat_map(|d| hours.iter().map(move |h| (*d, *h)))
        .filter_map(|(d, h)| {
            let h = i8::try_from(h).ok()?;
            let m = i8::try_from(m).ok()?;
            d.at(h, m, 0, 0)
                .to_zoned(zone.clone())
                .ok()
                .map(|z| z.timestamp().as_millisecond())
        })
        .filter(|t| *t > now)
        .min()
}

/// The repeat `clause` promises, in milliseconds.
fn period(pat: &Patterns, clause: &str) -> Option<i64> {
    let ko = pat.ko_every.captures_iter(clause).filter_map(|c| {
        let (n, unit) = match (c.get(2), c.get(5)) {
            (Some(unit), _) => (group(&c, 1), unit.as_str()),
            (None, Some(unit)) => (group(&c, 4), unit.as_str()),
            (None, None) => return None,
        };
        Some(span(amount(n)?, unit))
    });
    let en = pat.en_every.captures_iter(clause).filter_map(|c| {
        match c.get(3).map(|m| m.as_str()) {
            Some("hourly") => return Some(span(1.0, "hours")),
            Some(_) => return Some(span(30.0, "minutes")),
            None => {}
        }
        Some(span(amount(group(&c, 1))?, group(&c, 2)))
    });
    ko.chain(en)
        .filter(|p| (EVERY_MIN_MS..=EVERY_MAX_MS).contains(p))
        .min()
}

/// One kept promise, a coordination document of kind [`PROMISE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Kept {
    pub(crate) relay: String,
    /// The room of the owner message answered, and that message.
    pub(crate) room: String,
    pub(crate) message: String,
    /// `by`, `every` or `when`.
    pub(crate) kind: String,
    pub(crate) said: String,
    pub(crate) set_ms: i64,
    /// `by`: the instant promised. `every`: when the next follow-up is owed.
    #[serde(default)]
    pub(crate) due_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) period_ms: Option<i64>,
    /// The work session it is about (`every`, `when`), once known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) key: Option<String>,
    /// `every`: follow-ups count from here.
    #[serde(default)]
    pub(crate) from_ms: i64,
}

impl Kept {
    /// The store ID: one `by` and one `when` per owner message, one `every` per room.
    fn id(&self) -> String {
        match self.kind.as_str() {
            "every" => format!("every:{}:{}", self.relay, self.room),
            kind => format!("{kind}:{}:{}/{}", self.relay, self.room, self.message),
        }
    }

    fn reference(&self) -> String {
        format!("{}:{}/{}", self.relay, self.room, self.message)
    }
}

/// The optional model that reads the candidate sentences next to the rules (`[cataly]
/// promise_model`): one OMP run in print mode, with no session, tools, extensions, skills, rules
/// or context files.
#[derive(Debug, Clone)]
pub(crate) struct Judge {
    /// The OMP executable Cataly runs its sessions with.
    pub(crate) exe: std::path::PathBuf,
    /// An OMP model selector.
    pub(crate) model: String,
    /// The provider credentials the owner lets OMP children have (`[sessions] credentials`).
    pub(crate) env: Vec<(String, String)>,
    pub(crate) timeout: std::time::Duration,
}

/// How long the model may take to read an answer.
pub(crate) const JUDGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
/// The most candidate sentences sent to the model, and the longest reply read.
const CANDIDATES_MAX: usize = 20;
const REPLY_CAP: u64 = 64 * 1024;

impl Judge {
    /// The judge `config` asks for, run with `exe`; `None` without `[cataly] promise_model`.
    pub(crate) fn of(
        config: &crate::config::Config,
        exe: Option<std::path::PathBuf>,
    ) -> Option<Self> {
        let model = config.lead.as_ref()?.promise_model.clone()?;
        let mut env: Vec<(String, String)> = crate::omp::child_env()
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        for name in &config.sessions.credentials {
            if let Ok(value) = std::env::var(name) {
                env.push((name.clone(), value));
            }
        }
        Some(Self {
            exe: exe?,
            model,
            env,
            timeout: JUDGE_TIMEOUT,
        })
    }

    /// The promises the model reads in `sentences`, from an answer posted at `now` in `zone`.
    async fn read(
        &self,
        sentences: &[String],
        now: i64,
        zone: &TimeZone,
    ) -> Result<Vec<Promise>, String> {
        let argv = vec![
            self.exe.display().to_string(),
            "-p".into(),
            "--no-session".into(),
            "--no-tools".into(),
            "--no-extensions".into(),
            "--no-skills".into(),
            "--no-rules".into(),
            "--no-context-files".into(),
            format!("--model={}", self.model),
            judge_prompt(sentences, now, zone),
        ];
        let env: Vec<(&str, &str)> = self
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let spec = crate::sys::command::Spec {
            argv: &argv,
            cwd: None,
            env: &env,
            timeout: self.timeout,
            kill_grace: crate::sys::command::KILL_GRACE,
            output_cap: REPLY_CAP,
            output: crate::sys::command::Output::Capture,
        };
        let done = crate::sys::command::run(&spec)
            .await
            .map_err(|e| e.to_string())?;
        if done.timed_out {
            return Err(format!("no reply within {} s", self.timeout.as_secs()));
        }
        if !done.success() {
            return Err(format!("OMP exited with {:?}", done.exit));
        }
        judged(&String::from_utf8_lossy(&done.stdout), sentences, now)
    }
}

/// What the model is asked: the sentences numbered, the time and zone they were posted at, and the
/// one JSON object to answer with.
fn judge_prompt(sentences: &[String], now: i64, zone: &TimeZone) -> String {
    let posted = Timestamp::from_millisecond(now).map_or_else(
        |_| now.to_string(),
        |t| {
            t.to_zoned(zone.clone())
                .strftime("%Y-%m-%dT%H:%M:%S%:z (%A)")
                .to_string()
        },
    );
    let mut prompt = format!(
        "Below are numbered sentences from one message an assistant posted to its owner at {posted}. \
         Find each sentence where the assistant commits itself to post to the owner again later: \
         by a time of day or after a delay (kind \"by\", with \"at\": that instant as RFC 3339 with \
         its offset), on a repeat (kind \"every\", with \"every_minutes\"), or when some work ends or \
         a result arrives (kind \"when\"). A time told in the past, or only an estimate of when \
         something else happens, is no commitment. Answer with one JSON object and nothing else: \
         {{\"promises\": [{{\"sentence\": 1, \"kind\": \"by\", \"at\": \"...\"}}]}}, or \
         {{\"promises\": []}}.\n"
    );
    for (i, sentence) in sentences.iter().enumerate() {
        let _ = std::fmt::Write::write_fmt(&mut prompt, format_args!("{}. {sentence}\n", i + 1));
    }
    prompt
}

/// One promise in the model's reply.
#[derive(Deserialize)]
struct Judged {
    sentence: usize,
    kind: String,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    every_minutes: Option<f64>,
}

/// The promises in the model's `reply`: its one JSON object (the first `{` to the last `}`), each
/// promise checked like the rules' (a time ahead within reach, a repeat within bounds).
fn judged(reply: &str, sentences: &[String], now: i64) -> Result<Vec<Promise>, String> {
    #[derive(Deserialize)]
    struct Reply {
        promises: Vec<Judged>,
    }
    let object = reply
        .find('{')
        .zip(reply.rfind('}'))
        .and_then(|(from, to)| reply.get(from..=to))
        .ok_or("the reply holds no JSON object")?;
    let parsed: Reply = serde_json::from_str(object).map_err(|e| format!("reply: {e}"))?;
    Ok(parsed
        .promises
        .into_iter()
        .filter_map(|j| {
            let said = sentences.get(j.sentence.checked_sub(1)?)?.clone();
            let kind = match j.kind.as_str() {
                "by" => {
                    let at = j.at?.parse::<Timestamp>().ok()?.as_millisecond();
                    (at > now && at - now <= AHEAD_MAX_MS).then_some(Kind::By(at))?
                }
                "every" => {
                    let period = span(j.every_minutes?, "minutes");
                    (EVERY_MIN_MS..=EVERY_MAX_MS)
                        .contains(&period)
                        .then_some(Kind::Every(period))?
                }
                "when" => Kind::When,
                _ => return None,
            };
            Some(Promise { kind, said })
        })
        .collect())
}

/// The rules' promises with the model's: every kind either found, the earlier time and the shorter
/// repeat when both found one. What only the rules found stays (a missed promise costs more).
pub(crate) fn merge(rules: Vec<Promise>, model: Vec<Promise>) -> Vec<Promise> {
    let mut out: Vec<Promise> = Vec::new();
    for p in rules.into_iter().chain(model) {
        let same = out
            .iter_mut()
            .find(|o| std::mem::discriminant(&o.kind) == std::mem::discriminant(&p.kind));
        match (same, p.kind) {
            (None, _) => out.push(p),
            (Some(o), Kind::By(at)) if matches!(o.kind, Kind::By(t) if at < t) => *o = p,
            (Some(o), Kind::Every(n)) if matches!(o.kind, Kind::Every(t) if n < t) => *o = p,
            (Some(_), _) => {}
        }
    }
    out
}

/// The sentences of `text` the model reads: each naming a time, a delay, a repeat or the end of
/// something, whatever its verb or tense; at most [`CANDIDATES_MAX`], each cut to [`SAID_MAX`].
pub(crate) fn candidates(text: &str) -> Vec<String> {
    let Some(pat) = patterns() else {
        return Vec::new();
    };
    sentences(&normal(text))
        .into_iter()
        .filter(|s| {
            pat.clock.is_match(s)
                || pat.ko_hour.captures_iter(s).any(|c| c.get(2).is_none())
                || pat
                    .en_hour
                    .captures_iter(s)
                    .any(|c| c.get(1).is_some() || c.get(4).is_some())
                || pat
                    .ko_after
                    .captures_iter(s)
                    .any(|c| c.get(1).is_some() || c.get(3).is_some())
                || pat.en_after.is_match(s)
                || period(pat, s).is_some()
                || ko_when(pat, s)
                || pat.en_when.is_match(s)
        })
        .take(CANDIDATES_MAX)
        .map(|s| crate::sys::secrets::mask(&one_line(s.trim(), SAID_MAX)).into_owned())
        .collect()
}

/// Records what the answer `text` to `message` in `room` of `relay`, stored for posting just now,
/// promises by the rules, at once; an answer ending the repeats in its room ends the kept one.
/// With a `judge`, the model's reading of the candidate sentences is added afterwards, in the task
/// returned, so the answer never waits for it; a model that fails leaves the rules' reading.
pub(crate) async fn note(
    store: &Store,
    relay: &str,
    room: &str,
    message: &str,
    text: &str,
    judge: Option<Judge>,
) -> Result<Option<tokio::task::JoinHandle<()>>, String> {
    let now = now_ms();
    if stops(text) {
        let id = format!("every:{relay}:{room}");
        store
            .coord(CoordWrite::Delete {
                kind: PROMISE.into(),
                id,
            })
            .await
            .map_err(|e| e.to_string())?;
    }
    let zone = TimeZone::system();
    let promises = read(text, now, &zone);
    let named = named_key(store, text).await?;
    let to = Kept {
        relay: relay.into(),
        room: room.into(),
        message: message.into(),
        kind: String::new(),
        said: String::new(),
        set_ms: now,
        due_ms: 0,
        period_ms: None,
        key: named,
        from_ms: now,
    };
    keep(store, &to, &promises, false).await?;
    let sentences = candidates(text);
    let Some(judge) = judge.filter(|_| !sentences.is_empty()) else {
        return Ok(None);
    };
    Ok(Some(tokio::spawn(refine(
        store.clone(),
        to,
        promises,
        sentences,
        judge,
        zone,
    ))))
}

/// Adds what the model reads in the candidate `sentences` of the answer `to` to the rules'
/// `promises`; a model that fails, or reads nothing more, leaves them as they are.
async fn refine(
    store: Store,
    to: Kept,
    promises: Vec<Promise>,
    sentences: Vec<String>,
    judge: Judge,
    zone: TimeZone,
) {
    match judge.read(&sentences, to.set_ms, &zone).await {
        Ok(model) => {
            let added: Vec<Promise> = merge(promises.clone(), model)
                .into_iter()
                .filter(|p| !promises.contains(p))
                .collect();
            if let Err(e) = keep(&store, &to, &added, true).await {
                log::warn("promise the model read not kept", &[("error", &e)]);
            }
        }
        Err(e) => log::warn(
            "promise model did not answer; the rules' reading stands",
            &[("message", &to.message), ("error", &e)],
        ),
    }
}

/// Writes `promises` of one answer as `to` says. `later`: written after the rules' own, so one kept
/// for a newer answer (set after `to`) is left as it is.
async fn keep(store: &Store, to: &Kept, promises: &[Promise], later: bool) -> Result<(), String> {
    for promise in promises {
        let mut kept = to.clone();
        kept.said = crate::sys::secrets::mask(&promise.said).into_owned();
        match promise.kind {
            Kind::By(at) => {
                kept.kind = "by".into();
                kept.due_ms = at;
                kept.key = None;
            }
            Kind::Every(period) => {
                kept.kind = "every".into();
                kept.period_ms = Some(period);
                kept.due_ms = to.set_ms + period;
            }
            Kind::When => kept.kind = "when".into(),
        }
        let id = kept.id();
        if later {
            let read = id.clone();
            let newer = store
                .read(move |r| r.coord(PROMISE, &read))
                .await
                .map_err(|e| e.to_string())?
                .and_then(|doc| serde_json::from_str::<Kept>(&doc.body).ok())
                .is_some_and(|k| {
                    k.set_ms > to.set_ms || (k.set_ms == to.set_ms && k.message != to.message)
                });
            if newer {
                continue;
            }
        }
        let doc = serde_json::to_string(&kept).map_err(|e| e.to_string())?;
        store
            .coord(CoordWrite::Put {
                kind: PROMISE.into(),
                id,
                doc,
                expect: None,
            })
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The open work session whose key `text` names, the longest when several do.
async fn named_key(store: &Store, text: &str) -> Result<Option<String>, String> {
    let keys = store
        .read(crate::store::Reads::open_lane_keys)
        .await
        .map_err(|e| e.to_string())?;
    Ok(keys
        .into_iter()
        .filter(|k| text.contains(k.as_str()))
        .max_by_key(String::len))
}

/// What a kept promise needs now.
enum Step {
    /// Nothing yet.
    Wait,
    /// Kept or over: removed.
    Done,
    /// Kept so far: written back as it is now.
    Moved,
    /// Not kept: Cataly is told why, then it is removed, or written back (a repeat).
    Owed(String),
}

/// Checks the kept promises and wakes Cataly for each that came due with nothing posted, until the
/// hub stops.
pub(crate) async fn run(
    store: Store,
    jobs: Jobs,
    mut stop: watch::Receiver<bool>,
) -> Result<(), String> {
    loop {
        if *stop.borrow() {
            return Ok(());
        }
        check(&store, &jobs, now_ms()).await;
        tokio::select! {
            () = tokio::time::sleep(CHECK) => {}
            _ = stop.changed() => return Ok(()),
        }
    }
}

/// One pass over the kept promises at `now`.
pub(crate) async fn check(store: &Store, jobs: &Jobs, now: i64) {
    let docs = match store.read(|r| r.coord_all(PROMISE)).await {
        Ok(docs) => docs,
        Err(e) => {
            log::warn("promises not read", &[("error", &e)]);
            return;
        }
    };
    for doc in docs {
        let Ok(mut kept) = serde_json::from_str::<Kept>(&doc.body) else {
            remove(store, &doc.id).await;
            continue;
        };
        let step = match step(store, &mut kept, now).await {
            Ok(step) => step,
            Err(e) => {
                log::warn(
                    "promise not checked",
                    &[("promise", &doc.id), ("error", &e)],
                );
                continue;
            }
        };
        match step {
            Step::Wait => {}
            Step::Done => remove(store, &doc.id).await,
            Step::Moved => save(store, &doc.id, &kept, doc.version).await,
            Step::Owed(why) => {
                let event = Emit::new(EventKind::PromiseDue, Severity::Attention, true, &doc.id)
                    .with("answers", kept.reference())
                    .with("set", when(kept.set_ms))
                    .with("said", one_line(&kept.said, 160))
                    .with("why", &why);
                if let Err(e) = jobs.hub_event(event).await {
                    log::warn(
                        "promise not told; tried again",
                        &[("promise", &doc.id), ("error", &e)],
                    );
                    continue;
                }
                if kept.kind == "every" {
                    kept.from_ms = now;
                    kept.due_ms = now + kept.period_ms.unwrap_or(EVERY_MIN_MS);
                    save(store, &doc.id, &kept, doc.version).await;
                } else {
                    remove(store, &doc.id).await;
                }
            }
        }
    }
}

/// The newest follow-up Cataly stored for `kept` after `message_since` (one to its owner message,
/// wherever it went) or `room_since` (any that goes into its room).
async fn posted(
    store: &Store,
    kept: &Kept,
    message_since: i64,
    room_since: i64,
) -> Result<Option<i64>, String> {
    let (relay, room, message) = (kept.relay.clone(), kept.room.clone(), kept.message.clone());
    store
        .read(move |r| r.posted_since(&relay, &room, &message, message_since, room_since))
        .await
        .map_err(|e| e.to_string())
}

async fn step(store: &Store, kept: &mut Kept, now: i64) -> Result<Step, String> {
    match kept.kind.as_str() {
        "by" => {
            if now < kept.due_ms + GRACE_MS {
                return Ok(Step::Wait);
            }
            let room_since = kept.set_ms.max(kept.due_ms - GRACE_MS);
            Ok(match posted(store, kept, kept.set_ms, room_since).await? {
                Some(_) => Step::Done,
                None => Step::Owed(format!(
                    "{} has passed and nothing was posted there since",
                    when(kept.due_ms)
                )),
            })
        }
        "every" => {
            let found = linked(store, kept).await?;
            if now >= kept.set_ms + WATCH_MS
                || lane_ended(store, kept.key.as_deref()).await?.is_some()
            {
                return Ok(Step::Done);
            }
            if now < kept.due_ms + GRACE_MS {
                return Ok(if found { Step::Moved } else { Step::Wait });
            }
            let period = kept.period_ms.unwrap_or(EVERY_MIN_MS);
            Ok(
                match posted(store, kept, kept.from_ms, kept.from_ms).await? {
                    Some(last) => {
                        kept.from_ms = last;
                        kept.due_ms = last + period;
                        Step::Moved
                    }
                    None => Step::Owed(format!(
                        "a follow-up every {} was promised, and nothing was posted there since {}",
                        span_text(period),
                        when(kept.from_ms)
                    )),
                },
            )
        }
        "when" => when_step(store, kept, now).await,
        _ => Ok(Step::Done),
    }
}

/// A promise to tell when work ends: the work session it names or its room's, and the first time
/// that session was submitted or ended after the promise.
async fn when_step(store: &Store, kept: &mut Kept, now: i64) -> Result<Step, String> {
    let moved = linked(store, kept).await?;
    let Some(key) = kept.key.clone() else {
        if now < kept.set_ms + UNKNOWN_WAIT_MS {
            return Ok(Step::Wait);
        }
        return Ok(match posted(store, kept, kept.set_ms, kept.set_ms).await? {
            Some(_) => Step::Done,
            None => Step::Owed(
                "no work session is linked to it, and nothing was posted there for an hour: check \
                 whether what it waits for happened"
                    .into(),
            ),
        });
    };
    let (k, since) = (key.clone(), kept.set_ms);
    let ended = store
        .read(move |r| r.work_end_after(&k, since))
        .await
        .map_err(|e| e.to_string())?;
    let ended = match ended {
        Some((at, kind)) if kind == EventKind::WorkSubmitted.name() => {
            Some((at, "was submitted for its proof"))
        }
        Some((at, _)) => Some((at, "ended")),
        None => lane_ended(store, Some(&key))
            .await?
            .map(|at| (at.max(kept.set_ms), "closed")),
    };
    let Some((at, how)) = ended else {
        if now >= kept.set_ms + WATCH_MS {
            return Ok(Step::Done);
        }
        return Ok(if moved { Step::Moved } else { Step::Wait });
    };
    if now < at + GRACE_MS {
        return Ok(if moved { Step::Moved } else { Step::Wait });
    }
    Ok(match posted(store, kept, at, at).await? {
        Some(_) => Step::Done,
        None => Step::Owed(format!(
            "work session {key} {how} at {}, and nothing was posted there since",
            when(at)
        )),
    })
}

/// Links `kept` to the work session of its room (one whose thread it is, or one opened from its owner
/// message) when it names none yet: `true` when it found one.
async fn linked(store: &Store, kept: &mut Kept) -> Result<bool, String> {
    if kept.key.is_some() {
        return Ok(false);
    }
    let (relay, room, message) = (kept.relay.clone(), kept.room.clone(), kept.message.clone());
    let since = kept.set_ms;
    kept.key = store
        .read(move |r| r.lane_for(&relay, &room, &message, since))
        .await
        .map_err(|e| e.to_string())?;
    Ok(kept.key.is_some())
}

/// When the work session `key` closed, if it did.
async fn lane_ended(store: &Store, key: Option<&str>) -> Result<Option<i64>, String> {
    let Some(key) = key.map(str::to_string) else {
        return Ok(None);
    };
    store
        .read(move |r| r.lane_closed(&key))
        .await
        .map_err(|e| e.to_string())
}

async fn remove(store: &Store, id: &str) {
    let gone = CoordWrite::Delete {
        kind: PROMISE.into(),
        id: id.into(),
    };
    if let Err(e) = store.coord(gone).await {
        log::warn("promise not removed", &[("promise", &id), ("error", &e)]);
    }
}

/// Writes `kept` back unless it changed meanwhile (a newer answer replaced it).
async fn save(store: &Store, id: &str, kept: &Kept, version: i64) {
    let Ok(doc) = serde_json::to_string(kept) else {
        return;
    };
    let put = CoordWrite::Put {
        kind: PROMISE.into(),
        id: id.into(),
        doc,
        expect: Some(version),
    };
    if let Err(e) = store.coord(put).await {
        log::warn("promise not kept", &[("promise", &id), ("error", &e)]);
    }
}

/// An instant in this machine's zone, to the minute.
fn when(ms: i64) -> String {
    Timestamp::from_millisecond(ms).map_or_else(
        |_| ms.to_string(),
        |t| {
            t.to_zoned(TimeZone::system())
                .strftime("%Y-%m-%d %H:%M %:z")
                .to_string()
        },
    )
}

fn span_text(ms: i64) -> String {
    let minutes = ms / 60_000;
    if minutes % 60 == 0 {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}

#[cfg(test)]
#[path = "promise_tests.rs"]
mod tests;
