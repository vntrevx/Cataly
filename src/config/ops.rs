//! `[ops]`: the status panel and alerts in the ops room (`#cataly-ops` after setup). The panel is
//! one Discord message kept up to date; alerts are separate posts for what is worth a ping.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{ConfigError, Destination, Section};

/// The destination setup creates for the ops room, used when `[ops] destination` is not set.
pub(crate) const DEFAULT_DESTINATION: &str = "cataly-ops";

/// The alert kinds, as named in `[ops.alerts]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AlertKind {
    /// The host over the alert level for at least five minutes.
    Pressure,
    /// A provider limit reaching an alert level (`quota.level`) or running out before its reset
    /// (`quota.pace`), or a login OMP dropped (`quota.login_expired`).
    Quota,
    /// A job failing twice in a row.
    Jobs,
    /// A refused backup.
    Backup,
    /// Pull requests and notifications from the `github` and `pr` jobs.
    Github,
    /// New items from an `items` job (mail watch).
    Mail,
}

impl AlertKind {
    pub(crate) const ALL: [Self; 6] = [
        Self::Pressure,
        Self::Quota,
        Self::Jobs,
        Self::Backup,
        Self::Github,
        Self::Mail,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Pressure => "pressure",
            Self::Quota => "quota",
            Self::Jobs => "jobs",
            Self::Backup => "backup",
            Self::Github => "github",
            Self::Mail => "mail",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpsSettings {
    /// The `[destinations]` name of the ops room; `None` when there is no panel.
    pub(crate) destination: Option<String>,
    /// How long the mute button silences alerts.
    pub(crate) mute: Duration,
    /// Alert kinds turned off.
    pub(crate) off: Vec<AlertKind>,
    /// The owner's panel banner, absolute or from `~/`; `None` keeps the embedded artwork.
    pub(crate) banner: Option<PathBuf>,
    /// The owner's alert thumbnail, absolute or from `~/`; `None` keeps the embedded artwork.
    pub(crate) thumbnail: Option<PathBuf>,
    /// `[ops.accounts]`: a name for an account, by its email or OMP's account ID, shown where a
    /// provider has more than one account.
    pub(crate) accounts: BTreeMap<String, String>,
}

impl Default for OpsSettings {
    fn default() -> Self {
        Self {
            destination: None,
            mute: Duration::from_hours(1),
            off: Vec::new(),
            banner: None,
            thumbnail: None,
            accounts: BTreeMap::new(),
        }
    }
}

/// The longest name `[ops.accounts]` takes, in characters.
const ACCOUNT_NAME_MAX: usize = 32;

impl OpsSettings {
    pub(crate) fn alerts(&self, kind: AlertKind) -> bool {
        !self.off.contains(&kind)
    }
}

/// Reads `[ops]` once `[destinations]` is known. Without `destination` the panel goes to the
/// `cataly-ops` destination when that is a Discord destination; `destination = ""` turns it off.
pub(super) fn parse(
    errors: &mut Vec<ConfigError>,
    root: &mut Section<'_>,
    destinations: &BTreeMap<String, Destination>,
    ops: &mut OpsSettings,
) {
    let discord = |name: &str| matches!(destinations.get(name), Some(Destination::Discord { .. }));
    ops.destination = discord(DEFAULT_DESTINATION).then(|| DEFAULT_DESTINATION.to_string());
    let Some(mut o) = root.table(errors, "ops") else {
        return;
    };
    match o.string(errors, "destination") {
        None => {}
        Some("") => ops.destination = None,
        Some(name) if discord(name) => ops.destination = Some(name.to_string()),
        Some(name) => errors.push(o.error(
            "destination",
            &format!("'{name}' is not a Discord destination in [destinations]"),
        )),
    }
    if let Some(d) = o.duration(
        errors,
        "mute",
        Duration::from_mins(1),
        Duration::from_hours(24),
    ) {
        ops.mute = d;
    }
    ops.banner = image_path(errors, &mut o, "banner");
    ops.thumbnail = image_path(errors, &mut o, "thumbnail");
    if let Some(mut a) = o.table(errors, "alerts") {
        for kind in AlertKind::ALL {
            if a.bool(errors, kind.name()) == Some(false) {
                ops.off.push(kind);
            }
        }
        a.finish(errors);
    }
    if let Some(mut a) = o.table(errors, "accounts") {
        for (account, value) in a.entries() {
            let name = value.as_str().map_or_default(str::trim);
            // Shown the same on the panel and in event text, which blanks these characters.
            let fits = !name.is_empty()
                && name.chars().count() <= ACCOUNT_NAME_MAX
                && !name.chars().any(crate::jobs::event::blanked);
            if account.trim().is_empty() {
                errors.push(a.error(account, "needs an email or account ID as its key"));
            } else if fits {
                ops.accounts
                    .insert(account.trim().to_string(), name.to_string());
            } else {
                errors.push(a.error(
                    account,
                    &format!("expected a name of 1 to {ACCOUNT_NAME_MAX} characters on one line"),
                ));
            }
        }
    }
    o.finish(errors);
}

/// An image path setting: absolute, or from the hub's home folder as `~/…`.
fn image_path(errors: &mut Vec<ConfigError>, o: &mut Section<'_>, key: &str) -> Option<PathBuf> {
    let text = o.string(errors, key)?;
    if Path::new(text).is_absolute() || text.starts_with("~/") {
        return Some(PathBuf::from(text));
    }
    errors.push(o.error(key, "must be an absolute path or start with ~/"));
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;

    #[test]
    fn ops_settings() {
        let room =
            "[destinations.cataly-ops]\nkind = \"discord\"\nchannel = \"100000000000000012\"\n";
        let c = config::parse(room).unwrap();
        assert_eq!(c.ops.destination.as_deref(), Some("cataly-ops"));
        assert_eq!(c.ops.mute, Duration::from_hours(1));
        assert!(AlertKind::ALL.iter().all(|k| c.ops.alerts(*k)));
        assert_eq!(config::parse("").unwrap().ops.destination, None);
        let c = config::parse(&format!(
            "{room}[ops]\ndestination = \"\"\nmute = \"30m\"\n[ops.alerts]\ngithub = false\n"
        ))
        .unwrap();
        assert_eq!(c.ops.destination, None);
        assert_eq!(c.ops.mute, Duration::from_mins(30));
        assert!(!c.ops.alerts(AlertKind::Github) && c.ops.alerts(AlertKind::Mail));
        let errors = config::parse("[ops]\ndestination = \"nowhere\"\n").unwrap_err();
        assert!(errors.iter().any(|e| e.path == "ops.destination"));
        let errors = config::parse("[ops.alerts]\nweather = true\n").unwrap_err();
        assert!(errors.iter().any(|e| e.path == "ops.alerts.weather"));
    }

    #[test]
    fn account_names_are_keyed_by_email_or_account_id() {
        assert!(config::parse("").unwrap().ops.accounts.is_empty());
        let c = config::parse(
            "[ops.accounts]\n\"owner.private@example.com\" = \" private \"\n\"a-2\" = \"개인 2\"\n",
        )
        .unwrap();
        assert_eq!(
            c.ops.accounts.into_iter().collect::<Vec<_>>(),
            [
                ("a-2".to_string(), "개인 2".to_string()),
                (
                    "owner.private@example.com".to_string(),
                    "private".to_string()
                ),
            ]
        );
        for bad in [
            "\"me@example.com\" = \"\"",
            "\"me@example.com\" = 3",
            "\"me@example.com\" = \"a\\nb\"",
            "\"me@example.com\" = \"a\\u2028b\"",
            "\"me@example.com\" = \"a\\u202eb\"",
            &format!("\"me@example.com\" = \"{}\"", "x".repeat(33)),
        ] {
            let errors = config::parse(&format!("[ops.accounts]\n{bad}\n")).unwrap_err();
            assert!(
                errors
                    .iter()
                    .any(|e| e.path == "ops.accounts.me@example.com"),
                "{bad}: {errors:?}"
            );
        }
        let errors = config::parse("[ops.accounts]\n\" \" = \"x\"\n").unwrap_err();
        assert!(errors.iter().any(|e| e.path.starts_with("ops.accounts.")));
    }

    #[test]
    fn the_panel_images_are_optional_paths() {
        assert_eq!(config::parse("").unwrap().ops.banner, None);
        assert_eq!(config::parse("").unwrap().ops.thumbnail, None);
        let banner = format!("{}/srv/skin/banner.png", config::tests::PATH_PREFIX);
        let c = config::parse(&format!(
            "[ops]\nbanner = \"{banner}\"\nthumbnail = \"~/skin/thumb.jpg\"\n",
        ))
        .unwrap();
        assert_eq!(c.ops.banner.as_deref(), Some(Path::new(&banner)));
        assert_eq!(
            c.ops.thumbnail.as_deref(),
            Some(Path::new("~/skin/thumb.jpg"))
        );
        for bad in ["banner", "thumbnail"] {
            let errors =
                config::parse(&format!("[ops]\n{bad} = \"skin/{bad}.png\"\n")).unwrap_err();
            assert!(
                errors
                    .iter()
                    .any(|e| e.path == format!("ops.{bad}") && e.message.contains("absolute path")),
                "{errors:?}"
            );
            let errors = config::parse(&format!("[ops]\n{bad} = \"\"\n")).unwrap_err();
            assert!(errors.iter().any(|e| e.path == format!("ops.{bad}")));
            let errors = config::parse(&format!("[ops]\n{bad} = 3\n")).unwrap_err();
            assert!(errors.iter().any(|e| e.path == format!("ops.{bad}")));
        }
    }
}
