use std::path::PathBuf;

use astral_core::config::HubConfig;
use astral_warp::WarpSupervisor;

#[tokio::test]
#[ignore = "requires both live WARP containers on 40000 and 40001"]
async fn both_warp_instances_report_distinct_public_ips() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|path| path.parent())
        .expect("workspace root")
        .to_path_buf();
    let supervisor = WarpSupervisor::new(root, HubConfig::default().warp).expect("supervisor");
    let probes = supervisor
        .verify_distinct(&["warp-1", "warp-2"])
        .await
        .expect("distinct exits");
    assert_eq!(probes.len(), 2);
    assert!(probes.iter().all(|probe| probe.warp == "on"));
    assert_ne!(probes[0].ip, probes[1].ip);
}
