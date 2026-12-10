//! Where the lead's stream jobs run (WS req. 71): `[cataly] cwd`, else the folder the lead's anchored
//! session recorded, else the folder a new lead session gets.

use super::stream_cwd;
use crate::config::file::toml_string;
use crate::config::session::default_lead_cwd;
use crate::store::host::{HostWrite, SessionRow, SessionUpdate};
use crate::store::tests::open_temp;

fn config(lead: &str) -> crate::config::Config {
    crate::config::parse(&format!("[cataly]\nmodel = \"fake/primary\"\n{lead}")).unwrap()
}

/// A lead session started and bound in `cwd`, as an earlier hub recorded it.
async fn bound(store: &crate::store::Store, cwd: &str) {
    let row = SessionRow {
        handle: "h".into(),
        role: "lead".into(),
        runtime: "headless".into(),
        cwd: cwd.into(),
        name: "lead".into(),
        model: "fake/primary".into(),
        thinking: None,
        mode: "fresh".into(),
        expected_id: None,
        expected_file: None,
        state: "starting".into(),
        session_id: None,
        session_file: None,
        pid: None,
        started_ms: 1,
        updated_ms: 1,
        stop_how: None,
        stop_detail: None,
        stop_ms: None,
        fault: None,
    };
    store.host(HostWrite::Record(row)).await.unwrap();
    let update = SessionUpdate {
        handle: "h".into(),
        state: Some("live".into()),
        session_id: Some("s1".into()),
        session_file: Some(format!("{cwd}/s1.jsonl")),
        pid: None,
        fault: None,
        stop: None,
    };
    store.host(HostWrite::BindLead(update)).await.unwrap();
}

#[tokio::test]
async fn streams_run_where_the_lead_works() {
    let (store, _writer, dir) = open_temp("stream-cwd");
    // Nothing started yet: the folder a new lead session gets.
    assert_eq!(
        stream_cwd(&config(""), &store).await,
        default_lead_cwd().unwrap()
    );
    // An earlier lead recorded its working folder: streams stay there, as the
    // lead resumes there.
    let recorded = dir.join("recorded");
    bound(&store, recorded.to_str().unwrap()).await;
    assert_eq!(stream_cwd(&config(""), &store).await, recorded);
    // A set folder wins, as before.
    let configured = dir.join("configured");
    let cwd = toml_string(configured.to_str().unwrap());
    assert_eq!(
        stream_cwd(&config(&format!("cwd = {cwd}\n")), &store).await,
        configured
    );
}
