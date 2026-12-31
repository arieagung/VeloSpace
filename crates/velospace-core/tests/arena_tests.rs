//! Milestone 1 Black-Box Acceptance & Regression Tests for `velospace-core::arena`.
//!
//! Verifies:
//! 1. Compile-time & runtime ABI/on-disk layout invariants (`FileNode`, `VspHeader`, `DirectoryTableMeta`, zero pointers).
//! 2. 2,000,000-node allocation across `ChunkedNodeArena` 64 MB boundaries without relocating Chunk 0,
//!    plus `.vsp` persistence & reopen roundtrip.
//! 3. Crash-safe double-buffered header recovery (< 20 ms) when the latest slot (`commit_seq = 5` / Slot B)
//!    is corrupted on disk.
//! 4. `StringPool` 64 MB chunk boundary non-splitting + reopen, `PendingWorkQueue` FIFO/wrap persistence,
//!    and `ExclusionRecord` blob roundtrip + checksum verification.
//! 5. Strict User-SID + `NT AUTHORITY\SYSTEM` DACL enforcement & independent Win32 ACE inspection.

use core::ffi::c_void;
use core::mem::{align_of, offset_of, size_of};
use core::sync::atomic::{AtomicU64, Ordering};
use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytemuck::{Pod, Zeroable};
use velospace_core::arena::acl::{
    apply_strict_user_system_dacl, default_sessions_dir, ensure_sessions_dir_with_acl,
    session_file_path, verify_strict_user_system_dacl,
};
use velospace_core::arena::header::{
    VSP_HEADER_CHECKSUM_OFFSET, select_commit_target_slot, select_latest_valid_header,
};
use velospace_core::arena::{decode_exclusion_blob, encode_exclusion_blob};
use velospace_core::{
    ACTIVE_ENGINE_DIR_TRAVERSAL, DATA_CHUNKS_START_OFFSET, DirectoryTableMeta,
    EXCLUSION_KIND_EXACT_NODE, EXCLUSION_KIND_FOLDER_NAME, EXCLUSION_KIND_GLOB,
    EXCLUSION_KIND_PATH_PREFIX, ExclusionRecord, FileNode, HEADER_SLOT_A_OFFSET,
    HEADER_SLOT_B_OFFSET, NODE_CHUNK_BYTES, NODE_CHUNK_CAPACITY, NODE_FLAG_DIR_SCANNED,
    NODE_FLAG_IS_DIR, NO_NODE, SESSION_STATE_PAUSED_CLEAN,
    SESSION_STATE_SCANNING, STRING_CHUNK_BYTES, VSP_FORMAT_VERSION, VSP_HEADER_SIZE, VSP_MAGIC,
    VspError, VspHeader, VspSessionFile, WORK_QUEUE_CAPACITY,
};
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, CreateWellKnownSid,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl,
    GetTokenInformation, INHERITED_ACE, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinUsersSid,
    WinLocalSystemSid, WinWorldSid,
};
use windows::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::PCWSTR;

// ---------------------------------------------------------------------------
// 1. Compile-time layout assertions (SPEC §5.2 & §5.4)
// ---------------------------------------------------------------------------

const _: () = assert!(size_of::<FileNode>() == 64);
const _: () = assert!(align_of::<FileNode>() == 64);
const _: () = assert!(offset_of!(FileNode, logical_size) == 0);
const _: () = assert!(offset_of!(FileNode, allocated_size) == 8);
const _: () = assert!(offset_of!(FileNode, parent_idx) == 16);
const _: () = assert!(offset_of!(FileNode, first_child_idx) == 20);
const _: () = assert!(offset_of!(FileNode, next_sibling_idx) == 24);
const _: () = assert!(offset_of!(FileNode, name_offset) == 28);
const _: () = assert!(offset_of!(FileNode, descendant_files) == 32);
const _: () = assert!(offset_of!(FileNode, descendant_dirs) == 36);
const _: () = assert!(offset_of!(FileNode, mtime_unix_sec) == 40);
const _: () = assert!(offset_of!(FileNode, file_id_64) == 48);
const _: () = assert!(offset_of!(FileNode, name_len) == 56);
const _: () = assert!(offset_of!(FileNode, ext_id) == 58);
const _: () = assert!(offset_of!(FileNode, flags) == 60);

const _: () = assert!(size_of::<VspHeader>() == 4096);
const _: () = assert!(align_of::<VspHeader>() == 4096);
const _: () = assert!(offset_of!(VspHeader, header_xxh3_checksum) == 504);
const _: () = assert!(VSP_HEADER_CHECKSUM_OFFSET == 504);
const _: () = assert!(offset_of!(VspHeader, page_padding) == 512);
const _: () = assert!(size_of::<DirectoryTableMeta>() == 256);

fn assert_pod_and_zeroable<T: Pod + Zeroable>() {}

// ---------------------------------------------------------------------------
// Unique temp directory guard (cleans up .vsp files even on test panic)
// ---------------------------------------------------------------------------

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("velospace_arena_test_{prefix}_{pid}_{seq}_{nanos}"));
        std::fs::create_dir_all(&path).expect("create unique temp test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn make_deterministic_node(i: u32) -> FileNode {
    FileNode {
        logical_size: (u64::from(i) * 17) + 13,
        allocated_size: (u64::from(i) * 32) + 4096,
        parent_idx: if i == 0 { NO_NODE } else { i - 1 },
        first_child_idx: if i < 1_999_999 { i + 1 } else { NO_NODE },
        next_sibling_idx: NO_NODE,
        name_offset: i.saturating_mul(16),
        descendant_files: if i == 0 { 1_999_999 } else { 0 },
        descendant_dirs: if i == 0 { 1 } else { 0 },
        mtime_unix_sec: 1_700_000_000 + i64::from(i),
        file_id_64: u64::from(i) ^ 0xA5A5_5A5A_1234_0000,
        name_len: ((i % 200) + 1) as u16,
        ext_id: (i % 512) as u16,
        flags: if i == 0 {
            NODE_FLAG_IS_DIR | NODE_FLAG_DIR_SCANNED
        } else {
            0
        },
    }
}

// ---------------------------------------------------------------------------
// Test 1: Compile-time & runtime layout, zero-pointer, Pod/XXH3 invariants
// ---------------------------------------------------------------------------

#[test]
fn layout_and_zero_pointer_invariants() {
    assert_pod_and_zeroable::<FileNode>();
    assert_pod_and_zeroable::<VspHeader>();
    assert_pod_and_zeroable::<DirectoryTableMeta>();

    assert_eq!(size_of::<FileNode>(), 64);
    assert_eq!(align_of::<FileNode>(), 64);
    assert_eq!(size_of::<VspHeader>(), VSP_HEADER_SIZE);
    assert_eq!(align_of::<VspHeader>(), VSP_HEADER_SIZE);
    assert_eq!(offset_of!(VspHeader, header_xxh3_checksum), 504);
    assert_eq!(size_of::<DirectoryTableMeta>(), 256);

    assert_eq!(NODE_CHUNK_CAPACITY, 1_048_576);
    assert_eq!(NODE_CHUNK_BYTES, 64 * 1024 * 1024);
    assert_eq!(STRING_CHUNK_BYTES, 64 * 1024 * 1024);
    assert_eq!(DATA_CHUNKS_START_OFFSET, 0x0104_2000);

    // Verify zero pointers & relative u32 sentinel links in FileNode.
    let empty_node = FileNode::new_empty();
    assert_eq!(empty_node.parent_idx, NO_NODE);
    assert_eq!(empty_node.first_child_idx, NO_NODE);
    assert_eq!(empty_node.next_sibling_idx, NO_NODE);
    assert_eq!(empty_node.name_offset, 0);
    assert_eq!(empty_node.name_len, 0);

    // Verify Pod roundtrip on VspHeader & checksum computation over [0..504].
    let hdr = VspHeader::new(r"C:\ScanTarget", 0xCAFE_BABE_1234_5678);
    assert_eq!(hdr.magic, VSP_MAGIC);
    assert_eq!(hdr.format_version, VSP_FORMAT_VERSION);
    assert_eq!(hdr.active_engine, ACTIVE_ENGINE_DIR_TRAVERSAL);
    assert!(hdr.is_valid());
    let raw = bytemuck::bytes_of(&hdr);
    assert_eq!(raw.len(), 4096);
    let roundtrip: &VspHeader = bytemuck::from_bytes(raw);
    assert_eq!(roundtrip.header_xxh3_checksum, hdr.header_xxh3_checksum);
    assert_eq!(roundtrip.root_path_utf16_string(), r"C:\ScanTarget");
}

// ---------------------------------------------------------------------------
// Test 2: 2,000,000-node allocation across chunk boundaries + reopen roundtrip
// ---------------------------------------------------------------------------

#[test]
fn two_million_nodes_cross_chunk_pointer_stability_and_reopen() {
    let temp_dir = TempTestDir::new("2m_nodes");
    let vsp_path = temp_dir.file("two_million.vsp");
    const TOTAL_NODES: u32 = 2_000_000;

    let initial_chunk0_ptr: usize;
    let initial_chunk1_ptr: usize;

    {
        let session =
            VspSessionFile::create_new(&vsp_path, r"D:\MassiveDataset", 0x1122_3344_5566_7788)
                .expect("create_new 2M session");

        // Allocate Node 0 and capture Chunk 0 base pointer immediately.
        let idx0 = session
            .alloc_node(make_deterministic_node(0))
            .expect("alloc node 0");
        assert_eq!(idx0, 0);

        let chunk0_ptr = session.node_arena().chunk_base_ptr(0);
        assert!(!chunk0_ptr.is_null(), "Chunk 0 must be mapped after node 0");
        assert_eq!(session.node_arena().chunk_count(), 1);
        initial_chunk0_ptr = chunk0_ptr as usize;

        // Allocate nodes 1..=1_048_575 (still within Chunk 0).
        for i in 1..(NODE_CHUNK_CAPACITY as u32) {
            let idx = session
                .alloc_node(make_deterministic_node(i))
                .expect("alloc node in chunk 0");
            assert_eq!(idx, i);
        }
        assert_eq!(session.node_arena().chunk_count(), 1);
        assert_eq!(
            session.node_arena().chunk_base_ptr(0) as usize,
            initial_chunk0_ptr,
            "Chunk 0 pointer must remain unchanged up to node 1,048,575"
        );

        // Cross the 1,048,576 boundary into Chunk 1.
        let boundary_idx = session
            .alloc_node(make_deterministic_node(NODE_CHUNK_CAPACITY as u32))
            .expect("alloc boundary node 1_048_576");
        assert_eq!(boundary_idx, NODE_CHUNK_CAPACITY as u32);
        assert_eq!(session.node_arena().chunk_count(), 2);
        assert_eq!(
            session.node_arena().chunk_base_ptr(0) as usize,
            initial_chunk0_ptr,
            "Chunk 0 base pointer MUST NEVER move when Chunk 1 is mapped"
        );

        let chunk1_ptr = session.node_arena().chunk_base_ptr(1);
        assert!(!chunk1_ptr.is_null(), "Chunk 1 must be mapped");
        initial_chunk1_ptr = chunk1_ptr as usize;
        assert_ne!(initial_chunk0_ptr, initial_chunk1_ptr);

        // Allocate remaining nodes up to 2,000,000.
        for i in ((NODE_CHUNK_CAPACITY as u32) + 1)..TOTAL_NODES {
            let idx = session
                .alloc_node(make_deterministic_node(i))
                .expect("alloc node in chunk 1");
            assert_eq!(idx, i);
        }

        assert_eq!(session.node_arena().node_count(), TOTAL_NODES);
        assert!(session.node_arena().chunk_count() >= 2);
        assert_eq!(session.node_arena().chunk_count(), 2);
        assert_eq!(
            session.node_arena().chunk_base_ptr(0) as usize,
            initial_chunk0_ptr,
            "Chunk 0 pointer must still be identical after 2,000,000 allocations"
        );
        assert_eq!(
            session.node_arena().chunk_base_ptr(1) as usize,
            initial_chunk1_ptr
        );
        assert_eq!(
            session.node_arena().node_ptr(0) as usize,
            initial_chunk0_ptr
        );
        assert_eq!(
            session.node_arena().node_ptr(NODE_CHUNK_CAPACITY as u32) as usize,
            initial_chunk1_ptr
        );

        // Spot-check nodes across Chunk 0 and Chunk 1 before commit.
        for &idx in &[
            0,
            1,
            500_000,
            NODE_CHUNK_CAPACITY as u32 - 1,
            NODE_CHUNK_CAPACITY as u32,
            NODE_CHUNK_CAPACITY as u32 + 1,
            1_500_000,
            TOTAL_NODES - 1,
        ] {
            assert_eq!(
                session.node_arena().read_node(idx),
                Some(make_deterministic_node(idx)),
                "pre-commit mismatch at node {idx}"
            );
        }

        let seq = session.commit_paused_clean().expect("commit 2M session");
        assert_eq!(seq, 2);
    }

    // Reopen from disk and verify node_count == 2_000_000 and identical contents.
    {
        let reopened = VspSessionFile::open_existing(&vsp_path).expect("reopen 2M session");
        assert_eq!(reopened.header().node_count, TOTAL_NODES);
        assert_eq!(reopened.header().session_state, SESSION_STATE_PAUSED_CLEAN);
        assert_eq!(reopened.node_arena().node_count(), TOTAL_NODES);
        assert_eq!(reopened.node_arena().chunk_count(), 2);

        // Verify Chunk 0 & Chunk 1 nodes systematically across the entire 2M range.
        for i in 0..TOTAL_NODES {
            let actual = reopened
                .node_arena()
                .get(i)
                .expect("every allocated node 0..2_000_000 must exist after reopen");
            let expected = make_deterministic_node(i);
            assert_eq!(*actual, expected, "node mismatch after reopen at index {i}");
        }
        assert!(reopened.node_arena().get(TOTAL_NODES).is_none());
    }
}

// ---------------------------------------------------------------------------
// Test 3: Power-loss corruption of commit_seq = 5 (and Slot B = 6) -> <20ms recovery
// ---------------------------------------------------------------------------

#[test]
fn power_loss_corrupt_latest_header_slot_recovers_in_under_20ms() {
    let temp_dir = TempTestDir::new("power_loss_hdr");

    // Part A: Commit 5 times (`commit_seq = 1..=5`), inspect exact slot assignment,
    // corrupt the `commit_seq = 5` slot on disk, and verify recovery to `commit_seq = 4` in < 20 ms.
    let vsp_seq5 = temp_dir.file("corrupt_seq5.vsp");
    {
        let session =
            VspSessionFile::create_new(&vsp_seq5, r"C:\PowerLossSeq5", 0xDEAD_BEEF_0000_0005)
                .expect("create seq5 session");

        // Commit 1 is written by `create_new` into Slot A.
        assert_eq!(session.read_slot_a().commit_seq, 1);
        assert!(!session.read_slot_b().is_valid());

        // Commit 2 -> Slot B, Commit 3 -> Slot A, Commit 4 -> Slot B, Commit 5 -> Slot A.
        for expected_seq in 2..=5u64 {
            let mut node = FileNode::new_empty();
            node.allocated_size = expected_seq * 4096;
            node.logical_size = expected_seq * 1024;
            let idx = session.alloc_node(node).expect("alloc per-commit node");
            session.pending_queue().push(idx).expect("push node");
            let seq = session.flush_and_commit().expect("flush_and_commit");
            assert_eq!(seq, expected_seq);
        }

        let slot_a = session.read_slot_a();
        let slot_b = session.read_slot_b();
        assert!(slot_a.is_valid());
        assert!(slot_b.is_valid());
        assert_eq!(
            slot_a.commit_seq, 5,
            "Slot A holds commit_seq = 5 (odd commits 1, 3, 5)"
        );
        assert_eq!(
            slot_b.commit_seq, 4,
            "Slot B holds commit_seq = 4 (even commits 2, 4)"
        );
        assert_eq!(slot_a.node_count, 4);
        assert_eq!(slot_b.node_count, 3);
    }

    // Corrupt the `commit_seq = 5` header slot (Slot A at 0x0000) directly on disk.
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&vsp_seq5)
            .expect("open vsp_seq5 for corruption");
        f.seek(SeekFrom::Start(HEADER_SLOT_A_OFFSET))
            .expect("seek Slot A");
        // Corrupt magic + commit_seq + payload bytes inside [0..512].
        let garbage: [u8; 128] = core::array::from_fn(|i| (i as u8).wrapping_mul(73) ^ 0xA7);
        f.write_all(&garbage).expect("write garbage to Slot A");
        f.seek(SeekFrom::Start(HEADER_SLOT_A_OFFSET + 504))
            .expect("seek Slot A checksum");
        f.write_all(&[0xFFu8; 8]).expect("corrupt checksum");
        f.flush().expect("flush corrupted file");
    }

    {
        let start = Instant::now();
        let reopened = VspSessionFile::open_existing(&vsp_seq5).expect("recover from Slot B");
        let elapsed = start.elapsed();
        eprintln!(
            "[M1 Gate] Power-loss recovery (commit_seq=5 corrupted -> commit_seq=4): {:.3} ms",
            elapsed.as_secs_f64() * 1000.0
        );
        assert!(
            elapsed < Duration::from_millis(20),
            "Recovery took {:?}, expected < 20 ms",
            elapsed
        );

        assert!(!reopened.read_slot_a().is_valid());
        assert!(reopened.read_slot_b().is_valid());
        assert_eq!(reopened.header().commit_seq, 4);
        assert_eq!(reopened.header().node_count, 3);
        assert_eq!(reopened.node_arena().node_count(), 3);
        assert_eq!(reopened.pending_queue().drain_to_vec(), vec![0, 1, 2]);
    }

    // Part B: Specifically test Slot B (`0x1000`) holding the latest commit (`commit_seq = 6`)
    // and corrupting Slot B (`0x1000`) directly on disk -> recovers `commit_seq = 5` from Slot A in < 20 ms.
    let vsp_slot_b = temp_dir.file("corrupt_slot_b_seq6.vsp");
    {
        let session =
            VspSessionFile::create_new(&vsp_slot_b, r"C:\PowerLossSlotB", 0xDEAD_BEEF_0000_0006)
                .expect("create seq6 session");

        for expected_seq in 2..=6u64 {
            let mut node = FileNode::new_empty();
            node.allocated_size = expected_seq * 8192;
            let _ = session.alloc_node(node).expect("alloc node");
            let seq = if expected_seq == 5 {
                session.commit_paused_clean().expect("commit seq 5")
            } else {
                session.flush_and_commit().expect("flush_and_commit")
            };
            assert_eq!(seq, expected_seq);
        }

        assert_eq!(session.read_slot_a().commit_seq, 5);
        assert_eq!(session.read_slot_b().commit_seq, 6);
    }

    // Corrupt Header Slot B (`0x1000`) directly on disk.
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&vsp_slot_b)
            .expect("open vsp_slot_b for corruption");
        f.seek(SeekFrom::Start(HEADER_SLOT_B_OFFSET + 16))
            .expect("seek Slot B commit_seq");
        let random_like: [u8; 256] = core::array::from_fn(|i| (i as u8).wrapping_mul(37) ^ 0x5C);
        f.write_all(&random_like).expect("corrupt Slot B");
        f.flush().expect("flush Slot B corruption");
    }

    {
        let start = Instant::now();
        let reopened = VspSessionFile::open_existing(&vsp_slot_b).expect("recover from Slot A");
        let elapsed = start.elapsed();
        eprintln!(
            "[M1 Gate] Power-loss recovery (Slot B commit_seq=6 corrupted -> Slot A commit_seq=5): {:.3} ms",
            elapsed.as_secs_f64() * 1000.0
        );
        assert!(
            elapsed < Duration::from_millis(20),
            "Slot B recovery took {:?}, expected < 20 ms",
            elapsed
        );

        assert!(reopened.read_slot_a().is_valid());
        assert!(!reopened.read_slot_b().is_valid());
        assert_eq!(reopened.header().commit_seq, 5);
        assert_eq!(reopened.header().session_state, SESSION_STATE_PAUSED_CLEAN);
        assert_eq!(reopened.node_arena().node_count(), 4);

        // Next commit after recovery must target the invalid Slot B and advance commit_seq to 6.
        let (target_slot, next_seq) =
            select_commit_target_slot(&reopened.read_slot_a(), &reopened.read_slot_b());
        assert_eq!(target_slot, 1);
        assert_eq!(next_seq, 6);
        let committed_seq = reopened.flush_and_commit().expect("heal Slot B");
        assert_eq!(committed_seq, 6);
        assert!(reopened.read_slot_b().is_valid());
    }

    // Part C: If BOTH slots are corrupted, `open_existing` must fail cleanly with CorruptHeader.
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&vsp_slot_b)
            .expect("open for dual corruption");
        f.seek(SeekFrom::Start(HEADER_SLOT_A_OFFSET)).unwrap();
        f.write_all(&[0x00u8; 32]).unwrap();
        f.seek(SeekFrom::Start(HEADER_SLOT_B_OFFSET)).unwrap();
        f.write_all(&[0x00u8; 32]).unwrap();
        f.flush().unwrap();
    }
    let err = VspSessionFile::open_existing(&vsp_slot_b).err().unwrap();
    assert!(
        matches!(err, VspError::CorruptHeader(_)),
        "expected CorruptHeader when both slots invalid, got {err:?}"
    );

    // Also verify select_latest_valid_header tie-breaking & fallback directly.
    let mut a = VspHeader::new(r"C:\A", 1);
    a.commit_seq = 10;
    a.update_checksum();
    let mut b = VspHeader::new(r"C:\B", 2);
    b.commit_seq = 11;
    b.update_checksum();
    assert_eq!(select_latest_valid_header(&a, &b).unwrap().1, 1);
    b.commit_seq = 999; // invalidates XXH3 checksum
    assert_eq!(select_latest_valid_header(&a, &b).unwrap().1, 0);
}

// ---------------------------------------------------------------------------
// Test 4: StringPool cross-chunk boundary + PendingWorkQueue + ExclusionBlob
// ---------------------------------------------------------------------------

#[test]
fn string_pool_cross_chunk_no_split_and_reopen() {
    let temp_dir = TempTestDir::new("string_pool_64mb");
    let vsp_path = temp_dir.file("string_pool.vsp");

    // 1024 strings of 65,535 bytes = 67,107,840 bytes, leaving exactly 1,024 bytes in Chunk 0.
    const CHUNK0_FILL_COUNT: usize = 1024;
    const FILL_LEN: usize = u16::MAX as usize; // 65_535
    let first_str = format!("FIRST_{}", "a".repeat(FILL_LEN - 6));
    let filler_str = "b".repeat(FILL_LEN);
    let last_chunk0_str = format!("{}_LAST_IN_CHUNK0", "c".repeat(FILL_LEN - 15));
    let boundary_str = format!("NO_SPLIT_ACROSS_64MB_{}", "Z".repeat(2027)); // 2,048 bytes > 1,024 left
    let trailing_utf8 = "after_boundary_🦀_日本語.bin";

    let off_first: u32;
    let off_last_c0: u32;
    let off_boundary: u32;
    let off_trailing: u32;
    let expected_bytes_used: u64;

    {
        let session =
            VspSessionFile::create_new(&vsp_path, r"E:\StringPoolTest", 0x9988_7766_5544_3322)
                .expect("create string_pool session");

        // Empty string returns offset 0 without growing, > u16::MAX returns InvalidArgument.
        assert_eq!(session.alloc_str("").unwrap(), 0);
        assert_eq!(session.string_pool().get_str(0, 0), Some(""));
        let too_long = vec![b'x'; (u16::MAX as usize) + 1];
        assert!(matches!(
            session.alloc_bytes(&too_long),
            Err(VspError::InvalidArgument(_))
        ));

        off_first = session.alloc_str(&first_str).expect("alloc first_str");
        assert_eq!(off_first, 0);
        let chunk0_ptr = session.string_pool().chunk_base_ptr(0);
        assert!(!chunk0_ptr.is_null());
        assert_eq!(session.string_pool().chunk_count(), 1);

        for _ in 1..(CHUNK0_FILL_COUNT - 1) {
            let _ = session.alloc_str(&filler_str).expect("alloc filler_str");
        }
        off_last_c0 = session
            .alloc_str(&last_chunk0_str)
            .expect("alloc last_chunk0_str");
        assert_eq!(
            session.string_pool().bytes_used(),
            (CHUNK0_FILL_COUNT * FILL_LEN) as u64
        );
        assert_eq!(session.string_pool().chunk_count(), 1);

        // Next string (2,048 bytes) cannot fit in remaining 1,024 bytes of Chunk 0:
        // must jump cleanly to Chunk 1 offset `STRING_CHUNK_BYTES` (67,108,864) with zero split.
        off_boundary = session
            .alloc_str(&boundary_str)
            .expect("alloc boundary_str in Chunk 1");
        assert_eq!(off_boundary as usize, STRING_CHUNK_BYTES);
        assert_eq!(session.string_pool().chunk_count(), 2);
        assert_eq!(
            session.string_pool().chunk_base_ptr(0),
            chunk0_ptr,
            "StringPool Chunk 0 pointer must remain stationary"
        );

        off_trailing = session
            .alloc_str(trailing_utf8)
            .expect("alloc trailing_utf8 in Chunk 1");
        assert_eq!(
            off_trailing as usize,
            STRING_CHUNK_BYTES + boundary_str.len()
        );
        expected_bytes_used = session.string_pool().bytes_used();

        assert_eq!(
            session
                .string_pool()
                .get_str(off_boundary, boundary_str.len() as u16),
            Some(boundary_str.as_str())
        );
        assert_eq!(
            session
                .string_pool()
                .get_str(off_trailing, trailing_utf8.len() as u16),
            Some(trailing_utf8)
        );

        session.flush_and_commit().expect("commit string_pool");
    }

    {
        let reopened = VspSessionFile::open_existing(&vsp_path).expect("reopen string_pool");
        assert_eq!(reopened.string_pool().chunk_count(), 2);
        assert_eq!(reopened.string_pool().bytes_used(), expected_bytes_used);
        assert_eq!(
            reopened.string_pool().get_str(off_first, first_str.len() as u16),
            Some(first_str.as_str())
        );
        assert_eq!(
            reopened
                .string_pool()
                .get_str(off_last_c0, last_chunk0_str.len() as u16),
            Some(last_chunk0_str.as_str())
        );
        assert_eq!(
            reopened
                .string_pool()
                .get_str(off_boundary, boundary_str.len() as u16),
            Some(boundary_str.as_str())
        );
        assert_eq!(
            reopened
                .string_pool()
                .get_str(off_trailing, trailing_utf8.len() as u16),
            Some(trailing_utf8)
        );
    }
}

#[test]
fn pending_work_queue_and_exclusion_blob_persistence() {
    let temp_dir = TempTestDir::new("queue_and_excl");
    let vsp_path = temp_dir.file("queue_excl.vsp");

    let long_root = format!(r"\\?\C:\{}", "VeryLongSegment_".repeat(25));
    let expected_records = vec![
        ExclusionRecord::new(1, EXCLUSION_KIND_EXACT_NODE, 42, 1_048_576, r"C:\Build\Obj"),
        ExclusionRecord::new(2, EXCLUSION_KIND_FOLDER_NAME, NO_NODE, 0, "node_modules"),
        ExclusionRecord::new(
            3,
            EXCLUSION_KIND_PATH_PREFIX,
            NO_NODE,
            98_765_432_100,
            r"D:\Archives\日本語_フォルダ",
        ),
        ExclusionRecord::new(4, EXCLUSION_KIND_GLOB, NO_NODE, 512, "**/*.tmp"),
    ];

    {
        let session =
            VspSessionFile::create_new(&vsp_path, &long_root, 0x4455_6677_8899_AABB)
                .expect("create queue_excl session");

        // Exercise PendingWorkQueue push, pop, drain_from_iter, drain_to_vec, and wrap-around.
        let q = session.pending_queue();
        assert_eq!(q.capacity(), WORK_QUEUE_CAPACITY);
        assert!(q.is_empty());

        assert!(q.drain_from_iter([10u32, 20, 30]).unwrap());
        assert_eq!(q.len(), 3);
        assert_eq!(q.pop(), Some(10));
        assert_eq!(q.drain_to_vec(), vec![20, 30]);
        assert!(q.is_empty());

        // Test ring wrap-around across WORK_QUEUE_CAPACITY boundary and persist across reopen.
        let near_end = (WORK_QUEUE_CAPACITY as u32) - 2;
        q.restore_cursors(near_end, near_end);
        for item in [101u32, 202, 303, 404, 505] {
            q.push(item).expect("push wrapped item");
        }
        assert_eq!(q.pop(), Some(101));
        assert_eq!(q.len(), 4);
        assert_eq!(q.cursors(), (near_end + 1, near_end + 5));

        // Persist ExclusionRecords and directory metadata.
        session
            .set_exclusion_records(&expected_records)
            .expect("set_exclusion_records");
        session.update_header(|hdr| {
            hdr.excluded_total_bytes = 98_766_481_188;
            hdr.session_state = SESSION_STATE_SCANNING;
        });
        session.update_directory_meta(|meta| {
            meta.scanned_files = 12_345;
            meta.scanned_dirs = 678;
        });

        session.flush_and_commit().expect("commit queue_excl");
    }

    {
        let reopened = VspSessionFile::open_existing(&vsp_path).expect("reopen queue_excl");
        assert_eq!(reopened.full_root_path(), long_root);
        assert_eq!(reopened.header().excluded_rule_count, 4);
        assert_eq!(reopened.header().excluded_total_bytes, 98_766_481_188);
        assert_eq!(reopened.directory_meta().scanned_files, 12_345);
        assert_eq!(reopened.directory_meta().scanned_dirs, 678);
        assert_ne!(reopened.directory_meta().exclusion_blob_xxh3, 0);

        let restored_records = reopened
            .read_exclusion_records()
            .expect("read_exclusion_records");
        assert_eq!(restored_records, expected_records);

        let q = reopened.pending_queue();
        assert_eq!(q.len(), 4);
        assert_eq!(q.pop(), Some(202));
        assert_eq!(q.pop(), Some(303));
        assert_eq!(q.pop(), Some(404));
        assert_eq!(q.pop(), Some(505));
        assert_eq!(q.pop(), None);
        assert!(q.is_empty());
    }

    // Verify ExclusionBlob checksum tamper detection directly.
    let mut blob = [0u8; 4096];
    let (blob_len, blob_xxh3) = encode_exclusion_blob(&expected_records, &mut blob).unwrap();
    assert_eq!(
        decode_exclusion_blob(&blob, expected_records.len() as u32, blob_len, blob_xxh3).unwrap(),
        expected_records
    );
    blob[0] ^= 0x01;
    let err = decode_exclusion_blob(&blob, expected_records.len() as u32, blob_len, blob_xxh3)
        .unwrap_err();
    assert!(matches!(err, VspError::CorruptExclusionBlob(_)));
}

// ---------------------------------------------------------------------------
// Test 5: Strict User-SID + SYSTEM DACL verification (no Everyone / Users ACE)
// ---------------------------------------------------------------------------

struct HandleCloser(HANDLE);
impl Drop for HandleCloser {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct LocalAllocCloser(*mut c_void);
impl Drop for LocalAllocCloser {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0)));
            }
        }
    }
}

/// Independently queries the Win32 DACL on `path` and asserts:
/// - `SE_DACL_PROTECTED` is set (inheritance blocked)
/// - No ACE has `INHERITED_ACE`
/// - Neither `Everyone` (`WinWorldSid`) nor `BUILTIN\Users` (`WinBuiltinUsersSid`) is present
/// - Only the current user SID and `NT AUTHORITY\SYSTEM` (`WinLocalSystemSid`) are granted `FILE_ALL_ACCESS`
fn assert_independent_strict_win32_dacl(path: &Path) {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(core::iter::once(0))
        .collect();

    let mut p_dacl: *mut ACL = core::ptr::null_mut();
    let mut p_sd = PSECURITY_DESCRIPTOR::default();
    let err = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(wide.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut p_dacl),
            None,
            &mut p_sd,
        )
    };
    assert_eq!(err, ERROR_SUCCESS, "GetNamedSecurityInfoW failed on {path:?}");
    let _sd_guard = LocalAllocCloser(p_sd.0);
    assert!(!p_dacl.is_null(), "DACL must not be null");

    let mut control: u16 = 0;
    let mut rev: u32 = 0;
    unsafe { GetSecurityDescriptorControl(p_sd, &mut control, &mut rev) }
        .expect("GetSecurityDescriptorControl");
    assert_ne!(
        control & SE_DACL_PROTECTED.0,
        0,
        "SE_DACL_PROTECTED must be set on {path:?}"
    );

    // Obtain current process user SID + well-known SIDs for SYSTEM, Everyone, BUILTIN\Users.
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .expect("OpenProcessToken");
    let _tok_guard = HandleCloser(token);
    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    let mut tok_buf = vec![0u8; needed as usize];
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(tok_buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .expect("GetTokenInformation(TokenUser)");
    let current_user_sid = unsafe { (*(tok_buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };

    let mut sys_buf = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut sys_sz = sys_buf.len() as u32;
    unsafe {
        CreateWellKnownSid(
            WinLocalSystemSid,
            None,
            Some(PSID(sys_buf.as_mut_ptr().cast())),
            &mut sys_sz,
        )
    }
    .expect("WinLocalSystemSid");
    let sys_sid = PSID(sys_buf.as_mut_ptr().cast());

    let mut world_buf = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut world_sz = world_buf.len() as u32;
    unsafe {
        CreateWellKnownSid(
            WinWorldSid,
            None,
            Some(PSID(world_buf.as_mut_ptr().cast())),
            &mut world_sz,
        )
    }
    .expect("WinWorldSid");
    let world_sid = PSID(world_buf.as_mut_ptr().cast());

    let mut users_buf = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut users_sz = users_buf.len() as u32;
    unsafe {
        CreateWellKnownSid(
            WinBuiltinUsersSid,
            None,
            Some(PSID(users_buf.as_mut_ptr().cast())),
            &mut users_sz,
        )
    }
    .expect("WinBuiltinUsersSid");
    let users_sid = PSID(users_buf.as_mut_ptr().cast());

    let mut acl_info = ACL_SIZE_INFORMATION::default();
    unsafe {
        GetAclInformation(
            p_dacl,
            (&raw mut acl_info).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    }
    .expect("GetAclInformation");
    assert!(acl_info.AceCount >= 1);
    assert!(acl_info.AceCount <= 2);

    let mut saw_user = false;
    let mut saw_sys = false;
    for i in 0..acl_info.AceCount {
        let mut p_ace: *mut c_void = core::ptr::null_mut();
        unsafe { GetAce(p_dacl, i, &mut p_ace) }.expect("GetAce");
        let ace = unsafe { &*p_ace.cast::<ACCESS_ALLOWED_ACE>() };
        assert_eq!(
            u32::from(ace.Header.AceFlags) & INHERITED_ACE.0,
            0,
            "Inherited ACE must be stripped on {path:?}"
        );
        assert_eq!(ace.Header.AceType, 0, "Expected ACCESS_ALLOWED_ACE");
        let ace_sid = PSID((&raw const ace.SidStart).cast_mut().cast());
        assert!(
            unsafe { EqualSid(ace_sid, world_sid).is_err() },
            "Everyone (WinWorldSid) ACE must NOT be present on {path:?}"
        );
        assert!(
            unsafe { EqualSid(ace_sid, users_sid).is_err() },
            "BUILTIN\\Users ACE must NOT be present on {path:?}"
        );
        assert_eq!(ace.Mask & FILE_ALL_ACCESS.0, FILE_ALL_ACCESS.0);

        if unsafe { EqualSid(ace_sid, current_user_sid).is_ok() } {
            saw_user = true;
        }
        if unsafe { EqualSid(ace_sid, sys_sid).is_ok() } {
            saw_sys = true;
        }
    }
    assert!(saw_user && saw_sys, "Expected both current user SID and SYSTEM SID on {path:?}");
}

#[test]
fn strict_user_and_system_dacl_enforcement_and_no_world_or_users_aces() {
    let temp_dir = TempTestDir::new("strict_acl");
    let sessions_dir = temp_dir.path().join("VeloSpace").join("Sessions");

    // 1. ensure_sessions_dir_with_acl creates directory and applies strict User + SYSTEM DACL.
    ensure_sessions_dir_with_acl(&sessions_dir).expect("ensure_sessions_dir_with_acl");
    assert!(verify_strict_user_system_dacl(&sessions_dir).expect("verify dir DACL"));
    assert_independent_strict_win32_dacl(&sessions_dir);

    // 2. VspSessionFile::create_new applies strict DACL to the .vsp file.
    let vsp_path = session_file_path(&sessions_dir, 0xABCD_1234, r"C:\Users\Test");
    {
        let _session =
            VspSessionFile::create_new(&vsp_path, r"C:\Users\Test", 0xABCD_1234)
                .expect("create_new with strict ACL");
        assert!(verify_strict_user_system_dacl(&vsp_path).expect("verify vsp DACL"));
        assert_independent_strict_win32_dacl(&vsp_path);
    }

    // 3. apply_strict_user_system_dacl strips inherited ACEs on a normal pre-existing file.
    let plain_file = temp_dir.file("plain_inherited.vsp");
    std::fs::write(&plain_file, b"placeholder").expect("write plain file");
    apply_strict_user_system_dacl(&plain_file).expect("apply_strict_user_system_dacl");
    assert!(verify_strict_user_system_dacl(&plain_file).expect("verify plain file DACL"));
    assert_independent_strict_win32_dacl(&plain_file);

    // 4. Verify session_file_path normalization & default_sessions_dir path convention.
    assert_eq!(
        session_file_path(&sessions_dir, 0x42, r"  C:\Work\Proj "),
        session_file_path(&sessions_dir, 0x42, r"c:\work\proj")
    );
    let default_dir = default_sessions_dir().expect("default_sessions_dir");
    assert!(default_dir.ends_with(Path::new("VeloSpace").join("Sessions")));
}
