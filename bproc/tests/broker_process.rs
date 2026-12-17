//! The real `bproc __broker --stdio` process: spawned, handshaken and asked
//! over its pipes, exactly as sudo/pkexec launch it (minus the rights).

use bproc_broker::{Client, FaultCode, Privilege, Request};
use serde::{Deserialize, Serialize};
use std::process::Stdio;

#[derive(Serialize, Deserialize)]
struct Hello;
#[derive(Debug, Serialize, Deserialize)]
struct HelloReply {
    pid: u32,
    admin: bool,
}
impl Request for Hello {
    const NAME: &'static str = "system.hello";
    const PRIVILEGE: Privilege = Privilege::Preferred;
    type Output = HelloReply;
}

#[derive(Serialize, Deserialize)]
struct Bogus;
impl Request for Bogus {
    const NAME: &'static str = "no.such.request";
    const PRIVILEGE: Privilege = Privilege::Preferred;
    type Output = ();
}

/// What `bproc::privileged::build_id` computes for the binary.
fn build_id(exe: &str) -> String {
    let meta = std::fs::metadata(exe).unwrap();
    let modified = meta
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{}+{}-{modified}", env!("CARGO_PKG_VERSION"), meta.len())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spawned_broker_serves_over_its_pipes_and_exits_on_eof() {
    let exe = env!("CARGO_BIN_EXE_bproc");
    let mut child = tokio::process::Command::new(exe)
        .args([
            "__broker",
            "--stdio",
            "--peer-pid",
            &std::process::id().to_string(),
        ])
        .env("BPROC_BROKER_UNPRIVILEGED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let client = Client::connect(stdout, stdin, &build_id(exe))
        .await
        .unwrap();

    let hello = client.call(Hello).await.unwrap();
    assert_eq!(hello.pid, child.id().unwrap());
    assert!(!hello.admin);
    assert_eq!(
        client.call(Bogus).await.unwrap_err().code,
        FaultCode::BadRequest
    );

    // Closing the connection ends the broker (after its cleanup).
    drop(client);
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .expect("broker exits after the UI disconnects")
        .unwrap();
    assert!(status.success(), "{status}");
}

#[test]
fn a_broker_without_rights_refuses_to_start() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_bproc"))
        .args(["__broker", "--stdio"])
        .env_remove("BPROC_BROKER_UNPRIVILEGED")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    if output.status.success() {
        // Running the tests as root.
        return;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("administrator rights"), "{stderr}");
}
