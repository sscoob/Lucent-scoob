//! This fork shares the existing data directory. It must never install upstream builds.

#[test]
fn fork_keeps_the_existing_identity_without_an_updater() {
    let config: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
    assert_eq!(config["productName"], "Lucent");
    assert_eq!(config["identifier"], "com.ayoubyone.lucent");
    assert!(config["plugins"]["updater"].is_null());
    assert_eq!(config["bundle"]["createUpdaterArtifacts"], false);
}
