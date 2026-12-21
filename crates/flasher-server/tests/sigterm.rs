//! Integration test: the real `flasher` binary shuts down gracefully
//! on `SIGTERM` (what `systemctl restart` sends), exiting with code 0
//! promptly and leaving a cleanly-openable database with its data
//! intact. Unix-only: `SIGTERM` delivery is the behavior under test.

#![cfg(unix)]

use std::process::{Command, Stdio};
use std::time::Duration;

use flasher_store::Store;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn free_port() -> Result<u16, Box<dyn std::error::Error>> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

#[tokio::test]
async fn sigterm_exits_cleanly_within_five_seconds_and_data_survives() -> TestResult {
    let dir = std::env::temp_dir().join(format!(
        "flasher-sigterm-test-{}-{}",
        std::process::id(),
        wall_nanos()
    ));
    std::fs::create_dir_all(&dir)?;
    let db_path = dir.join("flasher.sqlite");
    let dist = dir.join("dist");
    std::fs::create_dir_all(&dist)?;
    std::fs::write(dist.join("index.html"), "<h1>flasher</h1>")?;

    // Seed a committed row through the store before the server starts.
    {
        let store = Store::connect(&db_path).await?;
        store.create_user("sigterm-user").await?;
    }

    let port = free_port()?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_flasher"))
        .env("FLASHER_DB", &db_path)
        .env("FLASHER_PORT", port.to_string())
        .env("FLASHER_DIST", &dist)
        .env("FLASHER_USER", "sigterm-user")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let pid = child.id();

    // Wait until the server answers health checks (state wait, bounded).
    let health_url = format!("http://127.0.0.1:{port}/api/health");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut healthy = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(response) = reqwest::get(&health_url).await
            && response.status().is_success()
        {
            healthy = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !healthy {
        let _killed = child.kill();
        return Err(format!("server did not become healthy at {health_url}").into());
    }

    // Send SIGTERM, exactly as `systemctl restart` would.
    let kill = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()?;
    assert!(kill.success(), "kill -TERM {pid} failed");

    // The process must exit cleanly (code 0) within 5 seconds.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if tokio::time::Instant::now() >= deadline {
            let _killed = child.kill();
            return Err("server did not exit within 5s of SIGTERM".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(
        status.success(),
        "server must exit with code 0 on SIGTERM, got {status}"
    );

    // Graceful pool close checkpoints the WAL: no non-empty -wal left.
    let wal = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
    let wal_len = std::fs::metadata(&wal).map_or(0, |metadata| metadata.len());
    assert_eq!(wal_len, 0, "WAL must be checkpointed on graceful shutdown");

    // The database opens cleanly with all data intact.
    let store = Store::connect(&db_path).await?;
    let user = store.get_user_by_name("sigterm-user").await?;
    assert!(user.is_some(), "seeded user must survive SIGTERM shutdown");
    drop(store);

    let _removed = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// Monotonic-ish uniqueness for the temp directory name.
fn wall_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}
