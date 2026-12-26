use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Barrier;

use super::tests::registration_lane;
use crate::config::{self, Config};
use crate::omp::launch::overlay_path;
use crate::omp::tools::{Eval, Role};
use crate::store::tests::open_temp;

fn profile(dir: &Path, role: Role) -> Value {
    serde_json::from_slice(&fs::read(overlay_path(dir, role)).unwrap()).unwrap()
}

#[tokio::test]
async fn a_failed_look_only_write_leaves_both_lane_profiles_retryable() {
    let (store, _writer, dir) = open_temp("lane-overlay-retry");
    let (lanes, _) = registration_lane(store, &dir).await;
    let mut config = Config::default();
    config.lanes.eval = Eval::Deny;
    let blocked = overlay_path(&dir, Role::LookOnly);
    fs::create_dir(&blocked).unwrap();
    let error = lanes.overlay(&config).await.unwrap_err();
    assert!(error.contains(&blocked.display().to_string()), "{error}");
    assert_eq!(profile(&dir, Role::Lane)["eval"]["py"], false);

    fs::remove_dir(blocked).unwrap();
    config.lanes.eval = Eval::On;
    lanes.overlay(&config).await.unwrap();
    assert_eq!(profile(&dir, Role::Lane)["eval"]["py"], true);
    assert_eq!(profile(&dir, Role::LookOnly)["eval"]["py"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_first_launches_share_one_pair_of_lane_profiles() {
    let (store, _writer, dir) = open_temp("lane-overlay-race");
    let (lanes, _) = registration_lane(store, &dir).await;
    let start = Arc::new(Barrier::new(2));
    let profiles = |dir: &Path| [Role::Lane, Role::LookOnly].map(|role| profile(dir, role));
    let launch = |config: Config| {
        let lanes = Arc::clone(&lanes);
        let start = Arc::clone(&start);
        async move {
            start.wait().await;
            lanes.overlay(&config).await.unwrap();
            profiles(&lanes.env.state_dir)
        }
    };

    // A reload can give the launches different snapshots. Both roles must use the same one.
    let other = tokio::spawn(launch(config::parse("[fallback]").unwrap()));
    let seen = launch(Config::default()).await;
    assert_eq!(seen, other.await.unwrap());
    let [lane, look_only] = &seen;
    assert_eq!(lane.get("retry"), look_only.get("retry"));
    assert!(lane.get("eval").is_none());
    assert_eq!(look_only["eval"]["py"], false);
    assert_eq!(look_only["eval"]["js"], false);

    let reloaded = config::parse("[fallback]\non = 'usage-limit'").unwrap();
    lanes.overlay(&reloaded).await.unwrap();
    assert_eq!(profiles(&dir), seen);
}
