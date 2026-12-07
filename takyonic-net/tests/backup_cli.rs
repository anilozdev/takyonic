//! CLI `--backup` / `--restore` subprocess tests.

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp(label: &str) -> Result<PathBuf, Box<dyn Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "takyonic-cli-backup-{label}-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn cli(args: &[&str]) -> Result<std::process::Output, Box<dyn Error>> {
    Ok(Command::new(env!("CARGO_BIN_EXE_takyonic"))
        .args(args)
        .output()?)
}

#[test]
fn backup_and_restore_via_cli_round_trip_data() -> Result<(), Box<dyn Error>> {
    let dir = temp("roundtrip")?;
    let data = dir.join("data");
    let backup = dir.join("db.tksnap");
    let data_arg = data.to_string_lossy().into_owned();
    let backup_arg = backup.to_string_lossy().into_owned();

    let created = cli(&[
        "--data-dir",
        &data_arg,
        "--exec",
        "CREATE TABLE t FLEXIBLE (id STRING)",
    ])?;
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let inserted = cli(&[
        "--data-dir",
        &data_arg,
        "--exec",
        "INSERT INTO t (id) VALUES ('kept')",
    ])?;
    assert!(inserted.status.success());

    let saved = cli(&["--data-dir", &data_arg, "--backup", &backup_arg])?;
    assert!(
        saved.status.success(),
        "{}",
        String::from_utf8_lossy(&saved.stderr)
    );
    let stdout = String::from_utf8_lossy(&saved.stdout);
    assert!(stdout.contains("backup written"), "stdout: {stdout}");
    assert!(fs::metadata(&backup)?.len() > 100);

    let deleted = cli(&[
        "--data-dir",
        &data_arg,
        "--exec",
        "DELETE FROM t WHERE id = 'kept'",
    ])?;
    assert!(deleted.status.success());
    let restored = cli(&["--data-dir", &data_arg, "--restore", &backup_arg])?;
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    assert!(String::from_utf8_lossy(&restored.stdout).contains("restored backup"));

    let queried = cli(&["--data-dir", &data_arg, "--exec", "SELECT id FROM t"])?;
    assert!(queried.status.success());
    assert!(String::from_utf8_lossy(&queried.stdout).contains("kept"));

    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn cli_rejects_corrupt_backup_with_nonzero_exit() -> Result<(), Box<dyn Error>> {
    let dir = temp("corrupt")?;
    let data = dir.join("data");
    let backup = dir.join("bad.tksnap");
    fs::write(&backup, b"TKSNAPV1 not really a snapshot")?;
    let data_arg = data.to_string_lossy().into_owned();
    let backup_arg = backup.to_string_lossy().into_owned();
    let created = cli(&[
        "--data-dir",
        &data_arg,
        "--exec",
        "CREATE TABLE t FLEXIBLE (id STRING)",
    ])?;
    assert!(created.status.success());

    let restored = cli(&["--data-dir", &data_arg, "--restore", &backup_arg])?;
    assert!(!restored.status.success(), "corrupt backup must fail");
    let stderr = String::from_utf8_lossy(&restored.stderr).to_ascii_lowercase();
    assert!(
        stderr.contains("restore error") || stderr.contains("error"),
        "stderr: {stderr}"
    );
    let queried = cli(&["--data-dir", &data_arg, "--exec", "SELECT id FROM t"])?;
    assert!(
        queried.status.success(),
        "failed restore must not corrupt the database"
    );

    fs::remove_dir_all(&dir)?;
    Ok(())
}
