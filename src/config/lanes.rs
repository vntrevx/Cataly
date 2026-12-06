//! Defaults for opening work sessions. Retired keys remain accepted and ignored.

use std::path::PathBuf;

use super::{ConfigError, Section, WORK_SECTION};
use crate::omp::tools::Eval;
use crate::omp::transcript::model_selector;

/// The removed oversight's keys under `[work.oversight]`, kept accepted after its removal.
const OVERSIGHT_RETIRED: [&str; 8] = [
    "enabled",
    "first_reminder",
    "second_reminder",
    "stall",
    "busy",
    "quiet",
    "sweep",
    "thread_quiet",
];

/// Removed lane settings that remain accepted for older config files.
const LANES_RETIRED: [&str; 7] = [
    "max",
    "start_budget",
    "ceiling_minutes",
    "ceiling_tokens",
    "ceiling_cost",
    "identities",
    "objection",
];

/// `[work]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaneSettings {
    pub(crate) model: Option<String>,
    pub(crate) cwd: Option<PathBuf>,
    /// Add the owner to a lane thread the hub creates (OJ-28).
    pub(crate) thread_member: bool,
    /// Send non-urgent notices to the owner as well as keeping them in the event log. Urgent
    /// notices always reach the owner, in the lane's room (else the owner's home room).
    pub(crate) owner_alerts: bool,
    /// The 0.2.10 settings that kept lane text out of its threads (`post_kinds = []` or
    /// `post_raw = false`), by path. Ignored: the text posts unless the thread is Cataly's
    /// (`[cataly] work_threads = "cataly"`); `config check` says so.
    pub(crate) quiet_posts: Vec<String>,
    /// The lanes' eval setting (`ask` by default, or `allow`, `deny`); generic subagents inherit it,
    /// look-only lanes deny.
    pub(crate) eval: Eval,
}

impl Default for LaneSettings {
    fn default() -> Self {
        Self {
            model: None,
            cwd: None,
            thread_member: true,
            owner_alerts: true,
            quiet_posts: Vec::new(),
            eval: Eval::Ask,
        }
    }
}

pub(super) fn parse(
    errors: &mut Vec<ConfigError>,
    root: &mut Section<'_>,
    lanes: &mut LaneSettings,
    retired: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let Some(mut s) = root
        .aliased_key(errors, warnings, WORK_SECTION)
        .and_then(|key| root.table(errors, key))
    else {
        return;
    };
    if let Some(m) = s.string(errors, "model") {
        if model_selector(m) {
            lanes.model = Some(m.to_string());
        } else {
            errors.push(s.error("model", "expected provider/id"));
        }
    }
    if let Some(cwd) = s.string(errors, "cwd") {
        if std::path::Path::new(cwd).is_absolute() {
            lanes.cwd = Some(PathBuf::from(cwd));
        } else {
            errors.push(s.error("cwd", "must be an absolute path"));
        }
    }
    for key in LANES_RETIRED {
        s.retired(key, retired);
    }
    // 0.2.10 could keep lane text out of its threads with an empty `post_kinds` or
    // `post_raw = false`; the text now always posts, so such a value is named apart. Any other
    // value is only retired.
    for key in ["post_kinds", "post_raw"] {
        let Some(value) = s.get(key) else {
            continue;
        };
        let quiet = match key {
            "post_kinds" => value.as_array().is_some_and(Vec::is_empty),
            _ => value.as_bool() == Some(false),
        };
        if quiet {
            lanes.quiet_posts.push(s.child(key));
        } else {
            retired.push(s.child(key));
        }
    }
    if let Some(member) = s.bool(errors, "thread_member") {
        lanes.thread_member = member;
    }
    if let Some(owner) = s.bool(errors, "owner_alerts") {
        lanes.owner_alerts = owner;
    }
    lanes.eval = super::session::eval(errors, &mut s);
    if let Some(mut o) = s.table(errors, "oversight") {
        for key in OVERSIGHT_RETIRED {
            o.retired(key, retired);
        }
        o.finish(errors);
    }
    s.retired("shell", retired);
    s.finish(errors);
}

#[cfg(test)]
mod tests {
    /// A 0.2.10 setting that kept lane text out of threads is named apart; other old values are
    /// only retired.
    #[test]
    fn quiet_0_2_10_post_settings_are_named_apart() {
        let lanes = |text: &str| crate::config::parse(text).unwrap();
        assert_eq!(lanes("").lanes.quiet_posts, Vec::<String>::new());
        for quiet in ["post_kinds = []", "post_raw = false"] {
            let c = lanes(&format!("[lanes]\n{quiet}\n"));
            assert_eq!(c.lanes.quiet_posts.len(), 1, "{quiet}");
            assert!(c.retired.is_empty(), "{quiet}");
        }
        let other = lanes("[lanes]\npost_kinds = [\"progress\"]\npost_raw = true\n");
        assert_eq!(other.lanes.quiet_posts, Vec::<String>::new());
        assert_eq!(other.retired, ["lanes.post_kinds", "lanes.post_raw"]);
    }

    #[test]
    fn lanes_section_parses_and_names_errors() {
        let config = crate::config::parse(
            "[lanes]\nmodel = \"p/m\"\nceiling_cost = 1.5\nobjection = 0\npost_kinds = [\"obsolete\"]\npost_raw = \"obsolete\"\n\
             [lanes.oversight]\nenabled = false\nfirst_reminder = \"1s\"\nstall = \"4s\"\nthread_quiet = 3\n\
             [lanes.shell]\ndeny = [\"git push\"]\n[[lanes.shell.allow]]\nlanes = \"web-*\"\npatterns = [\"git push origin x\"]\n",
        )
        .unwrap();
        assert_eq!(config.lanes.model.as_deref(), Some("p/m"));
        assert_eq!(
            config.retired,
            [
                "lanes.ceiling_cost",
                "lanes.objection",
                "lanes.post_kinds",
                "lanes.post_raw",
                "lanes.oversight.enabled",
                "lanes.oversight.first_reminder",
                "lanes.oversight.stall",
                "lanes.oversight.thread_quiet",
                "lanes.shell"
            ]
        );
        assert_eq!(config.lanes.eval, crate::omp::tools::Eval::Ask);
        let deny = crate::config::parse("[lanes]\neval = \"deny\"\n").unwrap();
        assert_eq!(deny.lanes.eval, crate::omp::tools::Eval::Deny);
        // Each role's setting stands alone.
        let allow = crate::config::parse(
            "[cataly]\nmodel = \"p/m\"\neval = \"deny\"\n[work]\neval = \"allow\"\n",
        )
        .unwrap();
        assert_eq!(allow.lanes.eval, crate::omp::tools::Eval::Allow);
        assert_eq!(allow.lead.unwrap().eval, crate::omp::tools::Eval::Deny);
        let errors = crate::config::parse(
            "[lanes]\nmodel = \"bad\"\nceiling_cost = -1\nbogus = 1\neval = \"yes\"\n[lanes.oversight]\nnudge = \"1m\"\n[lanes.shell]\ndeny = [\"(\"]\n",
        )
        .unwrap_err();
        let paths: Vec<&str> = errors.iter().map(|e| e.path.as_str()).collect();
        for p in [
            "lanes.model",
            "lanes.bogus",
            "lanes.eval",
            "lanes.oversight.nudge",
        ] {
            assert!(paths.contains(&p), "{p}: {paths:?}");
        }
        // A retired key is ignored, even with a value it once refused.
        assert!(!paths.contains(&"lanes.ceiling_cost"), "{paths:?}");
    }

    #[test]
    fn owner_alerts_default_on_and_can_be_turned_off() {
        assert!(crate::config::parse("").unwrap().lanes.owner_alerts);
        let off = crate::config::parse("[lanes]\nowner_alerts = false\n").unwrap();
        assert!(!off.lanes.owner_alerts);
        let errors = crate::config::parse("[lanes]\nowner_alerts = \"no\"\n").unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.path == "lanes.owner_alerts" && e.message == "expected true or false"),
            "{errors:?}"
        );
    }
}
