//! Durable journal of superseded SSTables and WAL segments.
//!
//! Replacing files (compaction, snapshot installation) is a two-step
//! operation: the replacement is written and then the superseded files are
//! deleted. Deletion can fail (for example on Windows while another handle
//! still has the file open) or be interrupted by a crash. Superseded files
//! must never be loaded again, otherwise versions or tombstones removed by the
//! replacement could resurface after a restart.
//!
//! Before the replacement becomes visible under its final name, a record is
//! appended to `obsolete-files` (written atomically via a temporary file and
//! rename). A record is conditional on its output: once the output file
//! exists, every listed input is obsolete; if the output never appeared (a
//! crash before its atomic rename) the record is void. Startup resolves the
//! journal before replaying the WAL or loading SSTables, and pending deletions
//! are retried until they succeed.
//!
//! Journal line format (file names never contain tabs or commas):
//!
//! ```text
//! <output-file>\t<wal-segment-upper-bound or '-'>\t<table-file>,<table-file>,...
//! ```

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;

use crate::error::{Result, StorageError};
use crate::wal::segment_path;

/// Journal file name inside the database directory.
pub const OBSOLETE_JOURNAL_FILE: &str = "obsolete-files";

const JOURNAL_TMP_FILE: &str = "obsolete-files.tmp";

/// Deletes superseded files; replaceable so tests can simulate failures.
pub trait FileRemover: Send + Sync {
    /// Removes `path`. A missing file must be reported as success.
    ///
    /// # Errors
    ///
    /// Returns the I/O error that prevented deletion.
    fn remove(&self, path: &Path) -> std::io::Result<()>;
}

/// [`FileRemover`] backed by [`std::fs::remove_file`].
#[derive(Clone, Copy, Debug, Default)]
pub struct StdFileRemover;

impl FileRemover for StdFileRemover {
    fn remove(&self, path: &Path) -> std::io::Result<()> {
        match fs::remove_file(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

/// One conditional replacement: once `output` exists, `tables` and the WAL
/// segments up to `wal_upto` are obsolete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObsoleteRecord {
    /// File name of the replacement SSTable.
    pub output: String,
    /// Highest superseded WAL segment id, if any.
    pub wal_upto: Option<u64>,
    /// File names of superseded SSTables.
    pub tables: Vec<String>,
}

impl ObsoleteRecord {
    fn encode(&self) -> String {
        let wal = self
            .wal_upto
            .map_or_else(|| "-".to_owned(), |id| id.to_string());
        format!("{}\t{}\t{}\n", self.output, wal, self.tables.join(","))
    }

    fn decode(line: &str) -> Result<Self> {
        let corrupt = || StorageError::Corruption {
            reason: format!("malformed {OBSOLETE_JOURNAL_FILE} line: {line:?}"),
        };
        let mut parts = line.split('\t');
        let output = parts.next().filter(|s| !s.is_empty()).ok_or_else(corrupt)?;
        let wal = parts.next().ok_or_else(corrupt)?;
        let tables = parts.next().unwrap_or("");
        if parts.next().is_some() || !is_plain_name(output) {
            return Err(corrupt());
        }
        let wal_upto = if wal == "-" {
            None
        } else {
            Some(wal.parse::<u64>().map_err(|_| corrupt())?)
        };
        let tables = tables
            .split(',')
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if !tables.iter().all(|name| is_plain_name(name)) {
            return Err(corrupt());
        }
        Ok(Self {
            output: output.to_owned(),
            wal_upto,
            tables,
        })
    }
}

/// Only bare file names are accepted so a damaged journal can never point
/// outside the database directory.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\\', '\t', ',']) && name != "." && name != ".."
}

/// Reads every record from the journal (empty when it does not exist).
///
/// # Errors
///
/// Returns an error if the journal cannot be read or is malformed.
pub fn load_journal(dir: &Path) -> Result<Vec<ObsoleteRecord>> {
    let text = match fs::read_to_string(dir.join(OBSOLETE_JOURNAL_FILE)) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(ObsoleteRecord::decode)
        .collect()
}

/// Atomically replaces the journal with `records` (removing it when empty).
///
/// # Errors
///
/// Returns an error if the journal cannot be written durably.
pub fn store_journal(dir: &Path, records: &[ObsoleteRecord]) -> Result<()> {
    let path = dir.join(OBSOLETE_JOURNAL_FILE);
    if records.is_empty() {
        return match fs::remove_file(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        };
    }
    let tmp = dir.join(JOURNAL_TMP_FILE);
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&tmp)?;
    for record in records {
        file.write_all(record.encode().as_bytes())?;
    }
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &path)?;
    sync_dir(dir)
}

/// Makes renames inside `dir` durable where the platform supports it.
///
/// # Errors
///
/// Returns an error if the directory cannot be synced.
pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

/// Appends `record` durably before its output becomes visible.
///
/// # Errors
///
/// Returns an error if the journal cannot be read or written.
pub fn append_record(dir: &Path, record: ObsoleteRecord) -> Result<()> {
    let mut records = load_journal(dir)?;
    records.push(record);
    store_journal(dir, &records)
}

/// Removes the record whose output is `output` (used when the replacement
/// failed before its output appeared).
///
/// # Errors
///
/// Returns an error if the journal cannot be read or written.
pub fn discard_record(dir: &Path, output: &str) -> Result<()> {
    let mut records = load_journal(dir)?;
    let before = records.len();
    records.retain(|record| record.output != output);
    if records.len() != before {
        store_journal(dir, &records)?;
    }
    Ok(())
}

/// Outcome of resolving the journal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resolution {
    /// SSTable file names that are obsolete and must not be loaded.
    pub excluded_tables: BTreeSet<String>,
    /// Files whose deletion failed and will be retried later.
    pub pending: usize,
    /// Highest superseded WAL segment that could not be deleted, if any.
    /// Such segments must not be replayed.
    pub undeleted_wal_upto: Option<u64>,
}

/// Applies every effective record: deletes superseded files (via `remover`),
/// drops fully applied or void records and rewrites the journal.
///
/// # Errors
///
/// Returns an error if the journal cannot be read or rewritten.
pub fn resolve(dir: &Path, remover: &dyn FileRemover) -> Result<Resolution> {
    let records = load_journal(dir)?;
    if records.is_empty() {
        return Ok(Resolution::default());
    }
    let mut resolution = Resolution::default();
    let mut remaining = Vec::new();
    for record in records {
        if !dir.join(&record.output).exists() {
            // The replacement never became visible: the record is void and
            // the inputs remain authoritative.
            continue;
        }
        let mut left = Vec::new();
        for table in &record.tables {
            resolution.excluded_tables.insert(table.clone());
            if remover.remove(&dir.join(table)).is_err() {
                left.push(table.clone());
            }
        }
        let mut wal_left = None;
        if let Some(upto) = record.wal_upto {
            if remove_segments_up_to(dir, upto, remover).is_err() {
                wal_left = Some(upto);
                resolution.undeleted_wal_upto = Some(
                    resolution
                        .undeleted_wal_upto
                        .map_or(upto, |prev| prev.max(upto)),
                );
            }
        }
        if !left.is_empty() || wal_left.is_some() {
            resolution.pending += left.len() + usize::from(wal_left.is_some());
            remaining.push(ObsoleteRecord {
                output: record.output,
                wal_upto: wal_left,
                tables: left,
            });
        }
    }
    store_journal(dir, &remaining)?;
    Ok(resolution)
}

fn remove_segments_up_to(dir: &Path, upto: u64, remover: &dyn FileRemover) -> Result<()> {
    let mut failed = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(id) = name
            .strip_prefix("wal-")
            .and_then(|rest| rest.strip_suffix(".log"))
            .and_then(|digits| digits.parse::<u64>().ok())
        else {
            continue;
        };
        if id <= upto && remover.remove(&segment_path(dir, id)).is_err() {
            failed = true;
        }
    }
    if failed {
        Err(StorageError::Corruption {
            reason: "superseded WAL segment could not be deleted".to_owned(),
        })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_reject_paths() -> Result<()> {
        let record = ObsoleteRecord {
            output: "sst-00000000000000000003-L01.sst".to_owned(),
            wal_upto: Some(7),
            tables: vec!["a.sst".to_owned(), "b.sst".to_owned()],
        };
        assert_eq!(
            ObsoleteRecord::decode(record.encode().trim_end_matches('\n'))?,
            record
        );
        let empty = ObsoleteRecord {
            output: "x.sst".to_owned(),
            wal_upto: None,
            tables: Vec::new(),
        };
        assert_eq!(
            ObsoleteRecord::decode(empty.encode().trim_end_matches('\n'))?,
            empty
        );
        assert!(ObsoleteRecord::decode("../x\t-\ta.sst").is_err());
        assert!(ObsoleteRecord::decode("x.sst\t-\t../../etc").is_err());
        assert!(ObsoleteRecord::decode("x.sst\tseven\ta.sst").is_err());
        assert!(ObsoleteRecord::decode("x.sst").is_err());
        Ok(())
    }
}
