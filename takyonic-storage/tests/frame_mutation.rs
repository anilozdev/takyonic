//! 5,632 deterministic mutations across compressed frames, LZ4 token streams,
//! `TKSNAPV1` images, WAL frames, and SSTable footers/indexes.

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_core::Mutator;
use takyonic_storage::{
    compress, decode_block_frame, decode_frame, decompress, CompressionCodec, SnapshotData,
    SsTableBuilder, SsTableReader, WalFrame, WalOp,
};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp() -> Result<PathBuf, Box<dyn Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("takyonic-mutation-{}-{id}", std::process::id()));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn frame_seed() -> Result<Vec<u8>, Box<dyn Error>> {
    let mut raw = Vec::new();
    for index in 0..256_u32 {
        raw.extend_from_slice(format!("key:{index:04}=value-{index:04}|status=OK\n").as_bytes());
    }
    let (frame, codec) = takyonic_storage::encode_block_frame(&raw, CompressionCodec::Lz4Fast)?;
    assert_eq!(codec, CompressionCodec::Lz4Fast);
    Ok(frame)
}

#[test]
fn compressed_frames_survive_2048_mutations() -> Result<(), Box<dyn Error>> {
    let seed = frame_seed()?;
    let mut mutator = Mutator::new(0x4C5A3446_52414D45);
    for case in 0..2048 {
        let bytes = mutator.mutate(&seed, case);
        let _ = decode_block_frame(&bytes);
    }
    Ok(())
}

#[test]
fn lz4_token_streams_survive_1024_mutations() -> Result<(), Box<dyn Error>> {
    let seed = compress(&vec![b'a'; 4096]);
    let mut mutator = Mutator::new(0x4C5A3454_4F4B454E);
    for case in 0..1024 {
        let bytes = mutator.mutate(&seed, case);
        let _ = decompress(&bytes, 4096);
        let _ = decompress(&bytes, usize::MAX);
    }
    Ok(())
}

#[test]
fn snapshots_survive_1024_mutations() -> Result<(), Box<dyn Error>> {
    let snapshot = SnapshotData {
        read_ts: 1234,
        entries: vec![
            (b"_sys/catalog/users".to_vec(), vec![1, 2, 3, 4]),
            (b"users:alice".to_vec(), b"value".to_vec()),
            (b"_idx/sec/1/1/key".to_vec(), Vec::new()),
        ],
    };
    let seed = snapshot.to_bytes()?;
    let mut mutator = Mutator::new(0x544B534E_41505631);
    for case in 0..1024 {
        let bytes = mutator.mutate(&seed, case);
        let _ = SnapshotData::from_bytes(&bytes);
    }
    Ok(())
}

#[test]
fn wal_frames_survive_1024_mutations() -> Result<(), Box<dyn Error>> {
    let frame = WalFrame::new(1, 2, WalOp::Put, 9, b"key", b"value");
    let mut seed = Vec::new();
    frame.encode_into(&mut seed)?;
    let mut mutator = Mutator::new(0x544B574C_4652414D);
    for case in 0..1024 {
        let bytes = mutator.mutate(&seed, case);
        let _ = decode_frame(&bytes, 0, 0);
    }
    Ok(())
}

#[test]
fn sstable_footers_and_indexes_survive_512_mutations() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let mut builder = SsTableBuilder::new(256);
    for index in 0..64_u32 {
        builder.add(
            format!("key:{index:04}").as_bytes(),
            Some(format!("value-{index:04}").as_bytes()),
            u64::from(index),
            u64::from(index),
        );
    }
    let meta = builder.finish(&dir, 1, 0)?;
    let seed = fs::read(&meta.path)?;
    let mut mutator = Mutator::new(0x544B5353_5441424C);
    for case in 0..512 {
        let bytes = mutator.mutate(&seed, case);
        let path = dir.join(format!("sst-{case:020}-L00.sst"));
        fs::write(&path, &bytes)?;
        if let Ok(reader) = SsTableReader::open(&path) {
            let _ = reader.iter_entries();
        }
        let _ = fs::remove_file(&path);
    }
    fs::remove_dir_all(&dir)?;
    Ok(())
}
