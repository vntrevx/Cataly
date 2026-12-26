//! Conditional stock capabilities and trusted integrations, always with isolated fake inference.
#[path = "support/hosted_children.rs"]
mod children;
#[expect(
    dead_code,
    reason = "shared fixtures also serve the core policy contract binary"
)]
#[path = "support/hosted_controls.rs"]
mod hosted_controls;
#[path = "support/hosted_harness.rs"]
mod hosted_harness;
#[expect(
    dead_code,
    reason = "the core contract owns aggregate multi-role auditing"
)]
#[path = "support/hosted_surface.rs"]
mod hosted_surface;
#[path = "support/hosted_modes.rs"]
#[cfg(unix)] // drives the Tern editor through a Unix FIFO
mod modes;
#[path = "support/hosted_optional.rs"]
mod optional;
#[expect(
    dead_code,
    reason = "launch environment pins are the environment contract's"
)]
#[path = "../src/omp/tools.rs"]
mod policy;
mod support;

use hosted_controls::Control;
use hosted_harness::{Hosted, WAIT};
use hosted_surface::{Purpose, Surface, Violation};
use optional::{browser_fixture, main_surface, print_profile};
use policy::Role;
use serde_json::json;
use support::contract::enabled;

#[test]
fn optional_stock_features_are_classified_and_owner_disables_survive() {
    if !enabled() {
        return;
    }
    let expected = [
        "ast_grep",
        "github",
        "checkpoint",
        "rewind",
        "context_notes",
        "new_context",
        "manage_skill",
        "security_scan",
        "think",
        "find",
        "learn",
    ];
    for backend in ["off", "local", "mnemopi"] {
        let on = backend != "off";
        let settings = json!({
            "startup": {"setupWizard": false},
            "tools": {"commands": false}, "astGrep": {"enabled": on}, "github": {"enabled": on},
            "checkpoint": {"enabled": on}, "compaction": {"experimentalContextManagement": on},
            "autolearn": {"enabled": on}, "security": {"enabled": on}, "externalThinking": on,
            "debug": {"enabled": on}, "lsp": {"enabled": on}, "find": {"enabled": if on { "on" } else { "off" }},
            "memory": {"backend": backend},
            "mnemopi": {"noEmbeddings": true, "autoRecall": false, "autoRetain": false, "llmMode": "none"},
            "modelRoles": {"default":"fake/primary", "smol":"fake/primary", "slow":"fake/primary", "tiny":"fake/primary", "memory":"fake/primary"},
        });
        let host = Hosted::new("headless", "");
        std::fs::write(host.hub.root.join("agent/config.yml"), settings.to_string()).unwrap();
        let models = json!({"providers":{"fake":{
            "baseUrl":format!("http://127.0.0.1:{}/v1", host.model.port),
            "api":"anthropic-messages", "auth":"none",
            "models":[{"id":"primary","name":"Reasoning fake","reasoning":true,"input":["text"],
                "contextWindow":32768,"maxTokens":16384}],
        }}});
        std::fs::write(host.hub.root.join("agent/models.yml"), models.to_string()).unwrap();
        let surface = print_profile(&host, Role::Lead, &[]);
        surface.witness(Role::Lead, &format!("optional enabled={on}"));
        for name in expected.iter().chain(["debug", "lsp"].iter()) {
            assert_eq!(
                surface.tools.contains(*name),
                on,
                "{name}, enabled={on}: {surface:?}"
            );
        }
        for name in ["retain", "recall", "reflect", "memory_edit"] {
            assert_eq!(
                surface.tools.contains(name),
                backend == "mnemopi",
                "{backend}: {surface:?}"
            );
        }
    }
}

#[test]
fn hosted_language_server_starts_on_explicit_hover_not_write_or_edit() {
    if !enabled() {
        return;
    }
    let mut host = Hosted::new(
        "headless",
        "tools: {commands: false}\nedit: {mode: replace}\n\
         lsp: {lazy: false, formatOnWrite: true, diagnosticsOnWrite: true, diagnosticsOnEdit: true}\n",
    );
    let started = optional::lsp_fixture(&host);
    host.start();
    let call = |tool: &str, args: serde_json::Value| {
        let from = host.lead(&format!("Run this.\nCALL {tool} {args}"));
        let result = host.result(from, tool, None);
        host.settled();
        result
    };
    let file = "sample.catalyprobe";
    let path = host.hub.root.join("work").join(file);
    let write = call("write", json!({"path": file, "content": "before\n"}));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "before\n",
        "{write}"
    );
    let edit = call(
        "edit",
        json!({"path": file, "old_string": "before", "new_string": "after"}),
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), "after\n", "{edit}");
    assert!(!started.exists(), "server started before explicit LSP use");

    let hover = call(
        "lsp",
        json!({"action": "hover", "file": file, "line": 1, "symbol": "after"}),
    );
    assert!(
        started.exists() && hover.contains("offline-hover-witness"),
        "{hover}"
    );
    assert!(host.hub.stop().success());
}

#[test]
fn hosted_hover_survives_an_unwritable_analyzer_location() {
    if !enabled() {
        return;
    }
    let mut host = Hosted::new("headless", "tools: {commands: false}\n");
    support::create_private_dir(&host.hub.state());
    let blocked = host.hub.state().join("omp-lsp");
    std::fs::write(&blocked, "not a directory").unwrap();
    let started = optional::lsp_fixture(&host);
    let file = "sample.catalyprobe";
    std::fs::write(host.hub.root.join("work").join(file), "sample\n").unwrap();
    host.start();
    assert!(!started.exists());
    let args = json!({"action": "hover", "file": file, "line": 1, "symbol": "sample"});
    let from = host.lead(&format!("Run this.\nCALL lsp {args}"));
    let hover = host.result(from, "lsp", None);
    host.settled();
    assert!(hover.contains("offline-hover-witness"), "{hover}");
    assert_eq!(std::fs::read(blocked).unwrap(), b"not a directory");
    assert!(host.hub.stop().success());
}

#[test]
fn hosted_rust_hover_uses_lean_defaults_unless_the_project_overrides_them() {
    if !enabled() {
        return;
    }
    let project =
        json!({"cachePriming": {"enable": true}, "numThreads": 3, "lru": {"capacity": 48}});
    for options in [None, Some(&project)] {
        let mut host = Hosted::new("headless", "tools: {commands: false}\n");
        let initialize = optional::rust_lsp_fixture(&host, options);
        host.start();
        let args = json!({"action": "hover", "file": "sample.rs", "line": 1, "symbol": "sample"});
        let from = host.lead(&format!("Run this.\nCALL lsp {args}"));
        let hover = host.result(from, "lsp", None);
        host.settled();
        assert!(hover.contains("offline-hover-witness"), "{hover}");
        let params: serde_json::Value =
            serde_json::from_slice(&std::fs::read(initialize).unwrap()).unwrap();
        let init = &params["initializationOptions"];
        if let Some(expected) = options {
            assert_eq!(init, expected);
        } else {
            assert_eq!(init["cachePriming"]["enable"], false);
            assert_eq!(init["numThreads"], 2);
            assert_eq!(init["lru"]["capacity"], 32);
        }
        assert!(host.hub.stop().success());
    }
}

#[test]
fn hosted_memory_follows_omp_until_the_owner_selects_a_backend() {
    if !enabled() {
        return;
    }
    for (choice, global, project, expected) in [
        (None, "off", None, "off"),
        (None, "mnemopi", None, "mnemopi"),
        (None, "off", Some("local"), "local"),
        (Some("mnemopi"), "off", Some("local"), "mnemopi"),
        (Some("off"), "mnemopi", None, "off"),
        (Some("omp"), "off", Some("local"), "local"),
    ] {
        memory_selection("headless", choice, global, project, expected);
    }
}

#[cfg(unix)] // The Tern fixture uses a Unix FIFO. Headless covers Windows natively.
#[test]
fn tern_hosted_memory_uses_the_same_opt_in() {
    if enabled() {
        memory_selection("tern", Some("mnemopi"), "off", None, "mnemopi");
    }
}

fn memory_selection(
    runtime: &str,
    choice: Option<&str>,
    global: &str,
    project: Option<&str>,
    expected: &str,
) {
    const HARRIER: &str = "http://127.0.0.1:1/v1";
    let mut host = Hosted::new(
        runtime,
        &format!(
            "memory:\n  backend: \"{global}\"\nmnemopi:\n  noEmbeddings: true\n  autoRecall: false\n  autoRetain: false\n  llmMode: none\n  embeddingApiUrl: {HARRIER}\n  embeddingModel: fixture-harrier\n",
        ),
    );
    if let Some(project) = project {
        std::fs::write(
            host.hub.root.join("work/.omp/config.yml"),
            format!("memory:\n  backend: \"{project}\"\n"),
        )
        .unwrap();
    }
    if let Some(choice) = choice {
        let config = std::fs::read_to_string(host.hub.config_path()).unwrap();
        host.hub.write_config(&config.replacen(
            "[sessions]\n",
            &format!("[sessions]\nmemory_backend = \"{choice}\"\n"),
            1,
        ));
    }
    host.start();
    let label = format!("{runtime} {choice:?} global={global} project={project:?}");
    // The running stock OMP exposes these values via its documented setting handles. `config
    // list --config` is a separate subcommand and does not support overlays on minimum OMP.
    let witness = |from, session: Option<&str>, role, backend| {
        let (surface, user) = host.hub.until(WAIT, || {
            host.model.bodies().iter().skip(from).find_map(|body| {
                let surface = Surface::parse(body);
                let agent = surface.agent.as_ref()?;
                if surface.purpose != Purpose::Coding
                    || agent.kind != "main"
                    || session.is_some_and(|id| id != agent.session)
                {
                    return None;
                }
                let request = body.get("request").unwrap_or(body);
                let user: serde_json::Value =
                    serde_json::from_str(request["user"].as_str().unwrap()).unwrap();
                Some((surface, user))
            })
        });
        surface.witness(role, &label);
        for name in ["retain", "recall", "reflect", "memory_edit"] {
            assert_eq!(
                surface.tools.contains(name) || surface.commands.contains(name),
                backend == "mnemopi",
                "{name}: {surface:?}"
            );
        }
        assert_eq!(
            user["hostedMemory"],
            json!({"backend": backend, "embeddingApiUrl": HARRIER, "embeddingModel": "fixture-harrier"}),
            "{label}, role={role:?}",
        );
    };

    let from = host.lead("Witness the hosted memory tool surface.");
    witness(from, None, Role::Lead, expected);
    if expected == "mnemopi" {
        for (key, look_only, role, backend) in [
            ("memory-work", false, Role::Lane, "mnemopi"),
            ("memory-look", true, Role::LookOnly, "off"),
        ] {
            let from = host.model.bodies().len();
            host.open(key, look_only);
            let session = host.lane_session(key);
            witness(from, Some(&session), role, backend);
        }
    }
    assert!(host.hub.stop().success());
}

#[test]
fn browser_replacement_and_delayed_mcp_inventory_reach_real_status() {
    if !enabled() {
        return;
    }
    let native = Hosted::new("headless", "mcp:\n  shared: false\n");
    browser_fixture(&native, true);
    native.standalone(Control::DenyRetained, "Native browser reference profile");
    let surface = main_surface(&native, 0);
    assert!(surface.tools.contains("eval"), "{surface:?}");
    assert!(
        !surface
            .tools
            .union(&surface.commands)
            .any(|name| name.starts_with("mcp__browser")),
        "{surface:?}"
    );
    assert!(
        !native.hub.root.join("work/browser-started").exists(),
        "native eval should replace browser MCP before it starts"
    );

    let mut hosted = Hosted::new("headless", "mcp:\n  shared: false\n  startupTimeoutMs: 1\n");
    // OMP 19.1.1 also discovers user MCP servers in the hub's --no-tools probe. Only
    // the session being tested should see this server, not a short-lived probe child.
    let config = std::fs::read_to_string(hosted.hub.config_path()).unwrap();
    hosted
        .hub
        .write_config(&config.replacen("[lead]\n", "[lead]\nautostart = false\n", 1));
    hosted.hub.start();
    hosted.hub.until(WAIT, || {
        let status = hosted.hub.json(&["status", "--json"]);
        let omp = &status["omp"];
        (omp["meets_minimum"] == true && omp["error"].is_null()).then_some(())
    });
    let gate = browser_fixture(&hosted, false);
    let started = hosted.hub.json(&["chat", "start", "--json"]);
    assert_eq!(started["phase"], "live", "{started}");
    // Protocol discovery can spawn another process just for initialize. Only tools/list
    // proves the session is waiting for the inventory that this test will release.
    let listing = hosted.hub.root.join("work/browser-listing");
    hosted.hub.until(WAIT, || listing.exists().then_some(()));
    let from = hosted.lead("Before delayed MCP discovery");
    let before = main_surface(&hosted, from);
    before.witness(Role::Lead, "before delayed MCP discovery");
    assert!(
        !before
            .tools
            .union(&before.commands)
            .any(|name| name.starts_with("mcp__browser"))
    );
    let session = &before.agent.as_ref().unwrap().session;
    let initial = hosted.hub.until(WAIT, || {
        let status = hosted.hub.json(&["chat", "status", "--json"]);
        status["tools"]
            .as_array()?
            .iter()
            .find(|report| report["session"] == *session)
            .map(|report| report["nonstock"].clone())
    });
    assert_eq!(
        initial,
        json!([]),
        "stock tools misreported as integrations"
    );
    std::fs::write(gate, "release tools/list").unwrap();
    let name = hosted.hub.until(WAIT, || {
        let status = hosted.hub.json(&["chat", "status", "--json"]);
        let report = status["tools"]
            .as_array()?
            .iter()
            .find(|report| report["session"] == *session)?;
        let names = report["nonstock"].as_array()?;
        let name = names
            .iter()
            .filter_map(serde_json::Value::as_str)
            .find(|name| name.starts_with("mcp__browser") && name.ends_with("inspect"))?;
        assert_eq!(
            names.as_slice(),
            [json!(name)],
            "unexpected non-stock inventory"
        );
        Some(name.to_owned())
    });
    let from = hosted.lead("After delayed MCP discovery");
    let mut after = main_surface(&hosted, from);
    let direct = after.tools.remove(&name);
    let mounted = after.commands.remove(&name);
    assert!(
        direct || mounted,
        "reported live tool absent from model: {after:?}"
    );
    after.witness(Role::Lead, "stock surface alongside trusted browser MCP");
    let status = hosted.hub.cli(&["status"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains(&name));
    assert!(hosted.hub.stop().success());
}

#[test]
fn catalog_keeps_unknown_optional_tools_but_not_cli_examples() {
    let names = hosted_controls::catalog_names(
        "Built-in Tools (names accepted by --tools):
  # Enabled by default
  eval - Run a cell

  # Optional:
  future_tool - Requires a policy decision

Useful Commands:
  omp agents unpack           - Export agents
  omp agents unpack --project - Export project agents
Plugin Options:
  plugin_option - Not a tool",
    );
    assert_eq!(
        names.into_iter().collect::<Vec<_>>(),
        ["eval", "future_tool"]
    );
}

#[test]
fn public_stock_catalog_has_no_unclassified_optional_name() {
    if !enabled() {
        return;
    }
    let names = Hosted::new("headless", "").catalog();
    assert!(
        names.contains("eval") && names.contains("memory_edit"),
        "incomplete public catalog: {names:?}"
    );
    let surface = Surface {
        purpose: Purpose::Coding,
        agent: None,
        tools: names,
        aliases: std::collections::BTreeSet::new(),
        commands: std::collections::BTreeSet::new(),
        references: std::collections::BTreeSet::new(),
    };
    assert!(
        !surface
            .violations(Role::Lead)
            .iter()
            .any(|v| matches!(v, Violation::Unknown(_))),
        "{surface:?}"
    );
}
