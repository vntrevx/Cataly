//! Which Superkit copy lets a bound session run a workflow, up to the prompt OMP receives.

use super::*;
use crate::host::Timing;
use crate::host::testing::{Fake, spec};
use crate::omp::tools::Role as ToolRole;
use crate::store::lead::{LeadDone, LeadWrite, SuperkitSource};
use crate::sys::fs::tests::Scratch;
use serde_json::json;

const LOCAL: &str = "/plugins/omp-superkit";

fn configured(path: Option<&str>) -> Arc<Config> {
    let mut config = crate::config::parse("").unwrap();
    config.sessions.superkit_local_path = path.map(PathBuf::from);
    Arc::new(config)
}

fn headless(dir: &Path, store: Store, config: watch::Receiver<Arc<Config>>) -> Headless {
    Headless {
        exe: dir.join("omp"),
        config,
        state: dir.join("state"),
        store,
        superkit_activation: superkit::Activation::default(),
        socket: dir.join("socket"),
        logs: dir.join("logs"),
        credentials: Vec::new(),
        extra_flags: Vec::new(),
        spend_phrases: Vec::new(),
        agent_start: Latency::default(),
        links: Arc::new(Links::default()),
    }
}

/// A work session using the owner's copy. Its bridge proves every workflow name, but only for a
/// package at [`LOCAL`]; OMP lists every command except `super-run`.
struct Lane {
    fake: Fake,
    session: Arc<Session>,
    config: watch::Sender<Arc<Config>>,
    store: Store,
    _dir: Scratch,
}

impl Lane {
    async fn start() -> Self {
        let (store, _writer, dir) = crate::store::tests::open_temp("local-workflows");
        let (config, live) = watch::channel(configured(Some(LOCAL)));
        let headless = headless(&dir, store.clone(), live);
        let source = headless.local_workflow_source(ToolRole::Lane, None);
        let (_keep, cancel) = watch::channel(false);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let settings = headless.settings(deadline, cancel, None, source);
        let mut spec = spec("h1", None);
        spec.role = Role::Lane;
        let fake = Fake::start();
        let (session, _) = fake.bind_with_settings(spec, settings).await.unwrap();

        let (tx, mut asked) = mpsc::channel(4);
        let hello = json!({ "session": fake.session_id() });
        headless.links.open_query("h1", "proof", &hello, tx);
        let links = Arc::clone(&headless.links);
        tokio::spawn(async move {
            while let Some(request) = asked.recv().await {
                let request: crate::proto::Response = request;
                let cmd = request.item.unwrap_or_default()["cmd"].clone();
                let proven = if cmd["workflow_package"] == LOCAL {
                    Workflow::NAMES
                } else {
                    &[]
                };
                let reply = json!({ "n": cmd["n"], "managed_workflows": proven });
                links.answer("h1", "proof", &reply);
            }
        });

        let commands: Vec<_> = Workflow::ALL
            .into_iter()
            .filter(|w| *w != Workflow::SuperRun)
            .map(|w| {
                let description = match w {
                    Workflow::Super => "Enable SUPER mode".into(),
                    Workflow::Superstack => "Enable branch-local skill routing for an optional \
                                             task, or use off to disable it"
                        .into(),
                    _ => format!("Run the {} workflow", w.name()),
                };
                json!({ "name": w.name(), "source": "extension", "description": description })
            })
            .collect();
        fake.push(json!({ "type": "available_commands_update", "commands": commands }));
        tokio::time::timeout(Duration::from_secs(5), async {
            while session.workflows().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("no workflow was admitted");
        Self {
            fake,
            session,
            config,
            store,
            _dir: dir,
        }
    }

    fn delivery(&self) -> Delivery {
        Delivery {
            expected_session: self.fake.session_id(),
            text: "Plan the work".into(),
            timing: Timing::Idle,
            steer: false,
            fresh: false,
        }
    }

    async fn refusal(&self, workflow: Workflow) -> String {
        let outcome = self
            .session
            .deliver_workflow(self.delivery(), workflow)
            .await;
        assert!(self.fake.seen("prompt").is_empty(), "{outcome:?}");
        match outcome {
            DeliverOutcome::Refused(why) => why,
            other => panic!("{other:?}"),
        }
    }

    async fn switch_managed(&self, enabled: bool, sent_ms: i64) {
        let done = self
            .store
            .lead(LeadWrite::Superkit {
                source: SuperkitSource {
                    relay: "discord".into(),
                    room: "room".into(),
                    message: sent_ms.to_string(),
                },
                sent_ms,
                enabled,
            })
            .await
            .unwrap();
        assert_eq!(done, LeadDone::Done);
    }
}

#[tokio::test]
async fn a_local_copy_runs_only_super_workflows_both_listed_and_proven() {
    let lane = Lane::start().await;
    // OMP sends its command list only to a session that asked for it.
    let events = lane.fake.wait_seen("set_event_filter", 1).await["events"].clone();
    assert!(
        events
            .as_array()
            .unwrap()
            .contains(&json!("available_commands_update"))
    );
    assert_eq!(
        lane.session.workflows().await,
        [
            Workflow::Super,
            Workflow::SuperPlan,
            Workflow::SuperResearch,
            Workflow::SuperGraph
        ]
    );
    for workflow in [Workflow::SuperRun, Workflow::Superstack, Workflow::Jevify] {
        let why = lane.refusal(workflow).await;
        assert!(why.contains(workflow.name()), "{why}");
    }
    let outcome = lane
        .session
        .deliver_workflow(lane.delivery(), Workflow::SuperPlan)
        .await;
    assert!(
        matches!(outcome, DeliverOutcome::Delivered { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        lane.fake.wait_seen("prompt", 1).await["message"],
        "super-plan ultrathink\n\n```\nPlan the work\n```"
    );
}

/// The owner's copy was loaded before Cataly could select workflows, so ordinary text to it
/// keeps its form.
#[tokio::test]
async fn a_local_copy_leaves_ordinary_deliveries_unfenced() {
    let lane = Lane::start().await;
    let outcome = lane.session.deliver(lane.delivery()).await;
    assert!(
        matches!(outcome, DeliverOutcome::Delivered { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        lane.fake.wait_seen("prompt", 1).await["message"],
        "Plan the work"
    );
}

#[tokio::test]
async fn a_running_session_obeys_the_current_local_path_and_managed_choice() {
    let lane = Lane::start().await;

    lane.config.send_replace(configured(None));
    let why = lane.refusal(Workflow::Super).await;
    assert!(why.contains("no longer configured"), "{why}");
    assert_eq!(lane.session.workflows().await, [] as [Workflow; 0]);

    lane.config
        .send_replace(configured(Some("/plugins/another-copy")));
    lane.refusal(Workflow::Super).await;
    assert_eq!(lane.session.workflows().await, [] as [Workflow; 0]);

    lane.config.send_replace(configured(Some(LOCAL)));
    let now = now_ms();
    lane.switch_managed(true, now - 1).await;
    let why = lane.refusal(Workflow::Super).await;
    assert!(why.contains("while managed Superkit is off"), "{why}");
    assert_eq!(lane.session.workflows().await, [] as [Workflow; 0]);

    lane.switch_managed(false, now).await;
    let outcome = lane
        .session
        .deliver_workflow(lane.delivery(), Workflow::Super)
        .await;
    assert!(
        matches!(outcome, DeliverOutcome::Delivered { .. }),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn only_ordinary_work_without_the_managed_package_uses_the_local_copy() {
    let (store, _writer, dir) = crate::store::tests::open_temp("workflow-source");
    let (config, live) = watch::channel(configured(Some(LOCAL)));
    let headless = headless(&dir, store, live);
    let managed = || Some(PathBuf::from("/managed/omp-superkit"));
    assert!(matches!(
        headless.local_workflow_source(ToolRole::Lane, None),
        Some(WorkflowSource::Local(_))
    ));
    assert!(matches!(
        headless.local_workflow_source(ToolRole::Lane, managed()),
        Some(WorkflowSource::Managed(package)) if Some(&package) == managed().as_ref()
    ));
    for role in [ToolRole::Lead, ToolRole::LookOnly] {
        for package in [None, managed()] {
            assert!(headless.local_workflow_source(role, package).is_none());
        }
    }
    config.send_replace(configured(None));
    assert!(
        headless
            .local_workflow_source(ToolRole::Lane, None)
            .is_none()
    );
}
