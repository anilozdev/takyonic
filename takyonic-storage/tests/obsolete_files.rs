//! Regression tests for superseded files whose deletion fails.
//!
//! On Windows deleting an SSTable can fail while another handle still holds
//! it open. Compaction and snapshot installation journal superseded files in
//! `obsolete-files` before the replacement appears, so such files are never
//! loaded again and their deletion is retried later.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use takyonic_storage::obsolete::{self, ObsoleteRecord};
use takyonic_storage::{FileRemover, StdFileRemover, StorageEngine, OBSOLETE_JOURNAL_FILE};

type BoxResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp(label: &str) -> BoxResult<PathBuf> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "takyonic-obsolete-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn sstables(dir: &Path) -> BoxResult<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.starts_with("sst-") && name.ends_with(".sst") {
            names.insert(name);
        }
    }
    Ok(names)
}

fn wal_segments(dir: &Path) -> BoxResult<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name.starts_with("wal-") && name.ends_with(".log") {
            names.insert(name);
        }
    }
    Ok(names)
}

/// Simulates files that cannot be deleted (e.g. held open on Windows).
#[derive(Default)]
struct StuckFiles {
    stuck: Mutex<BTreeSet<String>>,
    failures: AtomicU64,
}

impl StuckFiles {
    fn hold(&self, names: impl IntoIterator<Item = String>) {
        if let Ok(mut stuck) = self.stuck.lock() {
            stuck.extend(names);
        }
    }
}

impl FileRemover for StuckFiles {
    fn remove(&self, path: &Path) -> io::Result<()> {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let stuck = self
            .stuck
            .lock()
            .map_err(|_| io::Error::other("poisoned"))?
            .contains(&name);
        if stuck {
            self.failures.fetch_add(1, Ordering::Relaxed);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "simulated: file is held open by another reader",
            ));
        }
        StdFileRemover.remove(path)
    }
}

fn put(engine: &StorageEngine, key: &str, value: &str) -> BoxResult<()> {
    let mut tx = engine.begin_read_write();
    tx.put(key.as_bytes().to_vec(), value.as_bytes().to_vec())?;
    tx.commit()?;
    Ok(())
}

fn get(engine: &StorageEngine, key: &str) -> BoxResult<Option<Vec<u8>>> {
    let tx = engine.begin_read_only();
    let value = tx.get(key.as_bytes())?;
    tx.rollback()?;
    Ok(value)
}

/// Builds two SSTables: the older holds `victim=v1`, the newer its
/// tombstone. Returns the older table's name.
fn version_then_tombstone(engine: &StorageEngine, dir: &Path) -> BoxResult<String> {
    put(engine, "keep", "1")?;
    put(engine, "victim", "v1")?;
    engine.flush()?;
    let first = sstables(dir)?;
    assert_eq!(first.len(), 1);
    let mut tx = engine.begin_read_write();
    tx.delete(b"victim".to_vec())?;
    tx.commit()?;
    engine.flush()?;
    assert_eq!(sstables(dir)?.len(), 2);
    first
        .into_iter()
        .next()
        .ok_or_else(|| "first SSTable missing".into())
}

#[test]
fn failed_delete_after_compaction_never_resurrects_old_versions() -> BoxResult<()> {
    let dir = temp("compaction")?;
    {
        let engine = StorageEngine::open(&dir)?;
        let oldest = version_then_tombstone(&engine, &dir)?;
        let remover = Arc::new(StuckFiles::default());
        remover.hold([oldest.clone()]);
        engine.set_file_remover(remover.clone())?;

        // The tombstone table is deleted, the table with `victim=v1` is not.
        assert!(engine.compact()?.is_some());
        assert!(remover.failures.load(Ordering::Relaxed) >= 1);
        assert!(
            dir.join(&oldest).exists(),
            "simulated failure must keep the file"
        );
        assert_eq!(engine.pending_obsolete_files()?, 1);
        assert_eq!(get(&engine, "victim")?, None);
        assert_eq!(get(&engine, "keep")?, Some(b"1".to_vec()));

        // A later flush retries, but the file is still held open.
        put(&engine, "later", "x")?;
        engine.flush()?;
        assert!(dir.join(&oldest).exists());
        assert_eq!(engine.pending_obsolete_files()?, 1);
        // Abrupt "crash" with the superseded table still on disk.
    }

    // Startup itself may still fail to delete it: the table must be excluded
    // from loading regardless.
    let resolution = obsolete::resolve(&dir, &FailAll)?;
    assert_eq!(resolution.pending, 1);
    assert_eq!(resolution.excluded_tables.len(), 1);
    assert_eq!(sstables(&dir)?.len(), 3);

    let reopened = StorageEngine::open(&dir)?;
    assert_eq!(
        get(&reopened, "victim")?,
        None,
        "deleted version resurfaced from a superseded SSTable after restart"
    );
    assert_eq!(get(&reopened, "keep")?, Some(b"1".to_vec()));
    assert_eq!(get(&reopened, "later")?, Some(b"x".to_vec()));
    assert_eq!(reopened.pending_obsolete_files()?, 0);
    assert_eq!(
        sstables(&dir)?.len(),
        2,
        "startup deletes the superseded table"
    );
    assert!(!dir.join(OBSOLETE_JOURNAL_FILE).exists());
    drop(reopened);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn failed_delete_is_retried_once_the_file_is_released() -> BoxResult<()> {
    let dir = temp("retry")?;
    let engine = StorageEngine::open(&dir)?;
    let oldest = version_then_tombstone(&engine, &dir)?;
    let remover = Arc::new(StuckFiles::default());
    remover.hold([oldest.clone()]);
    engine.set_file_remover(remover)?;
    assert!(engine.compact()?.is_some());
    assert_eq!(engine.pending_obsolete_files()?, 1);

    // The "reader" releases the file; the next flush finishes the deletion.
    engine.set_file_remover(Arc::new(StdFileRemover))?;
    put(&engine, "later", "x")?;
    engine.flush()?;
    assert_eq!(engine.pending_obsolete_files()?, 0);
    assert!(!dir.join(&oldest).exists());
    assert!(!dir.join(OBSOLETE_JOURNAL_FILE).exists());
    assert_eq!(get(&engine, "victim")?, None);
    drop(engine);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn installed_snapshot_with_failed_deletes_survives_reopen() -> BoxResult<()> {
    let source_dir = temp("snap-source")?;
    let target_dir = temp("snap-target")?;
    let source = StorageEngine::open(&source_dir)?;
    put(&source, "snap", "new")?;
    let image = source.export_snapshot()?;
    {
        let target = StorageEngine::open(&target_dir)?;
        put(&target, "stale", "old")?;
        target.flush()?;
        put(&target, "unflushed", "old")?;
        let remover = Arc::new(StuckFiles::default());
        // Both the old SSTable and the WAL holding `unflushed` stay stuck.
        remover.hold(sstables(&target_dir)?);
        remover.hold(wal_segments(&target_dir)?);
        target.set_file_remover(remover)?;
        target.install_snapshot(&image)?;
        assert_eq!(get(&target, "stale")?, None);
        assert_eq!(get(&target, "unflushed")?, None);
        assert_eq!(get(&target, "snap")?, Some(b"new".to_vec()));
        assert_eq!(target.pending_obsolete_files()?, 2);
        // Abrupt "crash" right after installation.
    }
    // Superseded WAL segments that cannot be deleted must never be replayed.
    let resolution = obsolete::resolve(&target_dir, &FailAll)?;
    assert!(resolution.undeleted_wal_upto.is_some());
    let reopened = StorageEngine::open(&target_dir)?;
    assert_eq!(
        get(&reopened, "stale")?,
        None,
        "superseded SSTable reloaded"
    );
    assert_eq!(
        get(&reopened, "unflushed")?,
        None,
        "superseded WAL replayed"
    );
    assert_eq!(get(&reopened, "snap")?, Some(b"new".to_vec()));
    assert_eq!(reopened.pending_obsolete_files()?, 0);
    put(&reopened, "after", "1")?;
    drop(reopened);
    let again = StorageEngine::open(&target_dir)?;
    assert_eq!(get(&again, "after")?, Some(b"1".to_vec()));
    assert_eq!(get(&again, "snap")?, Some(b"new".to_vec()));
    drop(again);
    drop(source);
    let _ = fs::remove_dir_all(&source_dir);
    let _ = fs::remove_dir_all(&target_dir);
    Ok(())
}

#[test]
fn record_without_output_is_void_and_partial_files_are_removed() -> BoxResult<()> {
    let dir = temp("void")?;
    {
        let engine = StorageEngine::open(&dir)?;
        put(&engine, "kept", "1")?;
        engine.flush()?;
    }
    // Crash between journaling a replacement and its output appearing.
    let tables = sstables(&dir)?.into_iter().collect::<Vec<_>>();
    obsolete::append_record(
        &dir,
        ObsoleteRecord {
            output: "sst-00000000000000000099-L01.sst".to_owned(),
            wal_upto: None,
            tables,
        },
    )?;
    fs::write(dir.join("sst-00000000000000000099-L01.sst.tmp"), b"partial")?;
    let reopened = StorageEngine::open(&dir)?;
    assert_eq!(get(&reopened, "kept")?, Some(b"1".to_vec()));
    assert!(!dir.join(OBSOLETE_JOURNAL_FILE).exists());
    assert!(!dir.join("sst-00000000000000000099-L01.sst.tmp").exists());
    drop(reopened);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

struct FailAll;

impl FileRemover for FailAll {
    fn remove(&self, _path: &Path) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "simulated"))
    }
}
