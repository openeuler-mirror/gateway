//! Dashboard admin login must see a master_key rotated through hot reload.
//!
//! Regression: DashboardState snapshotted `general_settings.master_key` at
//! startup, so after SIGHUP / POST /admin/config/reload the old key could
//! still log in and the new key was rejected.

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use reqwest::Client;
use serde_json::json;
use uuid::Uuid;

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

fn write_config(path: &Path, port: u16, master_key: &str) {
    let yaml = format!(
        r#"server:
  host: "127.0.0.1"
  port: {port}
general_settings:
  master_key: "{master_key}"
model_list:
  - model_name: "demo-gpt"
    litellm_params:
      model: "openai/gpt-4o-mini"
      api_base: "http://127.0.0.1:9/v1"
      api_key: "sk-upstream-test"
"#
    );
    fs::write(path, yaml).expect("write config");
}

async fn wait_for_health(client: &Client, base: &str, child: &mut Child, log_path: &Path) {
    for _ in 0..100 {
        if let Ok(Some(status)) = child.try_wait() {
            let log = fs::read_to_string(log_path).unwrap_or_default();
            panic!("gateway exited before becoming healthy ({status}):\n{log}");
        }
        if let Ok(resp) = client.get(format!("{base}/health")).send().await {
            if resp.status().is_success() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let log = fs::read_to_string(log_path).unwrap_or_default();
    panic!("gateway did not become healthy in time:\n{log}");
}

async fn admin_login(client: &Client, base: &str, master_key: &str) -> u16 {
    client
        .post(format!("{base}/dashboard/api/auth/login"))
        .json(&json!({"user_id": "admin", "api_key": master_key}))
        .send()
        .await
        .expect("login request")
        .status()
        .as_u16()
}

#[tokio::test]
async fn dashboard_admin_login_follows_reloaded_master_key() {
    let dir =
        TempDir(std::env::temp_dir().join(format!("boom-master-key-reload-{}", Uuid::new_v4())));
    fs::create_dir_all(&dir.0).expect("create temp dir");
    let config_path = dir.0.join("config.yaml");
    let log_path = dir.0.join("gateway.log");
    let port = free_port();
    let base = format!("http://127.0.0.1:{port}");

    write_config(&config_path, port, "sk-old");
    let log = fs::File::create(&log_path).expect("create log file");
    let child = Command::new(env!("CARGO_BIN_EXE_boom-gateway"))
        .args(["--config", config_path.to_str().expect("utf8 config path")])
        .stdout(Stdio::from(log.try_clone().expect("clone log handle")))
        .stderr(Stdio::from(log))
        .spawn()
        .expect("spawn boom-gateway");
    let mut guard = ChildGuard(child);

    let client = Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("build http client");
    wait_for_health(&client, &base, &mut guard.0, &log_path).await;

    assert_eq!(
        admin_login(&client, &base, "sk-old").await,
        200,
        "old key must log in before rotation"
    );

    write_config(&config_path, port, "sk-new");
    let reload = client
        .post(format!("{base}/admin/config/reload"))
        .bearer_auth("sk-old")
        .send()
        .await
        .expect("reload request");
    assert_eq!(
        reload.status().as_u16(),
        200,
        "hot reload must succeed: {}",
        reload.text().await.unwrap_or_default()
    );

    let old_after = admin_login(&client, &base, "sk-old").await;
    let new_after = admin_login(&client, &base, "sk-new").await;
    assert_eq!(
        (old_after, new_after),
        (401, 200),
        "dashboard admin login must follow the reloaded master_key"
    );
}
