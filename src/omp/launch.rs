//! The hosted OMP launch (DESIGN 4.2; HOST req. 17-22): the command line built from structured
//! config, the child environment allow-list and the settings overlay.
//!
//! Owner-only overlays pin each saved-reset auto-redeem key to `no` (OJ-13; see [`NO_REDEEM`]).
//! OMP owns question deadlines and goals. The bridge defaults RPC continuation only for
//! unconfigured work. Hosted fallback excludes usage limits and never enables a disabled chain.
//! Approvals also follow the owner's OMP settings: no approval mode and no shell patterns are set
//! here (decision 19, DESIGN 12.2 A13). Every hidden tool comes from the policy table
//! ([`tools::STOCK`]). By default OMP decides eval availability per kernel and owns approvals.
//! Explicit `on` and `ask` turn both kernels on; `ask` also requires approval for every call.
//! `deny` and look-only work disable both kernels, deny eval and hide the archive prelude.
//! OMP ranks a setting's own environment variable (`PI_PY`, `PI_JS`)
//! above `--config` and fills an unset one from `.env` files. Launches therefore set only variables
//! bound to overrides in the named overlay, last in the environment ([`policy_env`], [`tools::ENV`]).
//! Normal sessions keep the OMP profile's memory settings unless the owner selects
//! `mnemopi` or `off` through `[sessions] memory_backend`. The look-only
//! tool policy still turns memory off. An explicitly opted-in lead instead writes to a separate
//! private lexical store; ordinary OMP profile and embedding settings are untouched.
//! JSON is valid YAML, so the overlay is written as JSON.

pub(crate) mod analyzer;

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::tools::{self, Eval, Role};
use crate::config::session::MemoryBackend;
use crate::sys::fs::{FsError, check_private_dir, ensure_private_dir, write_atomic};

/// Fresh session in a known directory, or an exact resume of a session file (HOST req. 9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Fresh(PathBuf),
    Resume(PathBuf),
}

/// One hosted OMP launch.
#[derive(Debug, Clone)]
pub(crate) struct Launch<'a> {
    pub(crate) exe: &'a Path,
    /// `provider/id`.
    pub(crate) model: &'a str,
    pub(crate) thinking: Option<&'a str>,
    pub(crate) target: &'a Target,
    pub(crate) overlay: &'a Path,
    /// Role instructions file (`--append-system-prompt`).
    pub(crate) instructions: Option<&'a Path>,
    /// The verified managed extension directory, when selected for this process.
    pub(crate) superkit: Option<&'a Path>,
    /// Owner-approved extra flags, already validated by the config.
    pub(crate) extra: &'a [String],
    /// Tool policy role; transport does not alter the policy.
    pub(crate) role: Role,
}

impl Launch<'_> {
    /// The argument vector: the executable, the owner's extra flags, then the flags the hub always
    /// sets, so a later hub flag wins over anything before it.
    pub(crate) fn argv(&self) -> Vec<String> {
        self.build(true)
    }

    /// The terminal runtime's argument vector: the same flags without the rpc-ui mode, so OMP runs
    /// its TUI (HOST req. 93).
    pub(crate) fn tui_argv(&self) -> Vec<String> {
        self.build(false)
    }

    fn build(&self, rpc: bool) -> Vec<String> {
        let mut argv = vec![self.exe.display().to_string()];
        argv.extend(self.extra.iter().cloned());
        if rpc {
            argv.extend(["--mode", "rpc-ui"].map(String::from));
        }
        // Keep the cwd picked by the hub even when it is home. OMP would otherwise move
        // before writing the session header, leaving the recorded cwd wrong for exact resume.
        argv.push("--allow-home".into());
        argv.extend([
            format!("--config={}", self.overlay.display()),
            format!("--model={}", self.model),
        ]);
        if let Some(level) = self.thinking {
            argv.push(format!("--thinking={level}"));
        }
        match self.target {
            Target::Fresh(dir) => argv.push(format!("--session-dir={}", dir.display())),
            Target::Resume(file) => argv.push(format!("--resume={}", file.display())),
        }
        if let Some(file) = self.instructions {
            argv.push(format!("--append-system-prompt={}", file.display()));
        }
        if let Some(directory) = self.superkit.filter(|_| self.role != Role::LookOnly) {
            argv.extend(["-e".into(), directory.display().to_string()]);
        }
        if let Some(tools) = tools::selection(self.role) {
            argv.push(format!("--tools={tools}"));
        }
        argv
    }
}

/// A prompt hint for the bridge, not permission to invoke a workflow or change the setting.
pub(crate) fn superkit_pin(loaded: bool) -> (&'static str, String) {
    (
        "CATALY_MANAGED_SUPERKIT",
        if loaded { "on" } else { "off" }.into(),
    )
}

/// The child environment beyond the runner's pass-through list (HOST req. 21-22): the probe's
/// variables (notifications off, profile overrides), the owner's listed provider credentials that the
/// hub itself has, the hub socket, the single-use launch token and, last, the overlay's policy pins
/// ([`policy_env`]), which a listed credential of the same name never replaces. Never a relay token
/// or a Cataly secret; nothing secret goes into argv.
pub(crate) fn session_env(
    credentials: &[String],
    socket: &Path,
    token: &str,
    pins: Vec<(&'static str, String)>,
) -> Vec<(String, String)> {
    #[cfg(windows)]
    let pins = {
        let mut pins = pins;
        if let Ok(exe) = std::env::current_exe() {
            pins.push(("CATALY_BRIDGE_EXE", exe.display().to_string()));
        }
        pins
    };
    session_env_with(credentials, socket, token, pins, |name| {
        std::env::var(name).ok()
    })
}

/// [`session_env`] with the hub's own variables read through `lookup`, so tests can supply a
/// hostile value for a pinned name.
pub(crate) fn session_env_with(
    credentials: &[String],
    socket: &Path,
    token: &str,
    pins: Vec<(&'static str, String)>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = super::child_env()
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    for name in credentials {
        if pins.iter().any(|(pinned, _)| pinned == name) {
            continue;
        }
        if let Some(value) = lookup(name) {
            env.push((name.clone(), value));
        }
    }
    env.push(("CATALY_SOCKET".into(), socket.display().to_string()));
    env.push(("CATALY_LAUNCH".into(), token.to_string()));
    env.extend(pins.into_iter().map(|(k, v)| (k.to_string(), v)));
    env
}

/// The settings and bridge policy pins of the overlay file a launch names, read from that file so
/// they always agree with it after a config reload. A missing, unreadable or incomplete overlay
/// refuses the launch.
pub(crate) fn policy_env(overlay: &Path) -> Result<Vec<(&'static str, String)>, String> {
    let bytes = std::fs::read(overlay).map_err(|e| format!("{}: {e}", overlay.display()))?;
    pins(overlay, &bytes)
        .ok_or_else(|| format!("{}: not a complete hosted overlay", overlay.display()))
}

/// Each override's [`tools::ENV`] bindings and the lead's sink markers, or `None`.
pub(crate) fn pins(path: &Path, overlay: &[u8]) -> Option<Vec<(&'static str, String)>> {
    let Ok(Value::Object(root)) = serde_json::from_slice(overlay) else {
        return None;
    };
    let retry = root.get("retry")?;
    if retry.get("fallbackOn")?.as_str()? != "except-usage-limit"
        || retry.get("usageAwareFallback")?.as_bool()?
        || retry.get("modelFallback").is_some_and(|v| v != false)
    {
        return None;
    }
    for (section, key) in NO_REDEEM {
        if root.get(section)?.get(key)? != "no" {
            return None;
        }
    }
    let state = path.parent()?;
    let is_role = |role| {
        let normal = overlay_path(state, role);
        path == normal || path == normal.with_extension(NO_FALLBACK)
    };
    let stock = tools::env(&root, is_role(Role::LookOnly))?;
    let (enabled, database) = match root.get("mnemopi") {
        None => ("off", ""),
        Some(settings) => {
            let database = settings.get("dbPath")?.as_str()?;
            let db = Path::new(database);
            let directory = db.parent()?;
            if !is_role(Role::Lead)
                || !db.is_absolute()
                || !db.ends_with(Path::new(WORKER_MEMORY_DIR).join("mnemopi.db"))
                || root.get("memory")?.get("backend")?.as_str()? != "mnemopi"
                || *settings != worker_memory_settings(database)
                || check_private_dir(directory).is_err()
                || directory
                    .canonicalize()
                    .ok()?
                    .starts_with(state.canonicalize().ok()?)
            {
                return None;
            }
            ("on", database)
        }
    };
    let mut pins = vec![
        ("CATALY_WORKER_MEMORY_SINK", enabled.into()),
        ("CATALY_WORKER_MEMORY_DB", database.into()),
    ];
    pins.extend(stock);
    Some(pins)
}

const WORKER_MEMORY_DIR: &str = "cataly-worker-memory";

/// Prepare a private sink next to the installed bridge's OMP profile data, not in Cataly home
/// backups. No profile file is written and the ordinary Mnemopi store is not opened.
pub(crate) fn prepare_worker_memory_db(state: &Path) -> Result<PathBuf, String> {
    let link = super::extension::link()?;
    let agent = link
        .parent()
        .and_then(Path::parent)
        .ok_or("OMP's bridge link has no agent directory")?;
    worker_memory_db_in(state, agent)
}

fn worker_memory_db_in(state: &Path, agent: &Path) -> Result<PathBuf, String> {
    let canonical = |path: &Path| {
        path.canonicalize()
            .map_err(|e| format!("{}: {e}", path.display()))
    };
    let directory = canonical(agent)?.join(WORKER_MEMORY_DIR);
    if directory.starts_with(canonical(state)?) {
        return Err("the worker memory store must be outside Cataly's state folder".into());
    }
    let db = directory.join("mnemopi.db");
    if db.to_str().is_none() {
        return Err("the worker memory store path must be UTF-8".into());
    }
    ensure_private_dir(&directory).map_err(|e| e.to_string())?;
    Ok(db)
}

fn worker_memory_settings(database: &str) -> Value {
    json!({
        "dbPath": database,
        "scoping": "per-project",
        "noEmbeddings": true,
        "llmMode": "none",
    })
}

/// The overlay file of a session kind in the state directory.
pub(crate) fn overlay_path(state: &Path, role: Role) -> PathBuf {
    state.join(match role {
        Role::Lead => "omp-overlay.yml",
        Role::Lane | Role::Subagent => "omp-overlay-lane.yml",
        Role::LookOnly => "omp-overlay-look-only.yml",
    })
}

const NO_FALLBACK: &str = "no-fallback.yml";

/// Resolve the owner's trigger before `--config` masks it. The project can differ for each
/// launch, including concurrent lanes on one worker. Never rewrite an overlay in use.
pub(crate) async fn session_overlay(
    state: &Path,
    role: Role,
    omp: &Path,
    cwd: &Path,
    worker: Option<(
        &crate::worker::link::Link,
        Option<&crate::worker::WorkspaceIdentity>,
    )>,
) -> PathBuf {
    use super::usage::{ReadHost, run_read};

    let mut path = overlay_path(state, role);
    let host = match worker {
        Some((link, identity)) => ReadHost::Worker(link, identity),
        None => ReadHost::Place(&crate::worker::Place::Local),
    };
    let done = run_read(
        omp,
        host,
        Some(cwd),
        &["config", "get", "retry.fallbackOn", "--json"],
        std::time::Duration::from_secs(2),
    )
    .await;
    if !done.is_ok_and(|d| d.success() && !d.truncated && permits_fallback(&d.stdout)) {
        path.set_extension(NO_FALLBACK);
    }
    path
}

/// Unknown keys, wrappers without `config get`, and usage-only profiles must not gain a
/// non-quota fallback. `retry.modelFallback` itself remains OMP's setting, never forced on.
fn permits_fallback(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes).is_ok_and(|v| {
        v.get("key").and_then(Value::as_str) == Some("retry.fallbackOn")
            && matches!(
                v.get("value").and_then(Value::as_str),
                Some("any" | "except-usage-limit")
            )
    })
}

/// Every saved-reset auto-redeem key of OMP 19.1.1 (`unset | yes | no`, default `unset`), one per
/// provider and reset window. They replaced `codexResets.autoRedeem`, which OMP migrates into the two
/// Codex keys only; without the Claude keys here, an owner's global `yes` would spend saved Claude
/// resets silently in every hosted session. Each is pinned to `no` (DESIGN 9.2).
pub(crate) const NO_REDEEM: [(&str, &str); 5] = [
    ("codexResets", "autoRedeem5h"),
    ("codexResets", "autoRedeemWeekly"),
    ("claudeResets", "autoRedeem5h"),
    ("claudeResets", "autoRedeemWeekly"),
    ("claudeResets", "autoRedeemFable"),
];

/// The role's overlay. Goal continuation is explicit; every hidden capability comes from the table.
pub(crate) fn overlay(
    retry: Option<&Value>,
    role: Role,
    eval: Eval,
    memory: MemoryBackend,
) -> Value {
    let mut root = Map::new();
    // A private server still indexes the whole workspace in every concurrent session.
    // Only an explicit LSP request should start one, not opening a lane or saving a file.
    root.insert(
        "lsp".into(),
        json!({
            "shared": false,
            "lazy": true,
            "diagnosticsOnWrite": false,
            "diagnosticsOnEdit": false,
            "formatOnWrite": false,
        }),
    );
    for (section, key) in NO_REDEEM {
        if let Value::Object(keys) = root
            .entry(section)
            .or_insert_with(|| Value::Object(Map::new()))
        {
            keys.insert(key.into(), json!("no"));
        }
    }
    let mut retry = retry
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    retry.insert("fallbackOn".into(), json!("except-usage-limit"));
    // The pre-turn usage reserve check is independent of failure-triggered fallback.
    retry.insert("usageAwareFallback".into(), json!(false));
    root.insert("retry".into(), Value::Object(retry));
    let backend = match memory {
        MemoryBackend::Mnemopi => Some("mnemopi"),
        MemoryBackend::Off => Some("off"),
        MemoryBackend::Omp => None,
    };
    if let Some(backend) = backend {
        root.insert("memory".into(), json!({ "backend": backend }));
    }
    // Role policy is applied last: look-only work must keep memory off.
    tools::apply(&mut root, role, eval);
    Value::Object(root)
}

/// Publish both profiles once (0600, atomic per file) before a launch can select either one.
pub(crate) fn write_overlay(
    state: &Path,
    retry: Option<&Value>,
    role: Role,
    eval: Eval,
    memory: MemoryBackend,
    worker_memory_db: Option<&Path>,
) -> Result<PathBuf, FsError> {
    let path = overlay_path(state, role);
    let mut settings = overlay(retry, role, eval, memory);
    if let Some(database) = worker_memory_db
        && let Value::Object(root) = &mut settings
    {
        root.insert(
            "mnemopi".into(),
            worker_memory_settings(&database.to_string_lossy()),
        );
    }
    write_atomic(&path, settings.to_string().as_bytes())?;
    if let Some(Value::Object(policy)) = settings.get_mut("retry") {
        policy.insert("modelFallback".into(), json!(false));
        write_atomic(
            &path.with_extension(NO_FALLBACK),
            settings.to_string().as_bytes(),
        )?;
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::omp::tools::Class;

    #[test]
    fn argv_puts_hub_flags_last() {
        let target = Target::Resume(PathBuf::from("/s/a.jsonl"));
        let extra = vec!["--no-skills".to_string()];
        let launch = Launch {
            exe: Path::new("/bin/omp"),
            model: "p/m",
            thinking: Some("low"),
            target: &target,
            overlay: Path::new("/o.yml"),
            instructions: Some(Path::new("/lead.md")),
            superkit: None,
            extra: &extra,
            role: Role::Lead,
        };
        assert_eq!(
            launch.argv(),
            [
                "/bin/omp",
                "--no-skills",
                "--mode",
                "rpc-ui",
                "--allow-home",
                "--config=/o.yml",
                "--model=p/m",
                "--thinking=low",
                "--resume=/s/a.jsonl",
                "--append-system-prompt=/lead.md"
            ]
        );
    }

    #[test]
    fn managed_superkit_is_explicit_and_never_offered_to_look_only() {
        let target = Target::Fresh("/sessions".into());
        let extra = ["-e".to_string(), "/owner/extensions".to_string()];
        let mut launch = Launch {
            exe: Path::new("/bin/omp"),
            model: "p/m",
            thinking: None,
            target: &target,
            overlay: Path::new("/overlay.yml"),
            instructions: None,
            superkit: Some(Path::new("/managed/superkit runtime")),
            extra: &extra,
            role: Role::Lane,
        };
        let additions = |argv: Vec<String>| {
            argv.windows(2)
                .filter(|pair| pair.first().is_some_and(|flag| flag == "-e"))
                .map(<[String]>::to_vec)
                .collect::<Vec<_>>()
        };
        let enabled = [
            ["-e", "/owner/extensions"],
            ["-e", "/managed/superkit runtime"],
        ];
        assert_eq!(additions(launch.argv()), enabled);
        assert_eq!(additions(launch.tui_argv()), enabled);

        launch.superkit = None;
        let owner_extensions = [["-e", "/owner/extensions"]];
        assert_eq!(additions(launch.argv()), owner_extensions);

        launch.superkit = Some(Path::new("/managed/superkit runtime"));
        launch.role = Role::LookOnly;
        assert_eq!(additions(launch.argv()), owner_extensions);
    }

    /// The pins a launch reads from this overlay.
    fn pinned(o: &Value) -> Vec<(&'static str, String)> {
        pins(
            Path::new("/state/omp-overlay.yml"),
            o.to_string().as_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn overlay_pins_safety() {
        let plain = overlay(None, Role::Lead, Eval::Deny, MemoryBackend::default());
        assert!(plain.get("goal").is_none());
        for role in ROLES {
            let o = overlay(None, role, Eval::On, MemoryBackend::default());
            assert!(o["tools"]["approval"].get("goal").is_none());
            assert!(o.get("goal").is_none());
            if role == Role::LookOnly {
                assert_eq!(o["autolearn"]["enabled"], false);
                for name in ["learn", "manage_skill"] {
                    assert_eq!(o["tools"]["approval"][name], "deny", "{name}");
                }
            } else {
                assert!(o.get("autolearn").is_none(), "{role:?}");
                for name in ["learn", "manage_skill"] {
                    assert!(
                        o["tools"]["approval"].get(name).is_none(),
                        "{name} {role:?}"
                    );
                }
            }
        }
        assert!(plain.get("ask").is_none());
        for (section, key) in [
            ("codexResets", "autoRedeem5h"),
            ("codexResets", "autoRedeemWeekly"),
            ("claudeResets", "autoRedeem5h"),
            ("claudeResets", "autoRedeemWeekly"),
            ("claudeResets", "autoRedeemFable"),
        ] {
            assert_eq!(plain[section][key], "no", "{section}.{key}");
        }
        assert!(
            plain["codexResets"].get("autoRedeem").is_none(),
            "the replaced key is gone"
        );
        let env = session_env(
            &["CATALY_NOT_SET_ANYWHERE".into()],
            Path::new("/s.sock"),
            "t",
            pinned(&plain),
        );
        assert!(
            env.iter()
                .any(|(k, v)| k == "PI_NOTIFICATIONS" && v == "off")
        );
        assert!(env.iter().any(|(k, _)| k == "CATALY_LAUNCH"));
        assert!(!env.iter().any(|(k, _)| k == "CATALY_NOT_SET_ANYWHERE"));
    }

    #[test]
    /// #300: with `eval = "deny"` hiding and denial must agree for every role, without forcing
    /// offered tools on.
    fn overlay_disables_and_denies_eval_in_every_session_with_deny() {
        for role in ROLES {
            let o = overlay(None, role, Eval::Deny, MemoryBackend::default());
            assert_eq!(o["eval"], json!({ "py": false, "js": false }), "{role:?}");
            assert_eq!(o["tools"]["approval"]["eval"], "deny", "{role:?}");
            for tool in tools::STOCK
                .iter()
                .filter(|t| t.class(role) == Class::Offered)
            {
                assert!(
                    o["tools"]["approval"].get(tool.name).is_none(),
                    "{} {role:?}",
                    tool.name
                );
            }
            assert!(o.get("debug").is_none());
            let lsp = &o["lsp"];
            assert!(lsp.get("enabled").is_none(), "{role:?}");
            assert_eq!(lsp["shared"], false, "{role:?}");
            assert_eq!(lsp["lazy"], true, "{role:?}");
        }
    }

    #[test]
    fn default_eval_leaves_both_kernels_and_approval_to_omp_except_in_look_only_work() {
        for role in ROLES {
            let o = overlay(None, role, Eval::default(), MemoryBackend::Omp);
            if role == Role::LookOnly {
                assert_eq!(o, overlay(None, role, Eval::Deny, MemoryBackend::Omp));
                continue;
            }
            assert!(o.get("eval").is_none(), "{role:?}");
            assert!(o.get("archive").is_none(), "{role:?}");
            assert!(o["tools"]["approval"].get("eval").is_none(), "{role:?}");
            assert_eq!(
                pinned(&o),
                [
                    ("CATALY_WORKER_MEMORY_SINK", "off".into()),
                    ("CATALY_WORKER_MEMORY_DB", String::new()),
                ],
                "{role:?}"
            );
        }
    }

    #[test]
    fn launch_refuses_incomplete_overrides_and_unprotected_look_only_profiles() {
        let state = Path::new("/state");
        let lane = overlay_path(state, Role::Lane);
        let look = overlay_path(state, Role::LookOnly);
        for eval in [Eval::Omp, Eval::On, Eval::Ask] {
            let o = overlay(None, Role::Lane, eval, MemoryBackend::Omp).to_string();
            assert!(pins(&look, o.as_bytes()).is_none());
            assert!(pins(&look.with_extension(NO_FALLBACK), o.as_bytes()).is_none());
        }
        for eval in [Eval::Deny, Eval::Ask, Eval::On] {
            let mut o = overlay(None, Role::Lane, eval, MemoryBackend::Omp);
            o["eval"].as_object_mut().unwrap().remove("js");
            assert!(pins(&lane, o.to_string().as_bytes()).is_none());
            o["eval"]["js"] = json!(eval == Eval::Deny);
            assert!(pins(&lane, o.to_string().as_bytes()).is_none());
            if eval != Eval::On {
                o.as_object_mut().unwrap().remove("eval");
                assert!(pins(&lane, o.to_string().as_bytes()).is_none());
            }
        }
        let mut o = overlay(None, Role::Lane, Eval::Omp, MemoryBackend::Omp);
        o.as_object_mut().unwrap().remove("claudeResets");
        assert!(pins(&lane, o.to_string().as_bytes()).is_none());
    }

    #[test]
    /// `on` and `ask` offer eval with both kernels on and change nothing else; `on` leaves its
    /// approval to the owner's OMP settings, `ask` asks for every call. Neither reaches a look-only
    /// lane, and no setting ever approves a call.
    fn offered_eval_turns_both_kernels_on_except_in_look_only_lanes() {
        for (eval, approval) in [(Eval::On, None), (Eval::Ask, Some("prompt"))] {
            for role in ROLES {
                let denied = overlay(None, role, Eval::Deny, MemoryBackend::default());
                let mut offered = overlay(None, role, eval, MemoryBackend::default());
                if role == Role::LookOnly {
                    assert_eq!(offered, denied, "a look-only lane keeps eval denied");
                    assert_eq!(
                        pinned(&offered),
                        [
                            ("CATALY_WORKER_MEMORY_SINK", "off".into()),
                            ("CATALY_WORKER_MEMORY_DB", String::new()),
                            ("PI_PY", "0".into()),
                            ("PI_JS", "0".into()),
                        ]
                    );
                    continue;
                }
                assert_eq!(
                    offered["eval"],
                    json!({ "py": true, "js": true }),
                    "{role:?}"
                );
                assert!(offered.get("archive").is_none(), "{role:?}");
                assert_eq!(denied["archive"]["enabled"], false, "{role:?}");
                assert_eq!(
                    offered["tools"]["approval"]["eval"].as_str(),
                    approval,
                    "{eval:?} {role:?}"
                );
                assert_eq!(
                    pinned(&offered),
                    [
                        ("CATALY_WORKER_MEMORY_SINK", "off".into()),
                        ("CATALY_WORKER_MEMORY_DB", String::new()),
                        ("PI_PY", "1".into()),
                        ("PI_JS", "1".into()),
                    ],
                    "{eval:?} {role:?}"
                );
                // Every other setting and approval stays as the default renders it.
                offered["eval"] = denied["eval"].clone();
                offered["archive"] = denied["archive"].clone();
                offered["tools"]["approval"]["eval"] = json!("deny");
                assert_eq!(offered, denied, "{eval:?} {role:?}");
            }
        }
        for eval in [Eval::Omp, Eval::Deny, Eval::Ask, Eval::On] {
            for role in ROLES {
                let o = overlay(None, role, eval, MemoryBackend::default());
                if let Some(approvals) = o["tools"]["approval"].as_object() {
                    assert!(
                        approvals.values().all(|v| v == "deny" || v == "prompt"),
                        "nothing is approved by Cataly: {eval:?} {role:?} {approvals:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn fallback_never_enables_a_disabled_profile_or_bypasses_quota() {
        for text in [
            "",
            "[fallback]",
            "[fallback]\non = 'any'",
            "[fallback]\non = 'except-usage-limit'",
            "[fallback]\non = 'usage-limit'\n[fallback.chains]\ndefault = ['p/backup']",
        ] {
            let retry = crate::config::parse(text).unwrap().omp.retry;
            for role in ROLES {
                let o = overlay(retry.as_ref(), role, Eval::On, MemoryBackend::default());
                let settings = &o["retry"];
                assert_eq!(settings["fallbackOn"], "except-usage-limit");
                assert_eq!(settings["usageAwareFallback"], false);
                if text.contains("chains") {
                    assert_eq!(settings["modelFallback"], false);
                    assert_eq!(settings["fallbackChains"]["default"], json!(["p/backup"]));
                } else {
                    assert!(settings.get("modelFallback").is_none());
                    assert!(settings.get("fallbackChains").is_none());
                }
            }
        }
    }

    #[test]
    fn usage_only_or_unreadable_profiles_never_gain_non_quota_fallback() {
        for (on, permitted) in [
            ("any", true),
            ("except-usage-limit", true),
            ("usage-limit", false),
            ("unknown", false),
        ] {
            let bytes = json!({"key": "retry.fallbackOn", "value": on}).to_string();
            assert_eq!(permits_fallback(bytes.as_bytes()), permitted);
        }
        assert!(!permits_fallback(br#"{"key":"other","value":"any"}"#));
        assert!(!permits_fallback(b"not a settings response"));
    }

    #[tokio::test]
    async fn unavailable_config_reader_keeps_the_session_but_disables_fallback() {
        let state = crate::sys::fs::tests::scratch("fallback-profile");
        let absent = state.join("no-such-wrapper");
        for role in [Role::Lead, Role::Lane, Role::LookOnly] {
            let normal =
                write_overlay(&state, None, role, Eval::Omp, MemoryBackend::Omp, None).unwrap();
            let selected = session_overlay(&state, role, &absent, &state, None).await;
            let settings: Value =
                serde_json::from_slice(&std::fs::read(&selected).unwrap()).unwrap();
            assert_eq!(settings["retry"]["modelFallback"], false);
            assert_eq!(policy_env(&selected).unwrap(), policy_env(&normal).unwrap());
            let mut original: Value =
                serde_json::from_slice(&std::fs::read(normal).unwrap()).unwrap();
            assert!(original["retry"].get("modelFallback").is_none());
            original["retry"]["modelFallback"] = json!(false);
            assert_eq!(settings, original);
        }
    }

    #[test]
    fn approvals_are_left_to_the_owners_omp_settings() {
        for eval in [Eval::Omp, Eval::Deny, Eval::Ask, Eval::On] {
            for role in [Role::Lead, Role::Lane] {
                let o = overlay(None, role, eval, MemoryBackend::default());
                assert!(o.get("bash").is_none(), "no shell patterns, {role:?}");
                assert!(o["tools"].get("approvalMode").is_none(), "{role:?}");
            }
        }
    }

    const ROLES: [Role; 4] = [Role::Lead, Role::Lane, Role::Subagent, Role::LookOnly];

    #[test]
    fn worker_memory_sink_uses_a_private_store_only_in_the_opted_in_lead() {
        let root = crate::sys::fs::tests::scratch("worker-memory-sink");
        let state = root.join("state");
        let agent = root.join("agent");
        ensure_private_dir(&state).unwrap();
        ensure_private_dir(&agent).unwrap();
        let db = worker_memory_db_in(&state, &agent).unwrap();
        assert_eq!(
            db.parent().unwrap().canonicalize().unwrap(),
            agent.join(WORKER_MEMORY_DIR).canonicalize().unwrap()
        );
        assert_eq!(db.file_name().unwrap(), "mnemopi.db");
        assert!(check_private_dir(db.parent().unwrap()).is_ok());
        let write = |role, sink| {
            write_overlay(&state, None, role, Eval::Deny, MemoryBackend::Mnemopi, sink).unwrap()
        };
        let path = write(Role::Lead, Some(db.as_path()));
        let bytes = std::fs::read(&path).unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["mnemopi"]["scoping"], "per-project");
        assert_eq!(value["mnemopi"]["noEmbeddings"], true);
        assert_eq!(value["mnemopi"]["llmMode"], "none");
        assert!(value["mnemopi"].get("embeddingApiUrl").is_none());
        let env = session_env(
            &[],
            Path::new("/hub.sock"),
            "token",
            policy_env(&path).unwrap(),
        );
        assert!(env.contains(&("CATALY_WORKER_MEMORY_SINK".into(), "on".into())));
        assert!(env.contains(&("CATALY_WORKER_MEMORY_DB".into(), db.display().to_string())));
        assert_eq!(
            policy_env(&path.with_extension(NO_FALLBACK)).unwrap(),
            policy_env(&path).unwrap()
        );
        assert!(pins(&overlay_path(&state, Role::Lane), &bytes).is_none());
        let mut not_lexical = value;
        not_lexical["mnemopi"]["noEmbeddings"] = json!(false);
        assert!(pins(&path, not_lexical.to_string().as_bytes()).is_none());

        let path = write(Role::Lead, None);
        let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(
            value.get("mnemopi").is_none(),
            "use the profile's normal store"
        );
        let env = session_env(
            &[],
            Path::new("/hub.sock"),
            "token",
            policy_env(&path).unwrap(),
        );
        assert!(env.contains(&("CATALY_WORKER_MEMORY_SINK".into(), "off".into())));
        assert!(env.contains(&("CATALY_WORKER_MEMORY_DB".into(), String::new())));
    }

    #[test]
    fn worker_memory_sink_refuses_state_containment_and_symlink_directories() {
        let root = crate::sys::fs::tests::scratch("worker-memory-containment");
        let state = root.join("state");
        let backed_up = state.join("agent");
        ensure_private_dir(&backed_up).unwrap();
        assert!(worker_memory_db_in(&state, &backed_up).is_err());
        assert!(!backed_up.join(WORKER_MEMORY_DIR).exists());

        #[cfg(unix)]
        {
            let agent_link = root.join("agent-link");
            std::os::unix::fs::symlink(&backed_up, &agent_link).unwrap();
            assert!(worker_memory_db_in(&state, &agent_link).is_err());
            assert!(!backed_up.join(WORKER_MEMORY_DIR).exists());
            let agent = root.join("agent");
            ensure_private_dir(&agent).unwrap();
            std::os::unix::fs::symlink(&backed_up, agent.join(WORKER_MEMORY_DIR)).unwrap();
            assert!(worker_memory_db_in(&state, &agent).is_err());
        }

        let backed_up = state.join(WORKER_MEMORY_DIR);
        ensure_private_dir(&backed_up).unwrap();
        let db = backed_up.join("mnemopi.db");
        let overlay = write_overlay(
            &state,
            None,
            Role::Lead,
            Eval::Deny,
            MemoryBackend::Mnemopi,
            Some(&db),
        )
        .unwrap();
        assert!(policy_env(&overlay).is_err());
    }

    #[test]
    /// Finding 7: denial alone leaves a tool advertised, so a hidden row must have a feature gate.
    fn every_hidden_row_hides_through_feature_settings() {
        for role in ROLES {
            for tool in tools::STOCK
                .iter()
                .filter(|t| t.class(role) == Class::Hidden)
            {
                assert!(
                    matches!(tool.hiding, tools::Hiding::Features(gates) if !gates.is_empty()),
                    "{} is hidden for {role:?} but only deny-only: {:?}",
                    tool.name,
                    tool.hiding
                );
            }
        }
    }

    #[test]
    /// OMP ranks `PI_PY`/`PI_JS` above `--config` and fills them from `.env` when unset: every
    /// explicit override sets them last in the launch environment.
    fn every_bound_setting_is_pinned_last_in_every_launch_environment() {
        let state = crate::sys::fs::tests::scratch("overlay-pins");
        for (eval, value) in [(Eval::Deny, "0"), (Eval::Ask, "1"), (Eval::On, "1")] {
            for role in [Role::Lead, Role::Lane] {
                let path = write_overlay(&state, None, role, eval, MemoryBackend::default(), None)
                    .unwrap();
                let pins = policy_env(&path).unwrap();
                assert_eq!(
                    pins,
                    [
                        ("CATALY_WORKER_MEMORY_SINK", "off".into()),
                        ("CATALY_WORKER_MEMORY_DB", String::new()),
                        ("PI_PY", value.into()),
                        ("PI_JS", value.into()),
                    ],
                    "{role:?} {eval:?}"
                );
                let o = overlay(None, role, eval, MemoryBackend::default());
                assert_eq!(o.get("archive").is_some(), eval == Eval::Deny);
                for binding in tools::ENV {
                    let setting = binding
                        .setting
                        .split('.')
                        .fold(&o, |value, segment| &value[segment]);
                    assert_eq!(setting, &json!(value == "1"), "{} {role:?}", binding.name);
                }
                // The hub itself has every listed name set to "1": the skip, not an empty
                // environment, keeps a pinned name from being passed on.
                let env = session_env_with(
                    &["PI_PY".into(), "PI_JS".into(), "CATALY_CRED".into()],
                    Path::new("/s.sock"),
                    "t",
                    pins,
                    |_| Some("1".into()),
                );
                assert!(
                    env.contains(&("CATALY_CRED".into(), "1".into())),
                    "an unpinned credential passes: {env:?}"
                );
                let bound = env
                    .iter()
                    .filter(|(k, _)| tools::ENV.iter().any(|b| b.name == k))
                    .count();
                assert_eq!(
                    bound, 2,
                    "a listed credential never adds a second value: {env:?}"
                );
                let tail: Vec<(&str, &str)> = env[env.len() - 2..]
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                assert_eq!(tail, [("PI_PY", value), ("PI_JS", value)], "{role:?}");
            }
        }
        // A launch without its complete overlay is refused rather than left unpinned.
        assert!(policy_env(&state.join("missing.yml")).is_err());
        let partial = state.join("partial.yml");
        std::fs::write(&partial, r#"{"eval":{"py":false}}"#).unwrap();
        assert!(policy_env(&partial).is_err());
    }
}
