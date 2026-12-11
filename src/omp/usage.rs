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

use crate::sys::command::{KILL_GRACE, Output, Spec};
use crate::sys::now_ms;
use crate::worker::Place;

/// `omp usage --json`: 15 s, 1 MiB (DESIGN 9.4).
const USAGE_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum age of a cached account-limits answer, in milliseconds.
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

impl Identity {
    fn read(at: Option<&Value>) -> Self {
        let text = |key: &str| {
            at.and_then(|v| v.get(key))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Self {
            email: text("email"),
            id: text("accountId"),
        }
    }

    /// The `[ops.accounts]` name set for this account: by its email (compared in lower case) first,
    /// then by OMP's account identifier.
    fn alias<'a>(&self, aliases: &'a BTreeMap<String, String>) -> Option<&'a str> {
        let email = self
            .email
            .as_deref()
            .and_then(|email| aliases.iter().find(|(key, _)| same_email(key, email)));
        email
            .or_else(|| self.id.as_deref().and_then(|id| aliases.get_key_value(id)))
            .map(|(_, name)| name.as_str())
    }

    /// The part of the email before the `@`, or the whole email when it has none.
    fn user(&self) -> Option<&str> {
        let email = self.email.as_deref()?;
        Some(email.split_once('@').map_or(email, |(user, _)| user)).filter(|u| !u.is_empty())
    }
}

fn same_email(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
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

/// What [`Usage::account_names`] names: a reported account by its ordinal, or a dropped login by
/// OMP's number for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Member {
    Account(usize),
    Login(u64),
}

impl Usage {
    /// Whether an account of `provider` reports paid extra usage. omp 19.1.1's Claude usage provider
    /// (read from its binary) lists `anthropic:extra`, `scope.windowId` `extra`, unit `usd`, exactly
    /// while extra usage is enabled on the account.
    pub(crate) fn extra_usage(&self, provider: &str) -> bool {
        self.limits.iter().any(|l| l.paid && l.provider == provider)
    }

    /// Names telling apart the accounts of each provider OMP reports more than one account for; a
    /// provider with one report gets none. A name is the account's `aliases` entry, else the part
    /// of its email before the `@` (the whole email when another account of the provider shares
    /// that part), else `#` and its ordinal. The name follows the account, not its place in OMP's
    /// list. A dropped login of the one reported account it is of takes that account's name.
    /// Dropped logins of an account OMP does not report (the other of two subscriptions, say) are
    /// named from their alias or email where the provider has another account, reported or
    /// dropped; logins of one such account share its name. Names that still meet get the ordinal
    /// (`#2`) or login number (`login #7`) beside them; those marks and `#` depend on OMP's order.
    pub(crate) fn account_names(&self, aliases: &BTreeMap<String, String>) -> AccountNames {
        let mut names = AccountNames::default();
        let mut providers: Vec<&str> = Vec::new();
        for provider in self
            .accounts
            .iter()
            .map(|a| a.provider.as_str())
            .chain(self.expired_logins.iter().map(|l| l.provider.as_str()))
        {
            if !providers.contains(&provider) {
                providers.push(provider);
            }
        }
        for provider in providers {
            let reported: Vec<&Account> = self
                .accounts
                .iter()
                .filter(|a| a.provider == provider)
                .collect();
            let (of_reported, unreported) = dropped_accounts(
                &reported,
                self.expired_logins
                    .iter()
                    .filter(|l| l.provider == provider),
            );
            if reported.len() + unreported.len() < 2 {
                continue;
            }
            let members: Vec<(Member, &Identity)> = reported
                .iter()
                .map(|a| (Member::Account(a.ordinal), &a.identity))
                .chain(
                    unreported
                        .iter()
                        .filter_map(|(who, group)| Some((Member::Login(group.first()?.id), who))),
                )
                .collect();
            let shown = member_names(&members, aliases);
            let several = reported.len() > 1;
            let mut groups = unreported.iter();
            for ((member, _), name) in members.iter().zip(shown) {
                match member {
                    Member::Account(n) => {
                        if let (true, Some(name)) = (several, name) {
                            names.accounts.push(((provider.to_string(), *n), name));
                        }
                    }
                    Member::Login(_) => {
                        let group = groups.next().into_iter().flat_map(|(_, group)| group);
                        if let Some(name) = name {
                            for l in group {
                                names
                                    .logins
                                    .push(((provider.to_string(), l.id), name.clone()));
                            }
                        }
                    }
                }
            }
            for (l, account) in of_reported {
                if let Some(name) = names.of_account(account) {
                    let name = name.to_string();
                    names.logins.push(((provider.to_string(), l.id), name));
                }
            }
        }
        names
    }
}

/// One provider's dropped logins, sorted: those of exactly one reported account, with it; and
/// the rest by account, each account with what its logins tell of it (an ID, an email). A login
/// is of the account its account ID names; one without an ID, or whose ID names none, is of the
/// one account with its email and no other ID. A login that could be of more than one account is
/// in neither list.
#[allow(clippy::type_complexity)]
fn dropped_accounts<'a>(
    reported: &[&'a Account],
    logins: impl Iterator<Item = &'a ExpiredLogin>,
) -> (
    Vec<(&'a ExpiredLogin, &'a Account)>,
    Vec<(Identity, Vec<&'a ExpiredLogin>)>,
) {
    // Whether `who` (an account, or what a group knows of one) may be the account of `l`.
    fn fits(who: &Identity, l: &Identity) -> Option<bool> {
        match (&who.id, &l.id) {
            (Some(a), Some(b)) if a == b => Some(true),
            (Some(_), Some(_)) => None,
            _ => matches!((&who.email, &l.email), (Some(a), Some(b)) if same_email(a, b))
                .then_some(false),
        }
    }
    // The one candidate an exact ID names, else the one an email names; `Err` when several.
    fn pick<T>(candidates: Vec<(T, bool)>) -> Result<Option<T>, ()> {
        let (by_id, by_email): (Vec<_>, Vec<_>) = candidates.into_iter().partition(|(_, id)| *id);
        let mut one = if by_id.is_empty() { by_email } else { by_id };
        match one.len() {
            0 => Ok(None),
            1 => Ok(one.pop().map(|(c, _)| c)),
            _ => Err(()),
        }
    }
    let mut of_reported = Vec::new();
    let mut unreported: Vec<(Identity, Vec<&ExpiredLogin>)> = Vec::new();
    // Logins with an ID first, so a login without one meets every account an ID makes.
    let mut logins: Vec<&ExpiredLogin> = logins.collect();
    logins.sort_by_key(|l| l.identity.id.is_none());
    for l in logins {
        let owner = pick(
            reported
                .iter()
                .filter_map(|a| fits(&a.identity, &l.identity).map(|id| (*a, id)))
                .collect(),
        );
        match owner {
            Ok(Some(account)) => of_reported.push((l, account)),
            Err(()) => {}
            Ok(None) => {
                let group = pick(
                    unreported
                        .iter()
                        .enumerate()
                        .filter_map(|(i, (who, _))| fits(who, &l.identity).map(|id| (i, id)))
                        .collect(),
                );
                match group {
                    Ok(Some(i)) => {
                        if let Some((who, group)) = unreported.get_mut(i) {
                            if who.email.is_none() {
                                who.email.clone_from(&l.identity.email);
                            }
                            group.push(l);
                        }
                    }
                    Ok(None) => unreported.push((l.identity.clone(), vec![l])),
                    Err(()) => {}
                }
            }
        }
    }
    (of_reported, unreported)
}

/// The names of one provider's accounts and dropped logins, as [`Usage::account_names`] says.
fn member_names(
    members: &[(Member, &Identity)],
    aliases: &BTreeMap<String, String>,
) -> Vec<Option<String>> {
    let mut shown: Vec<Option<String>> = members
        .iter()
        .map(|(member, who)| {
            if let Some(alias) = who.alias(aliases) {
                return Some(alias.to_string());
            }
            let shared = |user: &str| {
                members
                    .iter()
                    .any(|(_, o)| o.user() == Some(user) && o.email != who.email)
            };
            match (who.user(), &who.email, member) {
                (Some(user), Some(email), _) if shared(user) => Some(email.clone()),
                (Some(user), _, _) => Some(user.to_string()),
                (None, _, Member::Account(n)) => Some(format!("#{n}")),
                (None, _, Member::Login(_)) => None,
            }
        })
        .collect();
    // Each round marks every name that meets another with its own place; an alias such as
    // `work #1` can meet a marked name again, so the rounds repeat, one per member at most.
    for _ in 0..members.len() {
        let twice: Vec<bool> = shown
            .iter()
            .map(|name| name.is_some() && shown.iter().filter(|s| *s == name).count() > 1)
            .collect();
        if !twice.contains(&true) {
            break;
        }
        for ((name, (member, _)), twice) in shown.iter_mut().zip(members).zip(twice) {
            if let (Some(name), true) = (name, twice) {
                let _ = match member {
                    Member::Account(n) => write!(name, " #{n}"),
                    Member::Login(id) => write!(name, " login #{id}"),
                };
            }
        }
    }
    shown
}

/// The names [`Usage::account_names`] gives the accounts of providers with more than one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct AccountNames {
    accounts: Vec<((String, usize), String)>,
    logins: Vec<((String, u64), String)>,
}

impl AccountNames {
    fn named(&self, provider: &str, ordinal: usize) -> Option<&str> {
        self.accounts
            .iter()
            .find(|((p, n), _)| p == provider && *n == ordinal)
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

    /// The name of a dropped login's account: its reported account's name, or its own from an
    /// alias or email when no report is of its account.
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
        #[allow(clippy::cast_possible_truncation)]
        let ms = if n < 1e11 { n * 1000.0 } else { n } as i64;
        return Some(ms);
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

/// Parses `omp usage --json` output.
pub(crate) fn parse_usage(bytes: &[u8]) -> Result<Usage, String> {
    let root: Value =
        serde_json::from_slice(bytes).map_err(|_| "usage output is not JSON".to_string())?;
    let reports = root
        .get("reports")
        .and_then(Value::as_array)
        .ok_or("usage output has no reports list")?;
    let mut usage = Usage::default();
    let mut ordinals: Vec<(String, usize)> = Vec::new();
    for report in reports {
        let provider = report
            .get("provider")
            .and_then(Value::as_str)
            .ok_or("a usage report has no provider")?
            .to_string();
        let account = if let Some((_, n)) = ordinals.iter_mut().find(|(p, _)| *p == provider) {
            *n += 1;
            *n
        } else {
            ordinals.push((provider.clone(), 1));
            1
        };
        usage.accounts.push(Account {
            provider: provider.clone(),
            ordinal: account,
            identity: Identity::read(report.get("metadata")),
        });
        let limits = report
            .get("limits")
            .and_then(Value::as_array)
            .ok_or("a usage report has no limits list")?;
        for limit in limits {
            let label = limit
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let id = limit
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| (!label.is_empty()).then(|| label.clone()))
                .ok_or("a usage limit has neither id nor label")?;
            let used = first(limit, &[&["amount", "used"]]).and_then(Value::as_f64);
            let max = first(limit, &[&["amount", "limit"]]).and_then(Value::as_f64);
            let used_percent = match (used, max) {
                (Some(u), Some(m)) if m > 0.0 && u.is_finite() && m.is_finite() => {
                    Some(u / m * 100.0)
                }
                _ => first(limit, &[&["amount", "usedFraction"], &["usedFraction"]])
                    .and_then(Value::as_f64)
                    .filter(|f| f.is_finite())
                    .map(|f| f * 100.0),
            };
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
            .or_else(|| label_window_ms(&label));
            usage.limits.push(Limit {
                provider: provider.clone(),
                account,
                id,
                label,
                used_percent,
                reset_ms,
                window_ms,
                paid: first(limit, &[&["scope", "windowId"]]).and_then(Value::as_str)
                    == Some("extra")
                    || first(limit, &[&["amount", "unit"]]).and_then(Value::as_str) == Some("usd"),
            });
        }
    }
    // An entry without a provider or number is not one this reader knows; the list is optional.
    let dropped = root.get("disabledCredentials").and_then(Value::as_array);
    for login in dropped.into_iter().flatten() {
        let provider = login.get("provider").and_then(Value::as_str);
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

/// Parses `{held, unknown}` (verified against omp 19.1.1).
pub(crate) fn parse_lease(bytes: &[u8]) -> Result<Lease, String> {
    let root: Value =
        serde_json::from_slice(bytes).map_err(|_| "lease output is not JSON".to_string())?;
    let list = |key: &str| -> Result<Vec<String>, String> {
        root.get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| format!("lease output has no {key} list"))?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("lease {key} entry is not a string"))
            })
            .collect()
    };
    Ok(Lease {
        held: list("held")?,
        unknown: list("unknown")?,
    })
}

/// Runs one bounded OMP read command and returns its stdout.
async fn read_command(omp: &Path, words: &[&str], limit: Duration) -> Result<Vec<u8>, String> {
    read_command_on(omp, &Place::Local, None, words, limit).await
}

async fn read_command_on(
    omp: &Path,
    place: &Place,
    cwd: Option<&Path>,
    words: &[&str],
    limit: Duration,
) -> Result<Vec<u8>, String> {
    let mut argv = vec![omp.display().to_string()];
    argv.extend(words.iter().map(|a| (*a).to_string()));
    let env = match place {
        Place::Local => super::child_env(),
        Place::Worker(_) => Vec::new(),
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
    let done = place.run(&spec).await?;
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

/// `omp session lease --json -- <ids>`.
pub(crate) async fn lease(omp: &Path, ids: &[&str]) -> Result<Lease, String> {
    let mut args = vec!["session", "lease", "--json", "--"];
    args.extend_from_slice(ids);
    parse_lease(&read_command(omp, &args, LEASE_TIMEOUT).await?)
}

/// The model OMP starts with when none is named: `modelRoles.default` of `omp config get
/// modelRoles --json` (verified against omp 19.1.1: `{"key": "modelRoles", "value": {"default":
/// "provider/id:thinking", ...}}`), without its thinking suffix. `None` when OMP names none.
pub(crate) fn parse_default_model(bytes: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let model = v.get("value")?.get("default")?.as_str()?.trim();
    let model = match model.rsplit_once(':') {
        Some((m, level)) if crate::config::session::THINKING.contains(&level) => m,
        _ => model,
    };
    super::transcript::model_selector(model).then(|| model.to_string())
}

/// [`parse_default_model`] of OMP's answer; `None` when OMP cannot say.
pub(crate) async fn default_model(omp: &Path) -> Option<String> {
    let words = ["config", "get", "modelRoles", "--json"];
    let bytes = read_command(omp, &words, CONFIG_TIMEOUT).await.ok()?;
    parse_default_model(&bytes)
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
        let bytes = read_command_on(omp, place, Some(cwd), &args, Duration::from_secs(2)).await?;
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
    /// The answer is older than the cache period, dated in the future, or the fetch failed.
    pub(crate) stale: bool,
}

impl Reader {
    /// The newest good answer without reading again, for answers that must be quick.
    pub(crate) fn last(&self) -> Option<Snapshot> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns a fresh cached answer unless `force`, otherwise fetches.
    pub(crate) async fn read(&self, omp: Option<&Path>, force: bool) -> Read {
        self.read_within(omp, (!force).then_some(CACHE_MS)).await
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
                    stale: false,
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
                    stale: false,
                }
            }
            Err(error) => Read {
                stale: true,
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

        for force in [false, true] {
            let fetched_ms = now_ms();
            let reader = Reader {
                last: Mutex::new(Some(Snapshot {
                    usage: Usage::default(),
                    fetched_ms,
                })),
            };
            let cached = reader.read(None, false).await;
            assert!(!cached.stale && cached.error.is_none());
            assert_eq!(cached.snapshot.unwrap().fetched_ms, fetched_ms);
            if !force {
                reader.last.lock().unwrap().as_mut().unwrap().fetched_ms -= CACHE_MS;
            }

            // Start the failing refresh before a second caller publishes its good result.
            let failed = reader.read(Some(&bad), force);
            tokio::pin!(failed);
            assert!(
                poll_fn(|cx| Poll::Ready(failed.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            let refreshed = reader.read(Some(&good), true).await;
            assert!(!refreshed.stale && refreshed.error.is_none());
            let refreshed = refreshed.snapshot.unwrap();
            std::fs::write(&release, "").unwrap();

            let result = failed.await;
            assert!(result.stale);
            assert!(result.error.unwrap().starts_with("omp usage --json failed"));
            let snapshot = result.snapshot.unwrap();
            assert_eq!(snapshot.usage, refreshed.usage);
            assert_eq!(snapshot.fetched_ms, refreshed.fetched_ms);
            std::fs::remove_file(&release).unwrap();
        }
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
    fn accounts_of_one_provider_are_named_by_alias_else_email() {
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
        // No alias: the part before the `@`; one account of its provider: no name at all.
        assert_eq!(
            names(&usage, &[]),
            [
                ("openai-codex#1/openai-codex:5h".into(), None),
                ("anthropic#1/anthropic:5h".into(), some("owner.private")),
                ("anthropic#2/anthropic:5h".into(), some("owner.private2")),
                ("anthropic#3/anthropic:5h".into(), some("owner")),
            ]
        );
        // An alias by email (compared in lower case) or by account ID wins; one for a single account
        // shows nothing.
        let aliases = [
            ("Owner.Private@example.com", "private"),
            ("a-3", "lab"),
            ("solo@example.com", "codex"),
        ];
        assert_eq!(
            names(&usage, &aliases)
                .into_iter()
                .map(|(_, n)| n)
                .collect::<Vec<_>>(),
            [None, some("private"), some("owner.private2"), some("lab")]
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
            [None, some("lab"), some("owner.private2"), some("private")]
        );
    }

    #[test]
    fn accounts_without_a_telling_email_fall_back_to_more() {
        let some = |s: &str| Some(s.to_string());
        // One name before the `@` at two domains: the whole email; no email: the ordinal.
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
            [
                some("me@example.com"),
                some("me@lab.example.org"),
                some("#3")
            ]
        );
        // The same name twice keeps the ordinal beside it.
        let usage = accounts(&[
            ("anthropic", Some("me@example.com"), "a-1"),
            ("anthropic", Some("me@example.com"), "a-2"),
        ]);
        assert_eq!(
            names(&usage, &[])
                .into_iter()
                .map(|(_, n)| n)
                .collect::<Vec<_>>(),
            [some("me #1"), some("me #2")]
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
    /// login replaced). A dropped login of another account is named, also beside one report, and
    /// its email counts when two share the part before the `@`; one of a reported account (omp
    /// 18.15.0 keeps a deduplicated row) takes that account's name and marks nothing.
    #[test]
    fn several_accounts_are_told_by_reports_and_dropped_logins_named_beside_them() {
        let empty = parse_usage(
            br#"{"reports":[
              {"provider":"anthropic","limits":[{"id":"a","label":"5h","amount":{"used":1,"limit":2}}],
               "metadata":{"email":"me@example.com"}},
              {"provider":"anthropic","limits":[],"metadata":{"email":"other@example.com"}}]}"#,
        )
        .unwrap();
        assert_eq!(
            empty.account_names(&BTreeMap::new()).of(&empty.limits[0]),
            Some("me")
        );
        let mut one = accounts(&[("anthropic", Some("me@example.com"), "a-1")]);
        one.expired_logins.push(dropped("old@example.com"));
        one.expired_logins.push(ExpiredLogin {
            id: 5,
            identity: Identity::default(),
            ..dropped("")
        });
        one.expired_logins.push(ExpiredLogin {
            id: 6,
            ..dropped("ME@example.com")
        });
        let names_one = one.account_names(&BTreeMap::new());
        assert_eq!(names_one.of(&one.limits[0]), None);
        assert_eq!(names_one.of_login(&one.expired_logins[0]), Some("old"));
        assert_eq!(names_one.of_login(&one.expired_logins[1]), None, "no email");
        assert_eq!(
            names_one.of_login(&one.expired_logins[2]),
            None,
            "the one reported account has no name"
        );
        // A dropped row of a reported account of a provider with several: that account's alias,
        // unmarked, on both.
        let mut kept = accounts(&[
            ("anthropic", Some("me@example.com"), "a-1"),
            ("anthropic", Some("other@example.com"), "a-2"),
        ]);
        kept.expired_logins.push(ExpiredLogin {
            identity: Identity {
                email: None,
                id: Some("a-1".into()),
            },
            ..dropped("")
        });
        let aliases = BTreeMap::from([("me@example.com".to_string(), "private".to_string())]);
        let names_kept = kept.account_names(&aliases);
        assert_eq!(names_kept.of(&kept.limits[0]), Some("private"));
        assert_eq!(
            names_kept.of_login(&kept.expired_logins[0]),
            Some("private")
        );
        let mut two = accounts(&[
            ("anthropic", Some("me@corp.example.com"), "a-1"),
            ("anthropic", Some("other@example.com"), "a-2"),
        ]);
        two.expired_logins.push(dropped("me@home.example.com"));
        let names_two = two.account_names(&BTreeMap::new());
        assert_eq!(names_two.of(&two.limits[0]), Some("me@corp.example.com"));
        assert_eq!(names_two.of(&two.limits[1]), Some("other"));
        assert_eq!(
            names_two.of_login(&two.expired_logins[0]),
            Some("me@home.example.com")
        );
    }

    fn dropped(email: &str) -> ExpiredLogin {
        ExpiredLogin {
            provider: "anthropic".into(),
            id: 4,
            identity: Identity {
                email: Some(email.into()),
                id: None,
            },
            since_ms: None,
        }
    }

    /// A dropped login is matched to its account by account ID, by email only where one side has
    /// none; with no other account it has no name, and rows of one account share its name.
    #[test]
    fn dropped_logins_are_matched_to_their_own_account() {
        // No report at all: one dropped login has nothing to be told apart from.
        let mut none = accounts(&[]);
        none.expired_logins.push(dropped("old@example.com"));
        assert_eq!(
            none.account_names(&BTreeMap::new())
                .of_login(&none.expired_logins[0]),
            None
        );
        // One email, two account IDs (a personal plan and a team's): the dropped login is the
        // account its ID names, in either order of the reports.
        let aliases = BTreeMap::from([
            ("id-personal".to_string(), "personal".to_string()),
            ("id-team".to_string(), "team".to_string()),
        ]);
        for order in [["id-personal", "id-team"], ["id-team", "id-personal"]] {
            let mut usage = accounts(&[
                ("openai-codex", Some("me@example.com"), order[0]),
                ("openai-codex", Some("me@example.com"), order[1]),
            ]);
            usage.expired_logins.push(ExpiredLogin {
                provider: "openai-codex".into(),
                identity: Identity {
                    email: Some("me@example.com".into()),
                    id: Some("id-team".into()),
                },
                ..dropped("")
            });
            let names = usage.account_names(&aliases);
            assert_eq!(names.of_login(&usage.expired_logins[0]), Some("team"));
        }
        // Of two reports with one email, only one has an ID: a login with that ID is its account.
        let mut half = parse_usage(
            br#"{"reports":[
              {"provider":"anthropic","limits":[],"metadata":{"email":"me@example.com","accountId":"A"}},
              {"provider":"anthropic","limits":[],"metadata":{"email":"me@example.com"}}]}"#,
        )
        .unwrap();
        half.expired_logins.push(ExpiredLogin {
            identity: Identity {
                email: Some("me@example.com".into()),
                id: Some("A".into()),
            },
            ..dropped("")
        });
        let ids = BTreeMap::from([("A".to_string(), "personal".to_string())]);
        assert_eq!(
            half.account_names(&ids).of_login(&half.expired_logins[0]),
            Some("personal")
        );
        // Unreported rows of one email: IDs A and B are two accounts, and a row without an ID
        // could be either, so it has no name; in either order.
        let aliases = BTreeMap::from([
            ("A".to_string(), "personal".to_string()),
            ("B".to_string(), "work".to_string()),
        ]);
        let row = |id: u64, account: Option<&str>| ExpiredLogin {
            id,
            identity: Identity {
                email: Some("same@example.com".into()),
                id: account.map(str::to_string),
            },
            ..dropped("")
        };
        for rows in [
            [row(1, Some("A")), row(2, None), row(3, Some("B"))],
            [row(3, Some("B")), row(2, None), row(1, Some("A"))],
        ] {
            let mut usage = accounts(&[("anthropic", Some("me@example.com"), "a-1")]);
            usage.expired_logins.extend(rows);
            let names = usage.account_names(&aliases);
            let by_id = |id: u64| {
                let l = usage.expired_logins.iter().find(|l| l.id == id).unwrap();
                names.of_login(l).map(str::to_string)
            };
            assert_eq!(
                [by_id(1), by_id(2), by_id(3)],
                [Some("personal".into()), None, Some("work".into())]
            );
        }
        // Rows of one account, one with the ID an alias names: both take the alias, in either
        // order.
        for rows in [
            [row(1, None), row(2, Some("B"))],
            [row(2, Some("B")), row(1, None)],
        ] {
            let mut usage = accounts(&[("anthropic", Some("me@example.com"), "a-1")]);
            usage.expired_logins.extend(rows);
            let names = usage.account_names(&aliases);
            for l in &usage.expired_logins {
                assert_eq!(names.of_login(l), Some("work"), "{l:?}");
            }
        }
        // Two dropped rows of one unreported account share its name, unmarked.
        let mut rows = accounts(&[("anthropic", Some("me@example.com"), "a-1")]);
        rows.expired_logins.push(ExpiredLogin {
            id: 7,
            ..dropped("x@example.com")
        });
        rows.expired_logins.push(ExpiredLogin {
            id: 9,
            ..dropped("X@example.com")
        });
        let names_rows = rows.account_names(&BTreeMap::new());
        assert_eq!(names_rows.of_login(&rows.expired_logins[0]), Some("x"));
        assert_eq!(names_rows.of_login(&rows.expired_logins[1]), Some("x"));
    }

    #[test]
    fn paid_extra_usage_is_told_apart_per_provider() {
        let text = r#"{"reports":[
          {"provider":"anthropic","limits":[
            {"id":"anthropic:5h","label":"5h","scope":{"provider":"anthropic","windowId":"5h"},"amount":{"used":10,"limit":100,"unit":"percent"}},
            {"id":"anthropic:extra","label":"Claude Extra Usage","scope":{"provider":"anthropic","windowId":"extra"},"amount":{"used":3,"limit":50,"unit":"usd"}}]},
          {"provider":"openai-codex","limits":[{"id":"w","label":"7d","amount":{"used":1,"limit":2,"unit":"percent"}}]}]}"#;
        let u = parse_usage(text.as_bytes()).unwrap();
        assert!(!u.limits[0].paid && u.limits[1].paid);
        assert!(u.extra_usage("anthropic"));
        assert!(!u.extra_usage("openai-codex"));
        assert!(
            !parse_usage(VERIFIED.as_bytes())
                .unwrap()
                .extra_usage("cyfake")
        );
    }

    #[test]
    fn malformed_usage_and_lease_are_errors() {
        assert!(parse_usage(b"nope").is_err());
        assert!(parse_usage(br#"{"reports":{}}"#).is_err());
        assert!(parse_usage(br#"{"reports":[{"limits":[]}]}"#).is_err());
        let lease = parse_lease(br#"{"held":["a"],"unknown":[]}"#).unwrap();
        assert_eq!(lease.held, ["a"]);
        assert!(parse_lease(br#"{"held":[1],"unknown":[]}"#).is_err());
        assert!(parse_lease(br#"{"held":[]}"#).is_err());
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
