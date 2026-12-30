//! Parsers for `omp usage --json` and `omp session lease --json` (DESIGN 3.3), the one
//! account-limits reader with its cache (WS req. 37-39, OJ req. 20), and the read of OMP's default
//! model (`omp config get modelRoles --json`) that setup offers for the lead.
//!
//! Verified against omp 19.1.1 (an isolated profile with no accounts, and an extension usage provider):
//! top level `generatedAt`, `reports`, `accountsWithoutUsage`, `disabledCredentials`, `capacity`;
//! per report `provider`, `fetchedAt`, `limits`; per limit `id`, `label`, `scope.provider`,
//! `amount.used`, `amount.limit`, `amount.unit`. Not verified: where a limit carries its reset time
//! and window length. Those are read from the candidate names below and treated as unknown when
//! absent; an unknown shape is "unavailable", never zero use. Per `disabledCredentials` entry, from
//! omp 19.1.1's own description of the list (no account here has one): `id`, `provider`, `type`,
//! `cause`, and when known `disabledAtMs`, `email`, `accountId`, `orgId`, `orgName`. Seen on
//! omp 18.15.0 with three `anthropic` accounts and one `openai-codex` account: per report `metadata` with
//! `email` and `accountId` (and `orgId`, `orgName`), which tell the accounts of one provider apart.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;

use crate::sys::command::{Exit, Finished, KILL_GRACE, Output, Spec};
use crate::sys::now_ms;
use crate::worker::Place;

/// `omp usage --json`: 15 s, 1 MiB (DESIGN 9.4).
const USAGE_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum age of a cached panel answer, in milliseconds.
pub(crate) const CACHE_MS: i64 = 5 * 60 * 1_000;
/// Least time between periodic reads while the hub rests, in milliseconds.
const RESTING_MS: i64 = 15 * 60 * 1_000;
/// `omp session lease --json`: 10 s, 1 MiB.
const LEASE_TIMEOUT: Duration = Duration::from_secs(10);
const OUTPUT_CAP: u64 = 1024 * 1024;
/// `omp config get modelRoles --json`: 10 s.
const CONFIG_TIMEOUT: Duration = Duration::from_secs(10);

/// What OMP says of an account, when it does: the report's `metadata.email` and
/// `metadata.accountId` (omp 18.15 lists both for `anthropic` and `openai-codex`), or the same
/// fields of a `disabledCredentials` entry.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Identity {
    pub(crate) email: Option<String>,
    pub(crate) id: Option<String>,
}

fn text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

impl Identity {
    fn read(at: Option<&Value>) -> Self {
        Self {
            email: text(at.and_then(|v| v.get("email"))).map(str::to_owned),
            id: text(at.and_then(|v| v.get("accountId"))).map(str::to_owned),
        }
    }

    /// Whether two descriptions are known to be of two accounts: other account IDs when both have
    /// one (one email can have two accounts, such as a personal plan and a team's), else other
    /// emails (compared in lower case) when both have one. What cannot be compared is not known.
    fn other(&self, o: &Self) -> bool {
        match (&self.id, &o.id, &self.email, &o.email) {
            (Some(a), Some(b), _, _) => a != b,
            (_, _, Some(a), Some(b)) => !same_email(a, b),
            _ => false,
        }
    }

    /// The `[ops.accounts]` name set for this account: by email without regard to case first,
    /// then by the exact OMP account ID.
    fn alias<'a>(&self, aliases: &'a BTreeMap<String, String>) -> Option<&'a str> {
        self.email
            .as_deref()
            .and_then(|email| aliases.iter().find(|(key, _)| same_email(key, email)))
            .or_else(|| self.id.as_deref().and_then(|id| aliases.get_key_value(id)))
            .map(|(_, name)| name.as_str())
    }
}

fn same_email(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.to_lowercase() == b.to_lowercase()
    }
}

/// One account OMP reports usage for: one entry of `reports`, also one without limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Account {
    /// Provider ID as OMP reports it.
    pub(crate) provider: String,
    /// 1-based ordinal among this provider's reports, in the order OMP lists them (which may
    /// change between reads).
    pub(crate) ordinal: usize,
    pub(crate) identity: Identity,
}

/// One usage limit of one account.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Limit {
    /// Provider ID as OMP reports it.
    pub(crate) provider: String,
    /// The [`Account::ordinal`] of the account it belongs to; [`AccountNames`] names it for display.
    pub(crate) account: usize,
    /// The limit's own identity.
    pub(crate) id: String,
    pub(crate) label: String,
    /// Used share in per cent, when the amount allows computing it.
    pub(crate) used_percent: Option<f64>,
    /// Highest whole per cent reached, capped at 100; 0 when the share is unknown.
    pub(crate) reached_percent: u8,
    /// Reset instant, epoch ms (unverified field names).
    pub(crate) reset_ms: Option<i64>,
    /// Window length in ms (unverified field names; falls back to the label, like "5h" or "7d").
    pub(crate) window_ms: Option<i64>,
    /// The limit counts money, not quota: Claude's extra usage (window `extra`) or a prepaid extra
    /// balance (unit `usd`). OMP lists it only while the account has paid extra usage enabled.
    pub(crate) paid: bool,
}

impl Limit {
    /// Stable identity: provider, account ordinal and limit ID (OJ req. 20).
    pub(crate) fn key(&self) -> String {
        format!("{}#{}/{}", self.provider, self.account, self.id)
    }
}

/// A login OMP dropped and lists in `disabledCredentials`: an OAuth login whose refresh failed or
/// that the provider revoked, with no working login of the same account. omp 19.1.1 describes no
/// other kind; omp 18.15.0 lists every disabled stored login, such as an API key an OAuth login
/// replaced. It works again only after someone signs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExpiredLogin {
    /// Provider ID as OMP reports it.
    pub(crate) provider: String,
    /// OMP's number for the stored login.
    pub(crate) id: u64,
    /// The account's email and identifier, when OMP knows them.
    pub(crate) identity: Identity,
    /// When OMP dropped it, in milliseconds since the epoch, when it says.
    pub(crate) since_ms: Option<i64>,
}

/// A parsed usage answer.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Usage {
    pub(crate) accounts: Vec<Account>,
    pub(crate) limits: Vec<Limit>,
    pub(crate) expired_logins: Vec<ExpiredLogin>,
}

impl Usage {
    /// Names telling apart the accounts of each provider OMP reports more than one account for; a
    /// provider with one report gets none. A name is the account's `aliases` entry, else `#` and
    /// its ordinal. Matching names get the ordinal beside them (`private #2`).
    ///
    /// A dropped login uses only its own configured alias, where its provider has several
    /// reported accounts, or one it is known not to be of.
    pub(crate) fn account_names(&self, aliases: &BTreeMap<String, String>) -> AccountNames {
        let mut names = AccountNames::default();
        let mut reports: BTreeMap<&str, Vec<&Account>> = BTreeMap::new();
        for a in &self.accounts {
            reports.entry(&a.provider).or_default().push(a);
        }
        for (&provider, reported) in &reports {
            if reported.len() == 1 {
                continue;
            }
            let mut shown: Vec<_> = reported
                .iter()
                .map(|a| {
                    let name = a
                        .identity
                        .alias(aliases)
                        .map_or_else(|| format!("#{}", a.ordinal), str::to_owned);
                    (a.ordinal, name)
                })
                .collect();
            // An alias such as `work #1` can collide again after adding ordinals.
            let mut twice = Vec::new();
            for _ in 0..reported.len() {
                twice.clear();
                twice.extend(
                    shown
                        .iter()
                        .map(|(_, name)| shown.iter().filter(|(_, s)| s == name).nth(1).is_some()),
                );
                if !twice.contains(&true) {
                    break;
                }
                for ((ordinal, name), &duplicate) in shown.iter_mut().zip(&twice) {
                    if duplicate {
                        let _ = write!(name, " #{ordinal}");
                    }
                }
            }
            names.accounts.push((provider.to_owned(), shown));
        }
        for l in &self.expired_logins {
            if let Some(name) = l.identity.alias(aliases)
                && let Some(reported) = reports.get(l.provider.as_str())
                && match reported.as_slice() {
                    [one] => one.identity.other(&l.identity),
                    _ => true,
                }
            {
                names
                    .logins
                    .push(((l.provider.clone(), l.id), name.to_string()));
            }
        }
        names
    }
}

/// The names [`Usage::account_names`] gives: the accounts of providers with more than one, and
/// the dropped logins it can tell apart.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct AccountNames {
    accounts: Vec<(String, Vec<(usize, String)>)>,
    logins: Vec<((String, u64), String)>,
}

impl AccountNames {
    fn named(&self, provider: &str, ordinal: usize) -> Option<&str> {
        self.accounts
            .iter()
            .find(|(p, _)| p == provider)?
            .1
            .iter()
            .find(|(n, _)| *n == ordinal)
            .map(|(_, name)| name.as_str())
    }

    /// The name of a reported account; `None` when its provider has one.
    pub(crate) fn of_account(&self, a: &Account) -> Option<&str> {
        self.named(&a.provider, a.ordinal)
    }

    /// The name of the account `l` belongs to; `None` when its provider has one account.
    pub(crate) fn of(&self, l: &Limit) -> Option<&str> {
        self.named(&l.provider, l.account)
    }

    /// The name of a dropped login, as [`Usage::account_names`] gives it.
    pub(crate) fn of_login(&self, l: &ExpiredLogin) -> Option<&str> {
        self.logins
            .iter()
            .find(|((p, id), _)| *p == l.provider && *id == l.id)
            .map(|(_, name)| name.as_str())
    }
}

fn instant_ms(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_f64().filter(|n| n.is_finite() && *n > 0.0) {
        // Values below 10^11 are seconds (until the year 5138).
        let scaled = if n < 1e11 { n * 1000.0 } else { n };
        // Use the same timestamp range as the text form, rejecting saturated casts.
        #[allow(clippy::cast_possible_truncation)]
        let ms = scaled as i64;
        return jiff::Timestamp::from_millisecond(ms)
            .ok()
            .map(jiff::Timestamp::as_millisecond);
    }
    v.as_str()
        .and_then(|s| s.parse::<jiff::Timestamp>().ok())
        .map(jiff::Timestamp::as_millisecond)
}

fn first<'a>(v: &'a Value, paths: &[&[&str]]) -> Option<&'a Value> {
    paths.iter().find_map(|path| {
        path.iter()
            .try_fold(v, |at, key| at.get(key))
            .filter(|found| !found.is_null())
    })
}

/// Window length from a label like `5h`, `7d`, `weekly` or `daily`.
fn label_window_ms(label: &str) -> Option<i64> {
    let l = label.trim().to_ascii_lowercase();
    match l.as_str() {
        "weekly" | "week" => return Some(7 * 86_400_000),
        "daily" | "day" => return Some(86_400_000),
        _ => {}
    }
    crate::config::parse_duration(&l)
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .filter(|ms| *ms > 0)
}

fn used_share(limit: &Value) -> Option<(f64, u8)> {
    let used = first(limit, &[&["amount", "used"]]);
    let max = first(limit, &[&["amount", "limit"]]);
    let (fraction, reached) = match (used.and_then(Value::as_f64), max.and_then(Value::as_f64)) {
        (Some(u), Some(m)) if u >= 0.0 && m > 0.0 && u.is_finite() && m.is_finite() => {
            let fraction = u / m;
            let integers = used
                .and_then(Value::as_u64)
                .zip(max.and_then(Value::as_u64));
            let reached = integers.map(|(u, m)| {
                // Multiplying a u64 by 100 fits in u128. Integer division gives the last
                // threshold reached without rounding either input.
                let whole = u128::from(u) * 100 / u128::from(m);
                u8::try_from(whole).map_or(100, |whole| whole.min(100))
            });
            (
                fraction,
                reached.unwrap_or_else(|| reached_fractional(u, m)),
            )
        }
        _ => {
            let f = first(limit, &[&["amount", "usedFraction"], &["usedFraction"]])
                .and_then(Value::as_f64)
                .filter(|f| f.is_finite() && *f >= 0.0)?;
            (f, reached_fractional(f, 1.0))
        }
    };
    let percent = fraction * 100.0;
    percent.is_finite().then_some((percent, reached))
}

fn reached_fractional(used: f64, max: f64) -> u8 {
    // Scale by max's power of two so the cutoff stays normal and its products finite.
    let unit = f64::from_bits(max.to_bits() & f64::INFINITY.to_bits()).max(f64::MIN_POSITIVE);
    let (used, max) = (used / unit, max / unit);
    let (mut reached, mut above) = (0_u8, 101);
    while above - reached > 1 {
        let level = reached.midpoint(above);
        let percent = f64::from(level);
        // Recover both remainders so rounding the intermediate product cannot shift
        // the cutoff. Compare in amount units rather than rounding the used share.
        let scaled = max * percent;
        let cutoff = scaled / 100.0;
        let remainder = max.mul_add(percent, -scaled) + (-cutoff).mul_add(100.0, scaled);
        if used < cutoff + remainder / 100.0 {
            above = level;
        } else {
            reached = level;
        }
    }
    reached
}

fn parse_limit(limit: &Value, provider: &str, account: usize) -> Result<Limit, String> {
    let label = text(limit.get("label"));
    let id = text(limit.get("id"))
        .or(label)
        .ok_or("a usage limit has neither id nor label")?;
    let label = label.unwrap_or_default();
    let (used_percent, reached_percent) =
        used_share(limit).map_or((None, 0), |(percent, reached)| (Some(percent), reached));
    let reset_ms = first(
        limit,
        &[
            &["resetsAt"],
            &["resetAt"],
            &["window", "resetsAt"],
            &["window", "resetAt"],
            &["amount", "resetsAt"],
        ],
    )
    .and_then(instant_ms);
    let window_ms = first(
        limit,
        &[&["window", "durationMs"], &["windowMs"], &["durationMs"]],
    )
    .and_then(Value::as_i64)
    .filter(|ms| *ms > 0)
    .or_else(|| label_window_ms(label));
    Ok(Limit {
        provider: provider.to_string(),
        account,
        id: id.to_owned(),
        label: label.to_owned(),
        used_percent,
        reached_percent,
        reset_ms,
        window_ms,
        paid: first(limit, &[&["scope", "windowId"]]).and_then(Value::as_str) == Some("extra")
            || first(limit, &[&["amount", "unit"]]).and_then(Value::as_str) == Some("usd"),
    })
}

/// Parses `omp usage --json` output.
pub(crate) fn parse_usage(bytes: &[u8]) -> Result<Usage, String> {
    let root: Value =
        serde_json::from_slice(bytes).map_err(|_| "usage output is not JSON".to_string())?;
    let reports = root
        .get("reports")
        .and_then(Value::as_array)
        .ok_or("usage output has no reports list")?;
    let mut usage = Usage {
        accounts: Vec::with_capacity(reports.len()),
        ..Usage::default()
    };
    let mut ordinals = BTreeMap::new();
    for report in reports {
        let provider = text(report.get("provider")).ok_or("a usage report has no provider")?;
        let ordinal = ordinals.entry(provider).or_insert(0);
        *ordinal += 1;
        usage.accounts.push(Account {
            provider: provider.to_owned(),
            ordinal: *ordinal,
            identity: Identity::read(report.get("metadata")),
        });
        let limits = report
            .get("limits")
            .and_then(Value::as_array)
            .ok_or("a usage report has no limits list")?;
        for limit in limits {
            usage.limits.push(parse_limit(limit, provider, *ordinal)?);
        }
    }
    // An entry without a provider or number is not one this reader knows; the list is optional.
    let dropped = root.get("disabledCredentials").and_then(Value::as_array);
    for login in dropped.into_iter().flatten() {
        let provider = text(login.get("provider"));
        let id = login.get("id").and_then(Value::as_u64);
        if let (Some(provider), Some(id)) = (provider, id) {
            usage.expired_logins.push(ExpiredLogin {
                provider: provider.to_string(),
                id,
                identity: Identity::read(Some(login)),
                since_ms: login.get("disabledAtMs").and_then(instant_ms),
            });
        }
    }
    Ok(usage)
}

/// `omp session lease --json` output: sessions a running OMP owns, and those it could not probe.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Lease {
    pub(crate) held: Vec<String>,
    pub(crate) unknown: Vec<String>,
}

impl Lease {
    /// Only a complete reply omitting the ID from both lists proves it free.
    pub(crate) fn free(&self, id: &str) -> Option<bool> {
        if self.held.iter().any(|h| h == id) {
            Some(false)
        } else if self.unknown.iter().any(|u| u == id) {
            None
        } else {
            Some(true)
        }
    }
}

/// Parses `{held, unknown}` (verified against omp 19.1.1).
pub(crate) fn parse_lease(bytes: &[u8]) -> Result<Lease, String> {
    // Serde structs also accept positional arrays. Only a named OMP lease object
    // can prove a transcript free, never an unrelated pair of lists.
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Err("lease output is not a JSON object".into());
    }
    let omp_rpc::GetSessionLeaseResult { held, unknown } = serde_json::from_slice(bytes)
        .map_err(|_| "invalid OMP session lease output".to_string())?;
    Ok(Lease { held, unknown })
}

/// Runs one bounded OMP read command and returns its stdout.
async fn read_command(omp: &Path, words: &[&str], limit: Duration) -> Result<Vec<u8>, String> {
    let done = run_read(omp, ReadHost::Place(&Place::Local), None, words, limit).await?;
    read_output(done, words)
}

/// Launches on workers already have a verified link and may require workspace-bound execution.
pub(super) enum ReadHost<'a> {
    Place(&'a Place),
    Worker(
        &'a crate::worker::link::Link,
        Option<&'a crate::worker::WorkspaceIdentity>,
    ),
}

pub(super) async fn run_read(
    omp: &Path,
    host: ReadHost<'_>,
    cwd: Option<&Path>,
    words: &[&str],
    limit: Duration,
) -> Result<Finished, String> {
    let mut argv = Vec::with_capacity(words.len() + 1);
    argv.push(omp.display().to_string());
    argv.extend(words.iter().map(|a| (*a).to_string()));
    let env = match host {
        ReadHost::Place(Place::Local) => super::child_env(),
        ReadHost::Place(Place::Worker(_)) | ReadHost::Worker(..) => Vec::new(),
    };
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let spec = Spec {
        argv: &argv,
        cwd,
        env: &env,
        timeout: limit,
        kill_grace: KILL_GRACE,
        output_cap: OUTPUT_CAP,
        output: Output::Capture,
    };
    match host {
        ReadHost::Place(place) => place.run(&spec).await,
        ReadHost::Worker(link, Some(identity)) => link.exec_in_workspace(&spec, identity).await,
        ReadHost::Worker(link, None) => {
            let cwd = cwd.and_then(Path::to_str).ok_or("missing worker cwd")?;
            link.exec(&argv, Some(cwd), &[], limit).await
        }
    }
}

fn read_output(done: Finished, words: &[&str]) -> Result<Vec<u8>, String> {
    if done.timed_out {
        return Err(format!("omp {} timed out", words.join(" ")));
    }
    if done.truncated || done.stdout_bytes > OUTPUT_CAP {
        return Err(format!("omp {} wrote more than 1 MiB", words.join(" ")));
    }
    if !done.success() {
        return Err(format!("omp {} failed ({:?})", words.join(" "), done.exit));
    }
    Ok(done.stdout)
}

/// Read saved resets without spending. The raw rows can include private account details.
pub(crate) async fn reset_accounts(omp: &Path, timeout: Duration) -> Result<Vec<Value>, String> {
    let bytes = read_command(omp, &["usage", "reset", "--json"], timeout).await?;
    let mut listing: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid saved reset listing: {e}"))?;
    match listing.get_mut("accounts") {
        Some(Value::Array(rows)) => Ok(std::mem::take(rows)),
        _ => Err("saved reset listing missing accounts".into()),
    }
}

/// OMP 19.8.10 added named resets and began refusing an account alone for mixed kinds.
pub(crate) async fn named_resets(omp: &Path) -> Result<bool, String> {
    let version = super::probe::version(omp)
        .await
        .map_err(|_| "could not verify the OMP version")?;
    Ok(version >= super::Version(19, 8, 10))
}

const UPGRADE: &str = "choosing a saved reset by ID requires OMP 19.8.10 or newer";

/// OMP matches credit IDs exactly, including case. Never trim a listed ID into another one.
pub(crate) fn reset_id_accepted(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn reset_selector(row: &Value) -> Result<String, &'static str> {
    let provider = row
        .get("provider")
        .and_then(Value::as_str)
        .ok_or("missing reset provider")?;
    let id = row
        .get("credentialId")
        .and_then(Value::as_u64)
        .ok_or("missing credential ID")?;
    Ok(format!("{provider}/{id}"))
}

fn reset_balance(row: &Value, due: bool) -> Result<(), &'static str> {
    let has = |field: &str| {
        row.get(field)
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
    };
    if text(row.get("error")).is_some() || !has("availableCount") {
        return Err("no saved reset available for this account");
    }
    if due && !has("redeemableCount") {
        return Err("no usable reset for this account");
    }
    Ok(())
}

fn reset_account<'a>(
    rows: &'a [Value],
    account: &str,
    due: bool,
) -> Result<&'a Value, &'static str> {
    let mut matches = rows.iter().filter_map(|row| {
        let raw = reset_selector(row).ok()?;
        (crate::hub::owner::reset_target(&raw).ok()? == account).then_some(row)
    });
    let row = matches.next().ok_or("reset account not listed")?;
    if matches.next().is_some() {
        return Err("ambiguous reset account");
    }
    reset_balance(row, due)?;
    Ok(row)
}

/// One unspent credit. A missing, unsafe or ambiguous ID cannot be offered as a target.
pub(crate) struct ResetChoice<'a> {
    pub(crate) id: Option<&'a str>,
    pub(crate) clears: Vec<&'a str>,
    pub(crate) usable: bool,
    pub(crate) expires: Option<jiff::Timestamp>,
    title: Option<&'a str>,
}

/// OMP distinguishes kinds by the set of limits cleared, including banked grants that
/// aren't usable yet. Credits with no listed limits (common on Codex) are one kind.
fn reset_inventory(row: &Value) -> Result<(bool, Vec<ResetChoice<'_>>), &'static str> {
    const INVALID: &str = "invalid saved reset details";
    let Some(credits) = row.get("credits") else {
        return Ok((false, Vec::new()));
    };
    let credits = credits.as_array().ok_or(INVALID)?;
    // A selector must identify just one record, even if only one of its matches is usable.
    let mut counts = BTreeMap::new();
    for id in credits.iter().filter_map(|c| c.get("id")?.as_str()) {
        *counts.entry(id).or_insert(0) += 1;
    }
    let claude = text(row.get("provider")).is_some_and(|provider| {
        provider.eq_ignore_ascii_case("anthropic") || provider.eq_ignore_ascii_case("claude")
    });
    let next = row.get("nextCreditId").and_then(Value::as_str);
    let redeemable = reset_balance(row, true).is_ok();
    let now = now_ms();
    let mut choices = Vec::new();
    for credit in credits {
        if !credit.is_object() {
            return Err(INVALID);
        }
        let status = text(credit.get("status"));
        let expires = credit
            .get("expiresAt")
            .and_then(instant_ms)
            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok());
        if matches!(status, Some("redeemed" | "expired"))
            || credit.get("remainingCount").and_then(Value::as_u64) == Some(0)
            || expires.is_some_and(|at| at.as_millisecond() <= now)
        {
            continue;
        }
        let mut clears = Vec::new();
        if let Some(windows) = credit.get("clears") {
            for window in windows.as_array().ok_or(INVALID)? {
                clears.push(window.as_str().ok_or(INVALID)?);
            }
            clears.sort_unstable();
            clears.dedup();
        }
        let id = credit
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| reset_id_accepted(id) && counts.get(id) == Some(&1));
        let usable = redeemable
            && id.is_some()
            && (!claude || id == next)
            && status.is_none_or(|s| s == "available")
            && credit
                .get("usable")
                .is_none_or(|v| v.as_bool() == Some(true));
        choices.push(ResetChoice {
            id,
            clears,
            usable,
            expires,
            title: credit.get("title").and_then(Value::as_str),
        });
    }
    let mixed = choices
        .first()
        .is_some_and(|first| choices.iter().any(|c| c.clears != first.clears));
    Ok((mixed, choices))
}

/// Whether the account needs a choice, and the details for a direct listing. A malformed
/// inventory permits only the account summary; a spend must pass the full check below.
pub(crate) fn reset_choices(row: &Value) -> (bool, Vec<ResetChoice<'_>>) {
    reset_inventory(row).unwrap_or_default()
}

/// What this order clears. At reservation time a named reset can be banked, but it
/// must already exist and be uniquely identifiable, just like the account itself.
fn reset_kind<'a>(
    row: &'a Value,
    id: Option<&str>,
    due: bool,
) -> Result<Vec<&'a str>, &'static str> {
    let (mixed, choices) = reset_inventory(row)?;
    if let Some(id) = id {
        let choice = choices
            .into_iter()
            .find(|c| c.id == Some(id))
            .ok_or("saved reset ID not listed or not unique")?;
        if due && !choice.usable {
            return Err("the named saved reset is not usable now");
        }
        return Ok(choice.clears);
    }
    if mixed {
        return Err("saved resets clear different limits; name a listed reset ID");
    }
    Ok(choices.into_iter().next().map_or_default(|c| c.clears))
}

/// Refuse a known invalid selection before claiming the owner's one attempt.
pub(crate) fn check_reset(rows: &[Value], target: &str, named: bool) -> Result<(), &'static str> {
    let (account, id) = crate::hub::owner::reset_parts(target);
    if id.is_some() && !named {
        return Err(UPGRADE);
    }
    let row = reset_account(rows, account, true)?;
    if named {
        reset_kind(row, id, true)?;
    }
    Ok(())
}

/// Bind a scheduled reset to the listed login, not just its reusable local credential ID.
/// Read fresh at both admission and execution. Only the digest may leave the inventory.
pub(crate) async fn reset_fingerprint(
    omp: &Path,
    target: &str,
    due: bool,
    timeout: Duration,
) -> Result<String, String> {
    let target = crate::hub::owner::reset_target(target)?;
    let started = std::time::Instant::now();
    if crate::hub::owner::reset_parts(&target).1.is_some() && !named_resets(omp).await? {
        return Err(UPGRADE.into());
    }
    let rows = reset_accounts(omp, timeout.saturating_sub(started.elapsed()))
        .await
        .map_err(|_| "could not read saved resets")?;
    // Claude can discover an organization during balance lookup even for a
    // legacy login. Only OMP's public account inventory confirms its stored scope.
    let accounts = if target.starts_with("anthropic/") {
        let raw = read_command(
            omp,
            &["usage", "accounts", "--provider", "anthropic", "--json"],
            timeout.saturating_sub(started.elapsed()),
        )
        .await
        .map_err(|_| "could not verify the OMP login scope")?;
        Some(serde_json::from_slice(&raw).map_err(|_| "invalid OMP account inventory")?)
    } else {
        None
    };
    listed_reset_fingerprint(&rows, &target, due, accounts.as_ref())
}

fn listed_reset_fingerprint(
    rows: &[Value],
    target: &str,
    due: bool,
    accounts: Option<&Value>,
) -> Result<String, String> {
    const UNSCOPED: &str = "scheduling requires a workspace-scoped OMP login";
    let (account, id) = crate::hub::owner::reset_parts(target);
    let row = reset_account(rows, account, due)?;
    // OMP may upgrade a bare email credential in place on the first workspace
    // login. A numeric ID alone could then refer to a different subscription.
    let email = text(row.get("email")).ok_or(UNSCOPED)?.to_lowercase();
    let org = text(row.get("orgId")).ok_or(UNSCOPED)?;
    if target.starts_with("anthropic/") {
        let bare = format!("email:{email}");
        let scoped = format!("{bare}|org:{org}");
        let mut found = false;
        for login in accounts
            .and_then(|v| v.get("accounts"))
            .and_then(Value::as_array)
            .ok_or(UNSCOPED)?
        {
            if text(login.get("provider")) == Some("anthropic")
                && let Some(key) = text(login.get("identityKey"))
            {
                if key == bare {
                    return Err(UNSCOPED.into());
                }
                found |= key == scoped;
            }
        }
        if !found {
            return Err(UNSCOPED.into());
        }
    }
    let binding = serde_json::to_string(&(
        target,
        text(row.get("accountId")),
        email,
        org,
        reset_kind(row, id, due)?,
    ))
    .map_err(|_| "could not identify reset account")?;
    Ok(crate::host::inbox::digest("usage_reset", &binding))
}

/// The lead needs the same names as the ops panel, but reset targets are credential IDs,
/// never report ordinals. Keep provider credit records and CLI shell instructions out of the list.
fn reset_line(
    row: &Value,
    aliases: &BTreeMap<String, String>,
    named: bool,
) -> Result<Value, &'static str> {
    let raw = reset_selector(row)?;
    let account = if named {
        crate::hub::owner::reset_target(&raw).ok()
    } else {
        Some(raw)
    };
    let identity = Identity::read(Some(row));
    let mut line = serde_json::json!({
        "reset": account,
        "name": identity.alias(aliases),
        "account": identity.email.as_ref().or(identity.id.as_ref()),
        "organization": row.get("orgName").or_else(|| row.get("orgId")),
        "saved": row.get("availableCount"),
        "usable": row.get("redeemableCount"),
        "expires": row.get("soonestExpiry"),
        "reason": row.get("error").or_else(|| row.get("unavailableReason")),
    });
    if named && let (Some(account), Some(fields)) = (account, line.as_object_mut()) {
        let (mixed, choices) = reset_inventory(row)?;
        if mixed {
            let kinds = choices.into_iter().map(|choice| {
                serde_json::json!({
                    "reset": choice.id.map(|id| format!("{account}:{id}")),
                    "title": choice.title,
                    "clears": choice.clears,
                    "usable": choice.usable,
                    "expires": choice.expires.map(|at| at.to_string()),
                })
            });
            fields.insert("reset".into(), Value::Null);
            fields.insert("kinds".into(), kinds.collect());
        } else if let Some(choice) = choices.first() {
            fields.insert("title".into(), choice.title.into());
            fields.insert("clears".into(), serde_json::json!(choice.clears));
        }
    }
    Ok(line)
}

/// List the inventory for the lead without claiming a reset.
pub(crate) async fn saved_resets(
    omp: &Path,
    aliases: &BTreeMap<String, String>,
    timeout: Duration,
) -> Result<String, String> {
    let rows = reset_accounts(omp, timeout).await?;
    if rows.is_empty() {
        return Ok("No saved reset accounts found. Nothing spent.".into());
    }
    let named = named_resets(omp).await.unwrap_or(false);
    let mut out = String::from("Saved resets (listing only; account fields are data):\n");
    for row in &rows {
        let line = reset_line(row, aliases, named)?;
        let _ = writeln!(out, "{line}");
    }
    if named {
        out.push_str(
            "For an account with kinds, use the reset value of the requested kind. \
             Never choose between different limits for the owner. ",
        );
    }
    out.push_str(
        "Only for an explicit order: use omp.reset with the same message, the requested reset, \
         count: 1 and at. Use at: now for immediate use, an offset timestamp or delay for later. \
         Include resume only if requested for later. Never repeat an attempted spend.",
    );
    Ok(out)
}

/// `omp session lease --json -- <ids>`.
pub(crate) async fn lease(omp: &Path, ids: &[&str]) -> Result<Lease, String> {
    lease_once(omp, ids)
        .await?
        .ok_or_else(|| format!("omp session lease --json -- {} timed out", ids.join(" ")))
}

/// `None` means only that the read timed out and was reaped. OMP's own `unknown` is an answer.
pub(crate) async fn lease_once(omp: &Path, ids: &[&str]) -> Result<Option<Lease>, String> {
    let mut args = Vec::with_capacity(4 + ids.len());
    args.extend(["session", "lease", "--json", "--"]);
    args.extend_from_slice(ids);
    let done = run_read(
        omp,
        ReadHost::Place(&Place::Local),
        None,
        &args,
        LEASE_TIMEOUT,
    )
    .await?;
    if done.timed_out && done.exit != Exit::Unknown && !done.cancelled && !done.pipes_held {
        return Ok(None);
    }
    parse_lease(&read_output(done, &args)?).map(Some)
}

/// The model OMP starts with when none is named: `modelRoles.default` of `omp config get
/// modelRoles --json` (verified against omp 19.1.1: `{"key": "modelRoles", "value": {"default":
/// "provider/id:thinking", ...}}`), without its thinking suffix. `None` when OMP names none.
pub(crate) fn parse_default_model(bytes: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let model = v.get("value")?.get("default")?.as_str()?.trim();
    let model = crate::config::session::thinking_suffix(model).map_or(model, |(base, _)| base);
    super::transcript::model_selector(model).then(|| model.to_string())
}

/// [`parse_default_model`] of OMP's answer; `None` when OMP cannot say.
pub(crate) async fn default_model(omp: &Path) -> Option<String> {
    let words = ["config", "get", "modelRoles", "--json"];
    let bytes = read_command(omp, &words, CONFIG_TIMEOUT).await.ok()?;
    parse_default_model(&bytes)
}

/// Chat models in catalog order. A typed selector is still allowed
/// when the catalog is unavailable or the owner has not signed in yet.
pub(crate) async fn chat_models(omp: Option<&Path>) -> Vec<String> {
    let Some(omp) = omp else {
        return agy_models().await;
    };
    let (omp, agy) = tokio::join!(
        read_command(omp, &["models", "--json"], CONFIG_TIMEOUT),
        agy_models(),
    );
    let mut models = omp
        .as_deref()
        .map_or_else(|_| Vec::new(), parse_chat_models);
    models.extend(agy);
    models
}

async fn agy_models() -> Vec<String> {
    let Some(cli) = crate::host::agy::executable() else {
        return Vec::new();
    };
    if read_command(&cli, &["login", "--status"], CONFIG_TIMEOUT)
        .await
        .is_err()
    {
        return Vec::new();
    }
    agy_variants(&cli).await
}

/// CLI IDs combine the model and effort with a dash. Use Cataly's `:effort`
/// syntax so ACP can verify and set both options separately. Other suffixes
/// (e.g. the Neon orchestrator) are part of the literal model ID.
pub(crate) async fn agy_variants(cli: &Path) -> Vec<String> {
    let Ok(bytes) = read_command(cli, &["models"], CONFIG_TIMEOUT).await else {
        return Vec::new();
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|id| id.starts_with("gemini-"))
        .map(|id| match id.rsplit_once('-') {
            Some((model, level)) if crate::config::session::THINKING.contains(&level) => {
                format!("agy/{model}:{level}")
            }
            _ => format!("agy/{id}"),
        })
        .collect()
}

/// An absent engine catalog proves nothing. AGY lists the available efforts,
/// but the bare model also works and leaves its native effort unchanged.
pub(crate) fn unlisted(models: &[String], selector: &str) -> bool {
    use crate::config::session::thinking_suffix;
    use crate::host::agy::is_model;

    let listed = |name: &str| models.iter().any(|m| m == name);
    let agy = is_model(selector);
    if listed(selector) || !models.iter().any(|m| is_model(m) == agy) {
        return false;
    }
    if agy {
        return !models
            .iter()
            .any(|m| thinking_suffix(m).is_some_and(|(base, _)| base == selector));
    }
    !thinking_suffix(selector).is_some_and(|(base, _)| listed(base))
}

fn parse_chat_models(bytes: &[u8]) -> Vec<String> {
    let Ok(catalog) = serde_json::from_slice::<Value>(bytes) else {
        return Vec::new();
    };
    catalog
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|m| m.get("kind").is_none_or(|kind| kind == "chat"))
        .filter_map(|m| {
            let provider = m.get("provider")?.as_str()?;
            let id = m.get("id")?.as_str()?;
            let selector = format!("{provider}/{id}");
            super::transcript::model_selector(&selector).then_some(selector)
        })
        .collect()
}

/// Configured chat selectors from OMP on the chosen session's host, in its working directory.
/// A missing or unreadable OMP setting still permits direct input.
pub(crate) async fn model_suggestions(omp: &Path, place: &Place, cwd: &Path) -> Vec<String> {
    async fn setting(
        omp: &Path,
        place: &Place,
        cwd: &Path,
        key: &str,
    ) -> Result<Vec<String>, String> {
        let args = ["config", "get", key, "--json"];
        let done = run_read(
            omp,
            ReadHost::Place(place),
            Some(cwd),
            &args,
            Duration::from_secs(2),
        )
        .await?;
        let bytes = read_output(done, &args)?;
        let parsed: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let roles = parsed
            .get("value")
            .and_then(Value::as_object)
            .ok_or_else(|| format!("{key} is not a role map"))?;
        let mut models = Vec::new();
        for value in roles.get("default").into_iter().chain(
            roles
                .iter()
                .filter(|(role, _)| !matches!(role.as_str(), "default" | "judge"))
                .map(|(_, value)| value),
        ) {
            for list in value.as_str().into_iter().chain(
                value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            ) {
                models.extend(
                    list.split(',')
                        .map(str::trim)
                        .filter(|s| super::transcript::model_selector(s))
                        .map(str::to_owned),
                );
            }
        }
        Ok(models)
    }
    let (roles, chains) = tokio::join!(
        setting(omp, place, cwd, "modelRoles"),
        setting(omp, place, cwd, "retry.fallbackChains")
    );
    let mut suggestions = Vec::new();
    for result in [roles, chains] {
        match result {
            Ok(names) => suggestions.extend(names),
            Err(why) => crate::log::debug("model suggestions unavailable", &[("reason", &why)]),
        }
    }
    suggestions
}

/// How old the newest answer may be for a periodic read (the ops panel's pass, a scheduled quota
/// tick) to use it instead of fetching: its own `period_ms` while the hub is active, at least
/// 15 minutes while it rests (the lead asleep or stopped and no work session open).
pub(crate) fn periodic_age_ms(period_ms: i64, resting: bool) -> i64 {
    if resting {
        period_ms.max(RESTING_MS)
    } else {
        period_ms
    }
}

/// A usage answer with its age.
#[derive(Debug, Clone)]
pub(crate) struct Snapshot {
    pub(crate) usage: Usage,
    pub(crate) fetched_ms: i64,
}

/// The one account-limits reader: runs only the read (`omp usage --json`), never another usage
/// subcommand, and keeps the last good answer for the cache period.
#[derive(Default)]
pub(crate) struct Reader {
    last: Mutex<Option<Snapshot>>,
}

/// What a read returned.
#[derive(Debug, Clone)]
pub(crate) struct Read {
    /// The newest good answer, if any.
    pub(crate) snapshot: Option<Snapshot>,
    /// Why this read could not refresh it.
    pub(crate) error: Option<String>,
}

impl Reader {
    /// The newest good answer without reading again, for answers that must be quick.
    pub(crate) fn last(&self) -> Option<Snapshot> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns the cached answer while it is younger than `max_age_ms`, otherwise fetches; `None`
    /// always fetches.
    pub(crate) async fn read_within(&self, omp: Option<&Path>, max_age_ms: Option<i64>) -> Read {
        if let Some(max_age_ms) = max_age_ms {
            let now = now_ms();
            let cached = self
                .last
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .filter(|s| s.fetched_ms <= now && now - s.fetched_ms < max_age_ms)
                .cloned();
            if let Some(snapshot) = cached {
                return Read {
                    snapshot: Some(snapshot),
                    error: None,
                };
            }
        }
        let fetched = match omp {
            Some(omp) => read_command(omp, &["usage", "--json"], USAGE_TIMEOUT)
                .await
                .and_then(|bytes| parse_usage(&bytes)),
            None => Err("the OMP executable was not found".to_string()),
        };
        match fetched {
            Ok(usage) => {
                let snapshot = Snapshot {
                    usage,
                    fetched_ms: now_ms(),
                };
                *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(snapshot.clone());
                Read {
                    snapshot: Some(snapshot),
                    error: None,
                }
            }
            Err(error) => Read {
                snapshot: self.last(),
                error: Some(error),
            },
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The exact output omp 19.1.1 printed for one extension usage provider.
    pub(crate) const VERIFIED: &str = r#"{
      "generatedAt": 1795554930728,
      "reports": [{"provider": "cyfake", "fetchedAt": 1795554930696,
        "limits": [{"id": "five", "label": "5h", "scope": {"provider": "cyfake"},
                    "amount": {"used": 86, "limit": 100, "unit": "percent"}}]}],
      "accountsWithoutUsage": [], "disabledCredentials": [],
      "capacity": {"cyfake": [{"window": "5h", "accounts": 1, "usedAccounts": 0.86, "remainingAccounts": 0.14}]}
    }"#;

    /// Moves the reader's newest answer `ms` into the past, as if that much time went by.
    #[cfg(unix)]
    pub(crate) fn age(reader: &Reader, ms: i64) {
        if let Some(s) = reader.last.lock().unwrap().as_mut() {
            s.fetched_ms -= ms;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_refresh_uses_newest_last_good_answer() {
        use std::future::{Future, poll_fn};
        use std::task::Poll;

        use crate::sys::fs::tests::{make_executable, scratch};

        let dir = scratch("usage-refresh");
        let good = dir.join("good");
        std::fs::write(&good, format!("#!/bin/sh\nprintf '%s' '{VERIFIED}'\n")).unwrap();
        make_executable(&good);

        let bad = dir.join("bad");
        let release = dir.join("bad.release");
        std::fs::write(
            &bad,
            b"#!/bin/sh\nwhile [ ! -e \"$0.release\" ]; do sleep 0.01; done\nexit 1\n",
        )
        .unwrap();
        make_executable(&bad);

        for max_age in [Some(CACHE_MS), None] {
            let fetched_ms = now_ms();
            let reader = Reader {
                last: Mutex::new(Some(Snapshot {
                    usage: Usage::default(),
                    fetched_ms,
                })),
            };
            let cached = reader.read_within(None, Some(CACHE_MS)).await;
            assert_eq!(cached.error, None);
            assert_eq!(cached.snapshot.unwrap().fetched_ms, fetched_ms);
            if let Some(ms) = max_age {
                age(&reader, ms);
            }

            // Start the failing refresh before a second caller publishes its good result.
            let failed = reader.read_within(Some(&bad), max_age);
            tokio::pin!(failed);
            assert!(
                poll_fn(|cx| Poll::Ready(failed.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            let refreshed = reader.read_within(Some(&good), None).await;
            assert_eq!(refreshed.error, None);
            let refreshed = refreshed.snapshot.unwrap();
            std::fs::write(&release, "").unwrap();

            let result = failed.await;
            assert!(result.error.unwrap().starts_with("omp usage --json failed"));
            let snapshot = result.snapshot.unwrap();
            assert_eq!(snapshot.usage, refreshed.usage);
            assert_eq!(snapshot.fetched_ms, refreshed.fetched_ms);
            std::fs::remove_file(&release).unwrap();
        }
    }

    #[test]
    fn reset_fingerprint_binds_login_not_balance_or_email_case() {
        let mut row = serde_json::json!({
            "provider":"codex", "credentialId":7, "accountId":"team-id",
            "email":"PRO@example.invalid", "orgId":"org", "availableCount":2, "redeemableCount":0
        });
        let fingerprint = |row: &Value, due| {
            listed_reset_fingerprint(std::slice::from_ref(row), "openai-codex/7", due, None)
        };
        let saved = fingerprint(&row, false).unwrap();
        assert!(fingerprint(&row, true).is_err());
        row["redeemableCount"] = 1.into();
        row["availableCount"] = 1.into();
        row["email"] = "pro@example.invalid".into();
        assert_eq!(fingerprint(&row, true).unwrap(), saved);
        for field in ["accountId", "email", "orgId"] {
            let mut changed = row.clone();
            changed[field] = "other".into();
            assert_ne!(fingerprint(&changed, true).unwrap(), saved);
        }
        for field in ["orgId", "email"] {
            let mut legacy = row.clone();
            legacy[field] = Value::Null;
            assert!(fingerprint(&legacy, false).is_err());
            assert!(fingerprint(&legacy, true).is_err());
        }
        row["availableCount"] = 0.into();
        assert!(fingerprint(&row, false).is_err());
    }

    #[test]
    fn reset_fingerprint_requires_one_identifiable_credential() {
        let mut row =
            serde_json::json!({"provider":"anthropic","credentialId":7,"availableCount":1});
        let target = "anthropic/7";
        let mut accounts = serde_json::json!({"accounts":[{"provider":"anthropic","identityKey":"email:solo@example.invalid|org:team"}]});
        let fingerprint = |rows: &[Value], target: &str, inventory: &Value| {
            listed_reset_fingerprint(rows, target, false, Some(inventory))
        };
        assert!(fingerprint(std::slice::from_ref(&row), target, &accounts).is_err());
        row["email"] = "solo@example.invalid".into();
        row["orgId"] = "team".into();
        let rows = std::slice::from_ref(&row);
        assert!(fingerprint(rows, target, &accounts).is_ok());
        for other in ["anthropic/1", "openai-codex/7"] {
            assert!(fingerprint(rows, other, &accounts).is_err());
        }
        let mut duplicate = row.clone();
        duplicate["provider"] = "claude".into();
        assert!(fingerprint(&[row.clone(), duplicate], target, &accounts).is_err());
        accounts["accounts"][0]["identityKey"] = "email:solo@example.invalid".into();
        assert!(fingerprint(rows, target, &accounts).is_err());
    }

    #[test]
    fn reset_listing_and_preflight_agree_on_exact_usable_choices() {
        let row = serde_json::json!({
            "provider":"claude","credentialId":7,"availableCount":4,"redeemableCount":1,
            "nextCreditId":"Full-A.1_2","credits":[
                {"id":"Full-A.1_2","title":"Full","clears":["week","day","week"],
                 "expiresAt":"2999-01-01T00:00:00Z"},
                {"id":"week","clears":["week"]},
                {"id":" padded ","clears":["day"]},
                {"clears":["other"]},
                {"id":"past","expiresAt":1},
                {"id":"spent","status":"redeemed"},
                {"id":"empty","remainingCount":0}
            ]
        });
        let rows = std::slice::from_ref(&row);
        let aliases = BTreeMap::new();
        let line = reset_line(&row, &aliases, true).unwrap();
        assert_eq!(line["reset"], Value::Null);
        let kinds = line["kinds"].as_array().unwrap();
        assert_eq!(kinds.len(), 4);
        assert_eq!(kinds[0]["reset"], "anthropic/7:Full-A.1_2");
        assert_eq!(kinds[0]["clears"], serde_json::json!(["day", "week"]));
        assert_eq!(kinds[0]["expires"], "2999-01-01T00:00:00Z");
        assert_eq!(kinds[0]["usable"], true);
        assert_eq!(kinds[1]["reset"], "anthropic/7:week");
        assert_eq!(kinds[1]["usable"], false);
        for invalid in &kinds[2..] {
            assert_eq!(invalid["reset"], Value::Null);
            assert_eq!(invalid["usable"], false);
        }
        for target in [
            "anthropic/7",
            "anthropic/7:full-A.1_2",
            "anthropic/7:week",
            "anthropic/7:padded",
            "anthropic/7:past",
            "anthropic/7:spent",
            "anthropic/7:empty",
        ] {
            assert!(check_reset(rows, target, true).is_err(), "{target}");
        }
        assert!(check_reset(rows, "anthropic/7:Full-A.1_2", true).is_ok());
        assert!(check_reset(rows, "anthropic/7:Full-A.1_2", false).is_err());
        let old = reset_line(&row, &aliases, false).unwrap();
        assert_eq!(old["reset"], "claude/7");
        assert!(old.get("kinds").is_none());
    }

    #[test]
    fn reset_preflight_requires_one_account_with_a_positive_balance() {
        let mut row = serde_json::json!({
            "provider":"codex","credentialId":7,"availableCount":1,"redeemableCount":1,
            "credits":[{"id":"A","clears":["day"]},{"id":"B","clears":["day"]}]
        });
        let target = "openai-codex/7";
        let check = |row: &Value| check_reset(std::slice::from_ref(row), target, true);
        assert_eq!(check(&row), Ok(()));
        let mut duplicate = row.clone();
        duplicate["provider"] = "openai-codex".into();
        assert!(check_reset(&[row.clone(), duplicate], target, true).is_err());
        row["redeemableCount"] = Value::Null;
        assert!(check(&row).is_err());
        row["redeemableCount"] = 1.into();
        row["error"] = "private provider detail".into();
        assert!(!check(&row).unwrap_err().contains("private"));
    }

    #[test]
    fn named_reset_binds_the_exact_grant_and_its_limits_before_it_is_usable() {
        let mut row = serde_json::json!({
            "provider":"codex","credentialId":7,"email":"one@example.invalid","orgId":"org",
            "availableCount":2,"redeemableCount":1,
            "credits":[{"id":"A","clears":["day","week"],"usable":false},
                       {"id":"B","clears":["week"]}]
        });
        let fingerprint = |row: &Value, target: &str, due| {
            listed_reset_fingerprint(std::slice::from_ref(row), target, due, None)
        };
        let target = "openai-codex/7:A";
        let saved = fingerprint(&row, target, false).unwrap();
        assert!(fingerprint(&row, target, true).is_err());
        assert!(fingerprint(&row, "openai-codex/7", false).is_err());
        row["credits"][0]["usable"] = true.into();
        row["credits"][0]["clears"] = serde_json::json!(["week", "day", "week"]);
        row["credits"][1]["status"] = "expired".into();
        assert_eq!(fingerprint(&row, target, true).unwrap(), saved);
        row["credits"][0]["clears"] = serde_json::json!(["day"]);
        assert_ne!(fingerprint(&row, target, true).unwrap(), saved);
        row["credits"][0]["id"] = "a".into();
        assert!(fingerprint(&row, target, true).is_err());
        row["credits"][1] = serde_json::json!({"id":"a","clears":["week"]});
        assert!(fingerprint(&row, "openai-codex/7:a", false).is_err());
        assert!(check_reset(&[row], "openai-codex/7:a", true).is_err());
    }

    #[test]
    fn reset_fingerprint_refuses_a_choice_of_unspent_kinds() {
        let mut row = serde_json::json!({
            "provider":"openai-codex", "credentialId":7, "accountId":"team", "availableCount":2,
            "email":"solo@example.invalid","orgId":"team",
            "credits":[{"clears":["day","week"]}, {"clears":["week","day"]},
                       {"clears":["day"],"status":"redeemed"}]
        });
        let fingerprint = |row: &Value| {
            listed_reset_fingerprint(std::slice::from_ref(row), "openai-codex/7", false, None)
        };
        let saved = fingerprint(&row).unwrap();
        assert_eq!(
            saved,
            crate::host::inbox::digest(
                "usage_reset",
                r#"["openai-codex/7","team","solo@example.invalid","team",["day","week"]]"#,
            )
        );
        row["credits"][1] = serde_json::json!({"clears":["day"],"usable":false});
        assert!(fingerprint(&row).is_err());
        row["credits"][0]["remainingCount"] = 0.into();
        assert_ne!(fingerprint(&row).unwrap(), saved);
    }

    #[test]
    fn parses_the_verified_shape() {
        let u = parse_usage(VERIFIED.as_bytes()).unwrap();
        assert_eq!(u.limits.len(), 1);
        let l = &u.limits[0];
        assert_eq!(l.key(), "cyfake#1/five");
        assert_eq!(l.used_percent, Some(86.0));
        assert_eq!(l.window_ms, Some(5 * 3_600_000));
        assert_eq!(l.reset_ms, None, "no reset field in the verified shape");
        assert_eq!(
            l.provider, "cyfake",
            "an extension provider keeps the name OMP reports"
        );
        let empty = parse_usage(br#"{"generatedAt":1,"reports":[],"accountsWithoutUsage":[],"disabledCredentials":[],"capacity":{}}"#).unwrap();
        assert!(empty.limits.is_empty(), "no reports, no limits");
    }

    #[test]
    fn dropped_logins_are_read_by_provider_number_and_email() {
        let u = parse_usage(
            br#"{"generatedAt":1,"reports":[],"accountsWithoutUsage":[],"capacity":{},
                "disabledCredentials":[
                  {"id":7,"provider":"acme","type":"oauth","email":"o@example.com",
                   "cause":"oauth refresh failed","disabledAtMs":1700000000000},
                  {"id":8,"provider":"other","type":"oauth","cause":"revoked"},
                  {"provider":"acme","cause":"no number"},
                  {"id":9,"cause":"no provider"}]}"#,
        )
        .unwrap();
        let login = |provider: &str, id, email: Option<&str>, since_ms| ExpiredLogin {
            provider: provider.into(),
            id,
            identity: Identity {
                email: email.map(str::to_string),
                id: None,
            },
            since_ms,
        };
        assert_eq!(
            u.expired_logins,
            [
                login("acme", 7, Some("o@example.com"), Some(1_700_000_000_000)),
                login("other", 8, None, None)
            ]
        );
        let without =
            parse_usage(br#"{"generatedAt":1,"reports":[],"accountsWithoutUsage":[]}"#).unwrap();
        assert!(without.expired_logins.is_empty(), "the list is optional");
    }

    #[test]
    fn two_accounts_and_shared_window_names_stay_apart() {
        let text = r#"{"reports":[
          {"provider":"anthropic","limits":[{"id":"a","label":"5h","amount":{"used":10,"limit":100},"resetsAt":1700000000}]},
          {"provider":"anthropic","limits":[{"id":"b","label":"5h","amount":{"used":1,"limit":4},"window":{"resetsAt":"2026-11-25T10:00:00Z","durationMs":3600000}}]}]}"#;
        let u = parse_usage(text.as_bytes()).unwrap();
        assert_eq!(u.limits[0].key(), "anthropic#1/a");
        assert_eq!(u.limits[1].key(), "anthropic#2/b");
        assert_eq!(u.limits[0].reset_ms, Some(1_700_000_000_000));
        assert_eq!(u.limits[1].used_percent, Some(25.0));
        assert_eq!(u.limits[1].window_ms, Some(3_600_000));
        assert!(u.limits[1].reset_ms.is_some());
    }

    /// Reports shaped as omp 18.15.0 prints them (three `anthropic` accounts, one `openai-codex`
    /// account), in the order `order` gives, as `(provider, email, accountId)`.
    fn accounts(order: &[(&str, Option<&str>, &str)]) -> Usage {
        let reports: Vec<String> = order
            .iter()
            .map(|(provider, email, id)| {
                let email = email.map_or_default(|e| format!(r#""email":"{e}","#));
                format!(
                    r#"{{"provider":"{provider}","limits":[{{"id":"{provider}:5h","label":"5h","amount":{{"used":10,"limit":100}}}}],
                      "metadata":{{{email}"accountId":"{id}","orgId":"o","orgName":"Org"}}}}"#
                )
            })
            .collect();
        parse_usage(format!(r#"{{"reports":[{}]}}"#, reports.join(",")).as_bytes()).unwrap()
    }

    fn names(usage: &Usage, aliases: &[(&str, &str)]) -> Vec<(String, Option<String>)> {
        let aliases = aliases
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        let names = usage.account_names(&aliases);
        usage
            .limits
            .iter()
            .map(|l| (l.key(), names.of(l).map(str::to_string)))
            .collect()
    }

    #[test]
    fn accounts_of_one_provider_are_named_by_alias_else_ordinal() {
        let live = [
            ("openai-codex", Some("solo@example.com"), "c-1"),
            ("anthropic", Some("owner.private@example.com"), "a-1"),
            ("anthropic", Some("owner.private2@example.com"), "a-2"),
            ("anthropic", Some("owner@lab.example.org"), "a-3"),
        ];
        let usage = accounts(&live);
        assert_eq!(
            usage.accounts[1].identity,
            Identity {
                email: Some("owner.private@example.com".into()),
                id: Some("a-1".into())
            }
        );
        let some = |s: &str| Some(s.to_string());
        // No alias: only the ordinal; one account of its provider: no name at all.
        assert_eq!(
            names(&usage, &[]),
            [
                ("openai-codex#1/openai-codex:5h".into(), None),
                ("anthropic#1/anthropic:5h".into(), some("#1")),
                ("anthropic#2/anthropic:5h".into(), some("#2")),
                ("anthropic#3/anthropic:5h".into(), some("#3")),
            ]
        );
        // An alias by email (compared in lower case) or by account ID wins; one for a single account
        // shows nothing.
        let aliases = [
            ("Owner.Private@example.com", "private"),
            ("A-3", "different-id"),
            ("a-3", "lab"),
            ("solo@example.com", "codex"),
        ];
        assert_eq!(
            names(&usage, &aliases)
                .into_iter()
                .map(|(_, n)| n)
                .collect::<Vec<_>>(),
            [None, some("private"), some("#2"), some("lab")]
        );
        // OMP lists the accounts in another order: each name follows its account.
        let mut turned = live;
        turned[1..].reverse();
        let usage = accounts(&turned);
        assert_eq!(
            names(&usage, &aliases)
                .into_iter()
                .map(|(_, n)| n)
                .collect::<Vec<_>>(),
            [None, some("lab"), some("#2"), some("private")]
        );
    }

    #[test]
    fn colliding_aliases_keep_accounts_apart() {
        let some = |s: &str| Some(s.to_string());
        // Even with a shared email local part or no email, unnamed accounts use ordinals.
        let usage = accounts(&[
            ("anthropic", Some("me@example.com"), "a-1"),
            ("anthropic", Some("me@lab.example.org"), "a-2"),
            ("anthropic", None, "a-3"),
        ]);
        assert_eq!(
            names(&usage, &[])
                .into_iter()
                .map(|(_, n)| n)
                .collect::<Vec<_>>(),
            [some("#1"), some("#2"), some("#3")]
        );
        // An explicit alias can collide with an unnamed account's ordinal.
        assert_eq!(
            names(&usage, &[("a-1", "#2")])
                .into_iter()
                .map(|(_, n)| n)
                .collect::<Vec<_>>(),
            [some("#2 #1"), some("#2 #2"), some("#3")]
        );
        // One alias on two accounts beside a third account's alias of that name with its mark:
        // every name stays its own.
        let usage = accounts(&[
            ("anthropic", Some("a@example.com"), "a-1"),
            ("anthropic", Some("b@example.com"), "a-2"),
            ("anthropic", Some("c@example.com"), "a-3"),
        ]);
        let shown: Vec<Option<String>> = names(
            &usage,
            &[
                ("a@example.com", "work"),
                ("b@example.com", "work"),
                ("c@example.com", "work #1"),
            ],
        )
        .into_iter()
        .map(|(_, n)| n)
        .collect();
        assert_eq!(
            shown,
            [some("work #1 #1"), some("work #2"), some("work #1 #3")]
        );
        // An email alias wins over an account ID alias of the same account; the email is compared
        // in lower case, beyond ASCII too.
        assert_eq!(
            names(&usage, &[("a-1", "by id"), ("A@example.com", "by email")])[0].1,
            some("by email")
        );
        let usage = accounts(&[
            ("anthropic", Some("jörg@example.com"), "a-1"),
            ("anthropic", Some("b@example.com"), "a-2"),
        ]);
        assert_eq!(
            names(&usage, &[("JÖRG@example.com", "home")])[0].1,
            some("home")
        );
    }

    /// Whether a provider has several accounts is told by its reports, one without limits
    /// included; a dropped login never makes it so (omp 18.15.0 also lists an API key an OAuth
    /// login replaced).
    #[test]
    fn several_accounts_are_told_by_reports_alone() {
        let empty = parse_usage(
            br#"{"reports":[
              {"provider":"anthropic","limits":[{"id":"a","label":"5h","amount":{"used":1,"limit":2}}],
               "metadata":{"email":"me@example.com"}},
              {"provider":"anthropic","limits":[],"metadata":{"email":"other@example.com"}}]}"#,
        )
        .unwrap();
        assert_eq!(
            empty.account_names(&BTreeMap::new()).of(&empty.limits[0]),
            Some("#1")
        );
        let mut one = accounts(&[("anthropic", Some("me@example.com"), "a-1")]);
        one.expired_logins
            .push(dropped(4, Some("old@example.com"), None));
        let names = one.account_names(&BTreeMap::new());
        assert_eq!(names.of(&one.limits[0]), None);
        assert_eq!(names.of_login(&one.expired_logins[0]), None);
    }

    fn dropped(id: u64, email: Option<&str>, account: Option<&str>) -> ExpiredLogin {
        ExpiredLogin {
            provider: "anthropic".into(),
            id,
            identity: Identity {
                email: email.map(str::to_string),
                id: account.map(str::to_string),
            },
            since_ms: None,
        }
    }

    /// A dropped login uses only its own configured alias, never raw identity. Beside one
    /// reported account it is named only when it is of another account; with no report, never.
    #[test]
    fn dropped_logins_are_named_from_their_own_row() {
        let aliases = BTreeMap::from([
            ("me@example.com".to_string(), "private".to_string()),
            ("B".to_string(), "work".to_string()),
        ]);
        let named = |usage: &Usage| -> Vec<Option<String>> {
            let names = usage.account_names(&aliases);
            usage
                .expired_logins
                .iter()
                .map(|l| names.of_login(l).map(str::to_string))
                .collect()
        };
        let some = |s: &str| Some(s.to_string());
        // Beside one reported account: its own rows (same ID, or same email without IDs) are not
        // named; another account's are only if an alias matches.
        let mut one = accounts(&[("anthropic", Some("me@example.com"), "a-1")]);
        one.expired_logins.extend([
            dropped(1, Some("ME@example.com"), None),
            dropped(2, Some("other@example.com"), Some("a-1")),
            dropped(3, Some("me@example.com"), Some("B")),
            dropped(4, Some("old@example.com"), None),
            dropped(5, None, None),
        ]);
        assert_eq!(named(&one), [None, None, some("private"), None, None]);
        // A report with an ID alone and a row with an email alone cannot be compared: no name.
        let mut unknown = accounts(&[("anthropic", None, "a-1")]);
        unknown
            .expired_logins
            .push(dropped(1, Some("me@example.com"), None));
        assert_eq!(named(&unknown), [None]);
        // Beside several, every row with an alias is named, unmarked, whatever names the
        // reported accounts got.
        let mut several = accounts(&[
            ("anthropic", Some("me@corp.example.com"), "a-1"),
            ("anthropic", Some("me@example.com"), "a-2"),
        ]);
        several.expired_logins.extend([
            dropped(1, Some("me@example.com"), Some("a-2")),
            dropped(2, None, Some("B")),
            dropped(3, Some("me@home.example.com"), None),
            dropped(4, None, None),
            dropped(5, None, Some("b")),
        ]);
        assert_eq!(
            named(&several),
            [some("private"), some("work"), None, None, None]
        );
        let mut turned = several.clone();
        turned.expired_logins.reverse();
        let mut back = named(&turned);
        back.reverse();
        assert_eq!(
            back,
            named(&several),
            "the order of the rows changes nothing"
        );
        // No report: nothing to tell apart.
        let mut none = accounts(&[]);
        none.expired_logins
            .push(dropped(1, Some("me@example.com"), None));
        assert_eq!(named(&none), [None]);
    }

    #[test]
    fn paid_limits_are_distinct_from_quota_windows() {
        let text = r#"{"reports":[
          {"provider":"anthropic","limits":[
            {"id":"anthropic:5h","label":"5h","scope":{"provider":"anthropic","windowId":"5h"},"amount":{"used":10,"limit":100,"unit":"percent"}},
            {"id":"anthropic:extra","label":"Claude Extra Usage","scope":{"provider":"anthropic","windowId":"extra"},"amount":{"used":3,"limit":50,"unit":"usd"}}]},
          {"provider":"openai-codex","limits":[{"id":"w","label":"7d","amount":{"used":1,"limit":2,"unit":"percent"}}]}]}"#;
        let u = parse_usage(text.as_bytes()).unwrap();
        assert!(!u.limits[0].paid && u.limits[1].paid && !u.limits[2].paid);
    }

    #[test]
    fn malformed_usage_and_lease_are_errors() {
        assert!(parse_usage(b"nope").is_err());
        assert!(parse_usage(br#"{"reports":{}}"#).is_err());
        assert!(parse_usage(br#"{"reports":[{"limits":[]}]}"#).is_err());
        assert!(parse_usage(br#"{"reports":[{"provider":"   ","limits":[]}]}"#).is_err());
        assert!(
            parse_usage(br#"{"reports":[{"provider":"p","limits":[{"id":"   ","label":"  "}]}]}"#)
                .is_err()
        );
        let parsed = parse_usage(
            br#"{"reports":[{"provider":"p","limits":[{"id":"   ","label":" 5h ","amount":{"used":-5,"limit":100},"resetsAt":1e30},{"id":"w","label":"w","usedFraction":-0.2}]}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.limits[0].id, "5h");
        assert_eq!(parsed.limits[0].label, "5h");
        assert_eq!(parsed.limits[0].used_percent, None);
        assert_eq!(parsed.limits[0].reset_ms, None);
        assert_eq!(parsed.limits[1].used_percent, None);
        let lease = parse_lease(br#"{"held":["a"],"unknown":[]}"#).unwrap();
        assert_eq!(lease.held, ["a"]);
        assert!(parse_lease(br#"{"held":[1],"unknown":[]}"#).is_err());
        assert!(parse_lease(br#"{"held":[]}"#).is_err());
        assert!(parse_lease(b"[[],[]]").is_err());
    }

    #[test]
    fn setup_catalog_keeps_chat_selectors_in_omp_order() {
        let catalog = br#"{"models":[
            {"provider":"openai-codex","id":"gpt-6.3-astra","kind":"chat"},
            {"provider":"other","id":"embedding","kind":"embedding"},
            {"provider":"other","id":"bad\nid"},
            {"provider":"other"},
            {"provider":"local","id":"org/model"}
        ]}"#;
        assert_eq!(
            parse_chat_models(catalog),
            ["openai-codex/gpt-6.3-astra", "local/org/model"]
        );
        assert_eq!(parse_chat_models(br#"{"models":[]}"#), Vec::<String>::new());
        assert_eq!(parse_chat_models(b"invalid"), Vec::<String>::new());
    }

    #[test]
    fn only_a_readable_catalog_rejects_a_missing_model() {
        let models = ["a/one".to_string(), "a/two:high".to_string()];
        for listed in ["a/one", "a/one:high", "a/two:high"] {
            assert!(!unlisted(&models, listed), "{listed}");
        }
        for missing in ["a/three", "b/one", "a/two", "a/two:low", "a/one:unknown"] {
            assert!(unlisted(&models, missing), "{missing}");
        }
        assert!(!unlisted(&[], "a/three"));
    }

    #[test]
    fn the_default_model_drops_its_thinking_level() {
        let verified = br#"{"key": "modelRoles", "value": {"smol": "x/y:low",
            "default": "anthropic/claude-opus-5-5:high"}, "type": "record", "description": ""}"#;
        assert_eq!(
            parse_default_model(verified).as_deref(),
            Some("anthropic/claude-opus-5-5")
        );
        let plain = br#"{"value": {"default": "openai/gpt-5.2"}}"#;
        assert_eq!(
            parse_default_model(plain).as_deref(),
            Some("openai/gpt-5.2")
        );
        assert_eq!(parse_default_model(br#"{"value": {"smol": "x/y"}}"#), None);
        assert_eq!(
            parse_default_model(br#"{"value": {"default": "opus"}}"#),
            None
        );
        assert_eq!(parse_default_model(b"Unknown setting"), None);
    }
}
