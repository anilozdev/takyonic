//! TCP end-to-end Raft `InstallSnapshot` delivery across live nodes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use takyonic_net::embedded::Takyonic;
use takyonic_net::protocol::crc32;
use takyonic_net::raft::{
    QueryStateMachine, RaftConfig, RaftMessage, RaftNode, RaftTransport, TcpRaftTransport,
};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp(label: &str) -> PathBuf {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "takyonic-raft-tcp-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&path);
    path
}

#[test]
fn tcp_install_snapshot_converges_lagging_follower(
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let leader_dir = temp("leader");
    let follower_dir = temp("follower");
    let leader_db = Takyonic::open(&leader_dir)?;
    let follower_db = Takyonic::open(&follower_dir)?;

    leader_db.execute("CREATE TABLE t FLEXIBLE (id STRING)")?;
    leader_db.execute("INSERT INTO t (id) VALUES ('a'), ('b'), ('c')")?;
    let snapshot = leader_db.engine().export_snapshot()?;
    assert!(!snapshot.is_empty());

    let config = RaftConfig {
        snapshot_threshold_entries: 4,
        snapshot_chunk_bytes: 8,
    };
    let follower = Arc::new(Mutex::new(RaftNode::new_with_config(2, vec![1], config)));
    let mut server = TcpRaftTransport::bind("127.0.0.1:0".parse()?, HashMap::new())?;
    let address = server.local_addr()?;
    let client = TcpRaftTransport::new(HashMap::from([(2_u64, address)]));
    let nodes: Arc<Mutex<HashMap<u64, Arc<Mutex<RaftNode>>>>> =
        Arc::new(Mutex::new(HashMap::from([(2_u64, Arc::clone(&follower))])));
    server.start_server(Arc::clone(&nodes))?;

    // Deliver the snapshot as CRC32-verified, chunked frames over TCP.
    let chunk_size = config.snapshot_chunk_bytes;
    let checksum = crc32(&snapshot);
    for (index, part) in snapshot.chunks(chunk_size).enumerate() {
        let offset = (index * chunk_size) as u64;
        client.send(
            1,
            2,
            RaftMessage::InstallSnapshot {
                term: 3,
                leader_id: 1,
                last_included_index: 5,
                last_included_term: 2,
                offset,
                data: part.to_vec(),
                done: offset as usize + part.len() >= snapshot.len(),
                crc32: checksum,
            },
        );
    }

    let mut machine = QueryStateMachine::new(follower_db.clone());
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        {
            let mut guard = follower
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.apply_to(&mut machine)?;
            if guard.snapshot_last_index() == 5 {
                break;
            }
        }
        if Instant::now() >= deadline {
            return Err("follower did not install TCP snapshot".into());
        }
        thread::sleep(Duration::from_millis(5));
    }

    let rows = follower_db.query("SELECT id FROM t")?;
    assert_eq!(rows.len(), 3);
    assert_eq!(leader_db.query("SELECT id FROM t")?.len(), 3);
    server.shutdown();
    let _ = std::fs::remove_dir_all(&leader_dir);
    let _ = std::fs::remove_dir_all(&follower_dir);
    Ok(())
}

#[test]
fn tcp_frames_arriving_after_accept_are_not_dropped(
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;
    use std::net::TcpStream;
    use takyonic_net::protocol::{Frame, MessageType};
    use takyonic_net::raft::serialize_message;

    let leader_dir = temp("late-leader");
    let follower_dir = temp("late-follower");
    let leader_db = Takyonic::open(&leader_dir)?;
    let follower_db = Takyonic::open(&follower_dir)?;
    leader_db.execute("CREATE TABLE t FLEXIBLE (id STRING)")?;
    leader_db.execute("INSERT INTO t (id) VALUES ('late')")?;
    let snapshot = leader_db.engine().export_snapshot()?;

    let follower = Arc::new(Mutex::new(RaftNode::new_with_config(
        2,
        vec![1],
        RaftConfig::default(),
    )));
    let mut server = TcpRaftTransport::bind("127.0.0.1:0".parse()?, HashMap::new())?;
    let address = server.local_addr()?;
    let nodes: Arc<Mutex<HashMap<u64, Arc<Mutex<RaftNode>>>>> =
        Arc::new(Mutex::new(HashMap::from([(2_u64, Arc::clone(&follower))])));
    server.start_server(Arc::clone(&nodes))?;

    // Connect first and let the server accept, then send the frame late. The
    // accepted socket must be blocking with a read timeout, not inherit the
    // listener's non-blocking mode and drop the frame.
    let mut stream = TcpStream::connect(address)?;
    thread::sleep(Duration::from_millis(250));
    let mut payload = 2_u64.to_le_bytes().to_vec();
    payload.extend_from_slice(&serialize_message(&RaftMessage::InstallSnapshot {
        term: 3,
        leader_id: 1,
        last_included_index: 7,
        last_included_term: 2,
        offset: 0,
        data: snapshot.clone(),
        done: true,
        crc32: crc32(&snapshot),
    }));
    stream.write_all(&Frame::encode(MessageType::Execute, 2, &payload)?)?;
    stream.flush()?;

    let mut machine = QueryStateMachine::new(follower_db.clone());
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        {
            let mut guard = follower
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.apply_to(&mut machine)?;
            if guard.snapshot_last_index() == 7 {
                break;
            }
        }
        if Instant::now() >= deadline {
            return Err("late TCP frame was dropped by the raft accept loop".into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(follower_db.query("SELECT id FROM t")?.len(), 1);
    server.shutdown();
    let _ = std::fs::remove_dir_all(&leader_dir);
    let _ = std::fs::remove_dir_all(&follower_dir);
    Ok(())
}
