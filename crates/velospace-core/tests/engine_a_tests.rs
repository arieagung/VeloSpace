//! Milestone 3 Black-Box Acceptance & Regression Tests for `velospace-core`:
//! Engine A (`$MFT` + Windows 11 `IoRing` registered-buffer async reads, zero-alloc
//! MFT record parser, placeholder parents/extensions, WOF/cloud/hardlink/ADS/system-folder
//! handling, cold resume, `< 10 ms` Engine B fallback, and ignored elevated `C:\` gate).

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::fs::File;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use velospace_core::engine_dir::cloud_reparse::{
    IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK, IO_REPARSE_TAG_WOF,
};
use velospace_core::engine_dir::{EngineBContext, NoopExclusionFilter, NoopExtRecorder};
use velospace_core::engine_mft::{
    EngineARunOutcome, EngineAVolumeProbe, FailingRawVolumeOpener, IORING_BUFFER_BYTES,
    IORING_BUFFER_COUNT, IoRingBufferPool, IoRingRawVolumeSource, MftChunkSource,
    MftExtent, MftStreamOutcome, OwnedVolumeHandle, RawVolumeOpener,
    SPARSE_LCN, SyntheticMftSource, Win32RawVolumeOpener, apply_usa_fixup,
    run_engine_a_stream,
};
use velospace_core::privileges::is_elevated_with_backup_privilege;
use velospace_core::session::ScanSession;
use velospace_core::{
    ACTIVE_ENGINE_DIR_TRAVERSAL, ACTIVE_ENGINE_RAW_MFT, FileNode, NODE_FLAG_IS_CLOUD_ONLINE,
    NODE_FLAG_IS_DIR, NODE_FLAG_IS_HARDLINK_EXTRA, NODE_FLAG_IS_REPARSE_POINT,
    NODE_FLAG_IS_SYSTEM_PROTECTED, NODE_FLAG_PLACEHOLDER, SESSION_STATE_COMPLETED,
    SESSION_STATE_PAUSED_CLEAN, VSP_FLAG_NEEDS_PARENT_LINK_PASS, VspError, VspSessionFile,
    WarningCode,
};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ,
    OPEN_EXISTING,
};
use windows::core::PCWSTR;

static NEXT_M3_DIR_ID: AtomicU64 = AtomicU64::new(1);

struct TempM3Dir {
    path: PathBuf,
}

impl TempM3Dir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = NEXT_M3_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("velospace_m3_{prefix}_{pid}_{seq}_{nanos}"));
        std::fs::create_dir_all(&path).expect("create temp M3 dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempM3Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

// ---------------------------------------------------------------------------
// Synthetic NTFS MFT Record Builders (1024-byte records with valid USA fixup)
// ---------------------------------------------------------------------------

const MFT_IN_USE: u16 = 0x0001;
const MFT_IS_DIR: u16 = 0x0002;

fn make_si_attr(file_attrs: u32, mtime_ft: i64) -> Vec<u8> {
    let mut si = vec![0u8; 72];
    si[0..4].copy_from_slice(&0x10u32.to_le_bytes());
    si[4..8].copy_from_slice(&72u32.to_le_bytes());
    si[16..20].copy_from_slice(&48u32.to_le_bytes());
    si[20..22].copy_from_slice(&24u16.to_le_bytes());
    si[24 + 8..24 + 16].copy_from_slice(&mtime_ft.to_le_bytes());
    si[24 + 0x20..24 + 0x24].copy_from_slice(&file_attrs.to_le_bytes());
    si
}

fn make_attr_list_attr() -> Vec<u8> {
    let mut al = vec![0u8; 32];
    al[0..4].copy_from_slice(&0x20u32.to_le_bytes());
    al[4..8].copy_from_slice(&32u32.to_le_bytes());
    al[16..20].copy_from_slice(&8u32.to_le_bytes());
    al[20..22].copy_from_slice(&24u16.to_le_bytes());
    al
}

fn make_fn_attr(parent_ref: u64, namespace: u8, name: &str) -> Vec<u8> {
    let u16s: Vec<u16> = name.encode_utf16().collect();
    let val_len = 0x42 + u16s.len() * 2;
    let attr_len = (24 + val_len + 7) & !7;
    let mut attr = vec![0u8; attr_len];
    attr[0..4].copy_from_slice(&0x30u32.to_le_bytes());
    attr[4..8].copy_from_slice(&(attr_len as u32).to_le_bytes());
    attr[16..20].copy_from_slice(&(val_len as u32).to_le_bytes());
    attr[20..22].copy_from_slice(&24u16.to_le_bytes());
    attr[24..32].copy_from_slice(&parent_ref.to_le_bytes());
    attr[24 + 0x40] = u16s.len() as u8;
    attr[24 + 0x41] = namespace;
    for (i, ch) in u16s.iter().enumerate() {
        attr[24 + 0x42 + i * 2..24 + 0x44 + i * 2].copy_from_slice(&ch.to_le_bytes());
    }
    attr
}

fn make_resident_data_attr(name: &str, data_len: u32) -> Vec<u8> {
    let u16s: Vec<u16> = name.encode_utf16().collect();
    let name_off = 24usize;
    let val_off = (name_off + u16s.len() * 2 + 7) & !7;
    let attr_len = (val_off + data_len as usize + 7) & !7;
    let mut attr = vec![0u8; attr_len];
    attr[0..4].copy_from_slice(&0x80u32.to_le_bytes());
    attr[4..8].copy_from_slice(&(attr_len as u32).to_le_bytes());
    attr[9] = u16s.len() as u8;
    attr[10..12].copy_from_slice(&(name_off as u16).to_le_bytes());
    attr[16..20].copy_from_slice(&data_len.to_le_bytes());
    attr[20..22].copy_from_slice(&(val_off as u16).to_le_bytes());
    for (i, ch) in u16s.iter().enumerate() {
        attr[name_off + i * 2..name_off + 2 + i * 2].copy_from_slice(&ch.to_le_bytes());
    }
    attr
}

fn make_nonres_data_attr(
    name: &str,
    lowest_vcn: u64,
    data_size: u64,
    alloc_size: u64,
    compressed_size: Option<u64>,
) -> Vec<u8> {
    let u16s: Vec<u16> = name.encode_utf16().collect();
    let hdr_sz = if compressed_size.is_some() { 0x48usize } else { 0x40usize };
    let name_off = hdr_sz;
    let map_off = (name_off + u16s.len() * 2 + 7) & !7;
    let attr_len = (map_off + 8) & !7;
    let mut attr = vec![0u8; attr_len];
    attr[0..4].copy_from_slice(&0x80u32.to_le_bytes());
    attr[4..8].copy_from_slice(&(attr_len as u32).to_le_bytes());
    attr[8] = 1; // non-resident
    attr[9] = u16s.len() as u8;
    attr[10..12].copy_from_slice(&(name_off as u16).to_le_bytes());
    attr[0x10..0x18].copy_from_slice(&lowest_vcn.to_le_bytes());
    attr[0x20..0x22].copy_from_slice(&(map_off as u16).to_le_bytes());
    attr[0x28..0x30].copy_from_slice(&alloc_size.to_le_bytes());
    attr[0x30..0x38].copy_from_slice(&data_size.to_le_bytes());
    if let Some(comp) = compressed_size {
        attr[0x22] = 4; // compression_unit > 0
        attr[0x40..0x48].copy_from_slice(&comp.to_le_bytes());
    }
    for (i, ch) in u16s.iter().enumerate() {
        attr[name_off + i * 2..name_off + 2 + i * 2].copy_from_slice(&ch.to_le_bytes());
    }
    attr
}

fn make_reparse_attr(tag: u32) -> Vec<u8> {
    let mut rp = vec![0u8; 32];
    rp[0..4].copy_from_slice(&0xC0u32.to_le_bytes());
    rp[4..8].copy_from_slice(&32u32.to_le_bytes());
    rp[16..20].copy_from_slice(&8u32.to_le_bytes());
    rp[20..22].copy_from_slice(&24u16.to_le_bytes());
    rp[24..28].copy_from_slice(&tag.to_le_bytes());
    rp
}

fn pack_mft_record(seq: u16, flags: u16, base_ref: u64, attrs: &[Vec<u8>]) -> [u8; 1024] {
    let mut rec = [0u8; 1024];
    rec[0..4].copy_from_slice(b"FILE");
    rec[4..6].copy_from_slice(&48u16.to_le_bytes());
    rec[6..8].copy_from_slice(&3u16.to_le_bytes()); // 1 USN + 2 sector entries
    rec[0x10..0x12].copy_from_slice(&seq.to_le_bytes());
    rec[0x14..0x16].copy_from_slice(&56u16.to_le_bytes());
    rec[0x16..0x18].copy_from_slice(&flags.to_le_bytes());

    let mut pos = 56usize;
    for a in attrs {
        assert!(pos + a.len() + 4 <= 1024, "synthetic MFT record overflow");
        rec[pos..pos + a.len()].copy_from_slice(a);
        pos += a.len();
    }
    rec[pos..pos + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    pos += 4;
    rec[0x18..0x1C].copy_from_slice(&(pos as u32).to_le_bytes());
    rec[0x1C..0x20].copy_from_slice(&1024u32.to_le_bytes());
    rec[0x20..0x28].copy_from_slice(&base_ref.to_le_bytes());

    let usn: u16 = 0x7E3C;
    let t0 = [rec[510], rec[511]];
    let t1 = [rec[1022], rec[1023]];
    rec[48..50].copy_from_slice(&usn.to_le_bytes());
    rec[50..52].copy_from_slice(&t0);
    rec[52..54].copy_from_slice(&t1);
    rec[510..512].copy_from_slice(&usn.to_le_bytes());
    rec[1022..1024].copy_from_slice(&usn.to_le_bytes());
    rec
}

struct SyntheticVolumeOpener {
    mft_bytes: Vec<u8>,
    chunk_bytes: usize,
}

impl RawVolumeOpener for SyntheticVolumeOpener {
    fn open_volume_for_mft(
        &self,
        _root_path: &str,
        _io_low_priority: bool,
    ) -> Result<EngineAVolumeProbe, VspError> {
        Ok(EngineAVolumeProbe {
            source: Box::new(SyntheticMftSource::with_chunk_size(
                self.mft_bytes.clone(),
                self.chunk_bytes,
            )),
            cluster_size_bytes: 4096,
            mft_record_size_bytes: 1024,
            mft_valid_data_length: self.mft_bytes.len() as u64,
            usn_journal_id: 0x1122_3344_5566_7788,
            last_recorded_usn: 987_654_321,
        })
    }
}

fn find_nodes_named(vsp: &VspSessionFile, target: &str) -> Vec<(u32, FileNode)> {
    let arena = vsp.node_arena();
    let pool = vsp.string_pool();
    let mut out = Vec::new();
    for idx in 0..arena.node_count() {
        if let Some(n) = arena.read_node(idx)
            && let Some(name) = pool.get_str(n.name_offset, n.name_len)
            && name == target
        {
            out.push((idx, n));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Test 1: Synthetic `$MFT` Full Feature Matrix + Cold-Resume Equivalence
// ---------------------------------------------------------------------------

#[test]
fn synthetic_mft_full_features_torn_record_and_cold_resume_equivalence() {
    let temp = TempM3Dir::new("syn_mft");
    let tree = temp.path().join("root");
    std::fs::create_dir_all(&tree).expect("create temp root");

    let valid_ft: i64 = 133_500_000_000_000_000;
    let mut mft = vec![0u8; 32 * 1024]; // FRN 0..31
    let mut put = |frn: usize, rec: [u8; 1024]| {
        mft[frn * 1024..(frn + 1) * 1024].copy_from_slice(&rec);
    };

    // FRN 0: `$MFT` system metadata file (logical = 32_768, alloc = 32_768)
    put(
        0,
        pack_mft_record(
            1,
            MFT_IN_USE,
            0,
            &[
                make_si_attr(FILE_ATTRIBUTE_SYSTEM.0, valid_ft),
                make_fn_attr(5, 3, "$MFT"),
                make_nonres_data_attr("", 0, 32_768, 32_768, None),
            ],
        ),
    );
    // FRN 5: Volume root `\`
    put(
        5,
        pack_mft_record(
            5,
            MFT_IN_USE | MFT_IS_DIR,
            0,
            &[make_si_attr(0x10, valid_ft), make_fn_attr(5, 3, ".")],
        ),
    );
    // FRN 6: `pagefile.sys` at root (system-protected, logical = 65_536, alloc = 65_536)
    put(
        6,
        pack_mft_record(
            1,
            MFT_IN_USE,
            0,
            &[
                make_si_attr(FILE_ATTRIBUTE_SYSTEM.0, valid_ft),
                make_fn_attr(5, 1, "pagefile.sys"),
                make_nonres_data_attr("", 0, 65_536, 65_536, None),
            ],
        ),
    );
    // FRN 7: `early_parent_dir` (parent FRN < child FRN 28)
    put(
        7,
        pack_mft_record(
            1,
            MFT_IN_USE | MFT_IS_DIR,
            0,
            &[make_si_attr(0x10, valid_ft), make_fn_attr(5, 1, "early_parent_dir")],
        ),
    );
    // FRN 9: Base record BEFORE pause boundary (`< 16`) with `$ATTRIBUTE_LIST`,
    //        whose extension record FRN 24 arrives AFTER cold resume (`>= 16`)!
    put(
        9,
        pack_mft_record(
            2,
            MFT_IN_USE,
            0,
            &[
                make_si_attr(0, valid_ft),
                make_attr_list_attr(),
                make_fn_attr(5, 1, "split_across_pause.bin"),
                make_nonres_data_attr("", 0, 8192, 8192, None),
            ],
        ),
    );
    // FRN 10: Extension arriving BEFORE base FRN 25 (`base_ref = 25 | (1 << 48)`)
    put(
        10,
        pack_mft_record(
            1,
            MFT_IN_USE,
            25u64 | (1u64 << 48),
            &[make_nonres_data_attr("", 0, 8192, 8192, None)],
        ),
    );
    // FRN 11: Child of placeholder parent FRN 22 (`WindowsApps`) arriving BEFORE FRN 22 and BEFORE pause!
    put(
        11,
        pack_mft_record(
            1,
            MFT_IN_USE,
            0,
            &[
                make_si_attr(0, valid_ft),
                make_fn_attr(22, 1, "appx.bin"),
                make_nonres_data_attr("", 0, 4096, 4096, None),
            ],
        ),
    );
    // FRN 12: Hardlinked file with DOS short name (`HL~1.BIN` must be ignored) + 2 Win32 links
    put(
        12,
        pack_mft_record(
            1,
            MFT_IN_USE,
            0,
            &[
                make_si_attr(0, valid_ft),
                make_fn_attr(5, 2, "HL~1.BIN"),
                make_fn_attr(5, 1, "hl_primary.bin"),
                make_fn_attr(7, 1, "hl_extra.bin"),
                make_nonres_data_attr("", 0, 10_000, 12_288, None),
            ],
        ),
    );
    // FRN 13: Unhydrated cloud file (`allocated_size` forced to 0 + `NODE_FLAG_IS_CLOUD_ONLINE`)
    put(
        13,
        pack_mft_record(
            1,
            MFT_IN_USE,
            0,
            &[
                make_si_attr(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0, valid_ft),
                make_fn_attr(5, 1, "cloud_video.mkv"),
                make_nonres_data_attr("", 0, 50_000, 65_536, None),
            ],
        ),
    );
    // FRN 14: Directory junction (`0xA0000003`) & FRN 15: Directory symlink (`0xA000000C`)
    put(
        14,
        pack_mft_record(
            1,
            MFT_IN_USE | MFT_IS_DIR,
            0,
            &[
                make_si_attr(FILE_ATTRIBUTE_REPARSE_POINT.0, valid_ft),
                make_fn_attr(5, 1, "junc_dir"),
                make_reparse_attr(IO_REPARSE_TAG_MOUNT_POINT),
            ],
        ),
    );
    put(
        15,
        pack_mft_record(
            1,
            MFT_IN_USE | MFT_IS_DIR,
            0,
            &[
                make_si_attr(FILE_ATTRIBUTE_REPARSE_POINT.0, valid_ft),
                make_fn_attr(5, 1, "symlink_dir"),
                make_reparse_attr(IO_REPARSE_TAG_SYMLINK),
            ],
        ),
    );
    // --- Pause boundary at FRN 16 ---
    // FRN 16: Resident file (`logical = 128, alloc = 0`)
    put(
        16,
        pack_mft_record(
            1,
            MFT_IN_USE,
            0,
            &[
                make_si_attr(0, valid_ft),
                make_fn_attr(5, 1, "resident_tiny.txt"),
                make_resident_data_attr("", 128),
            ],
        ),
    );
    // FRN 17: Compressed/sparse file (`alloc = 65_536, compressed_size = 16_384`)
    put(
        17,
        pack_mft_record(
            1,
            MFT_IN_USE,
            0,
            &[
                make_si_attr(0, valid_ft),
                make_fn_attr(5, 1, "compressed.log"),
                make_nonres_data_attr("", 0, 120_000, 65_536, Some(16_384)),
            ],
        ),
    );
    // FRN 18: `Windows` -> FRN 19: `WinSxS` (system-protected inheritance)
    put(
        18,
        pack_mft_record(
            1,
            MFT_IN_USE | MFT_IS_DIR,
            0,
            &[make_si_attr(0x10, valid_ft), make_fn_attr(5, 1, "Windows")],
        ),
    );
    put(
        19,
        pack_mft_record(
            1,
            MFT_IN_USE | MFT_IS_DIR,
            0,
            &[make_si_attr(0x10, valid_ft), make_fn_attr(18, 1, "WinSxS")],
        ),
    );
    // FRN 20: `System Volume Information` -> FRN 23: `{3808876b-...}` VSS snapshot file
    put(
        20,
        pack_mft_record(
            1,
            MFT_IN_USE | MFT_IS_DIR,
            0,
            &[
                make_si_attr(FILE_ATTRIBUTE_SYSTEM.0, valid_ft),
                make_fn_attr(5, 1, "System Volume Information"),
            ],
        ),
    );
    put(
        21,
        pack_mft_record(
            1,
            MFT_IN_USE | MFT_IS_DIR,
            0,
            &[make_si_attr(0x10, valid_ft), make_fn_attr(5, 1, "Program Files")],
        ),
    );
    put(
        22,
        pack_mft_record(
            1,
            MFT_IN_USE | MFT_IS_DIR,
            0,
            &[make_si_attr(0x10, valid_ft), make_fn_attr(21, 1, "WindowsApps")],
        ),
    );
    // FRN 23: CompactOS/WOF file inside `System Volume Information` (`logical = 80_000`, `alloc = 20_480`)
    put(
        23,
        pack_mft_record(
            1,
            MFT_IN_USE,
            0,
            &[
                make_si_attr(FILE_ATTRIBUTE_REPARSE_POINT.0, valid_ft),
                make_fn_attr(20, 1, "{3808876b-c176-4e48-b7ae-04046e6cc752}"),
                make_nonres_data_attr("", 0, 80_000, 0, None),
                make_nonres_data_attr("WofCompressedData", 0, 80_000, 65_536, Some(20_480)),
                make_reparse_attr(IO_REPARSE_TAG_WOF),
            ],
        ),
    );
    // FRN 24: Extension arriving AFTER pause boundary for base FRN 9 (`base_ref = 9 | (2 << 48)`)
    put(
        24,
        pack_mft_record(
            1,
            MFT_IN_USE,
            9u64 | (2u64 << 48),
            &[make_nonres_data_attr("extra_ads", 0, 4096, 4096, None)],
        ),
    );
    // FRN 25: Base file for extension FRN 10 & FRN 26
    put(
        25,
        pack_mft_record(
            1,
            MFT_IN_USE,
            0,
            &[
                make_si_attr(0, valid_ft),
                make_attr_list_attr(),
                make_fn_attr(5, 1, "split_big.dat"),
                make_nonres_data_attr("", 0, 4096, 4096, None),
            ],
        ),
    );
    // FRN 26: Extension arriving AFTER base FRN 25 (`lowest_vcn = 10` ignored, `ads` = +4096)
    put(
        26,
        pack_mft_record(
            1,
            MFT_IN_USE,
            25u64 | (1u64 << 48),
            &[
                make_nonres_data_attr("", 10, 9999, 9999, None),
                make_nonres_data_attr("ads", 0, 4096, 4096, None),
            ],
        ),
    );
    // FRN 27: Child under `Windows\WinSxS`
    put(
        27,
        pack_mft_record(
            1,
            MFT_IN_USE,
            0,
            &[
                make_si_attr(0, valid_ft),
                make_fn_attr(19, 1, "amd64_component.dll"),
                make_nonres_data_attr("", 0, 4096, 4096, None),
            ],
        ),
    );
    // FRN 28: Child under `early_parent_dir` (FRN 7 < FRN 28)
    put(
        28,
        pack_mft_record(
            1,
            MFT_IN_USE,
            0,
            &[
                make_si_attr(0, valid_ft),
                make_fn_attr(7, 1, "late_child.txt"),
                make_nonres_data_attr("", 0, 2000, 4096, None),
            ],
        ),
    );
    // FRN 29: Torn-sector record (sector 1 tail mismatch -> MUST be rejected!)
    let mut torn = pack_mft_record(
        1,
        MFT_IN_USE,
        0,
        &[
            make_si_attr(0, valid_ft),
            make_fn_attr(5, 1, "torn_ghost.bin"),
            make_nonres_data_attr("", 0, 999_999, 999_999, None),
        ],
    );
    torn[1022] ^= 0xFF;
    assert!(!apply_usa_fixup(&mut torn.clone()));
    put(29, torn);

    // Expected totals:
    // Allocated:
    //   FRN0(32768) + FRN6(65536) + FRN9+24(8192+4096=12288) + FRN11(4096) + FRN12(12288)
    // + FRN13(0) + FRN16(0) + FRN17(16384) + FRN23(20480) + FRN25+10+26(4096+8192+4096=16384)
    // + FRN27(4096) + FRN28(4096) = 188_416
    const EXPECTED_ALLOC: u64 =
        32_768 + 65_536 + 12_288 + 4_096 + 12_288 + 0 + 0 + 16_384 + 20_480 + 16_384 + 4_096 + 4_096;
    // Logical:
    //   FRN0(32768) + FRN6(65536) + FRN9+24(12288) + FRN11(4096) + FRN12_primary(10000) + FRN12_extra(10000)
    // + FRN13(50000) + FRN16(128) + FRN17(120000) + FRN23(80000) + FRN25+10+26(16384)
    // + FRN27(4096) + FRN28(2000) = 407_296
    const EXPECTED_LOGICAL: u64 = 32_768
        + 65_536
        + 12_288
        + 4_096
        + 10_000
        + 10_000
        + 50_000
        + 128
        + 120_000
        + 80_000
        + 16_384
        + 4_096
        + 2_000;

    let opener = Arc::new(SyntheticVolumeOpener {
        mft_bytes: mft,
        chunk_bytes: 16 * 1024, // 16 records in chunk 0 (0..16), 16 records in chunk 1 (16..32)
    });

    // 1. Uninterrupted Engine A synthetic scan.
    let vsp_full = temp.path().join("full.vsp");
    let full = ScanSession::start_with_vsp_and_mft_opener(
        &tree,
        &vsp_full,
        false,
        opener.clone(),
        true,
    )
    .expect("start uninterrupted synthetic Engine A");
    full.wait_until_finished();

    let full_tel = full.telemetry();
    let full_hash = full.tree_hash();
    eprintln!(
        "[M3 Gate] Synthetic MFT full scan: files={} dirs={} alloc={} logical={} hash={:#018x}",
        full_tel.scanned_files,
        full_tel.scanned_dirs,
        full_tel.total_allocated_bytes,
        full_tel.total_logical_bytes,
        full_hash
    );

    assert_eq!(full_tel.session_state, SESSION_STATE_COMPLETED);
    assert_eq!(full_tel.active_engine, ACTIVE_ENGINE_RAW_MFT);
    assert_eq!(full_tel.total_allocated_bytes, EXPECTED_ALLOC);
    assert_eq!(full_tel.total_logical_bytes, EXPECTED_LOGICAL);
    assert_eq!(
        full.vsp().header().flags & VSP_FLAG_NEEDS_PARENT_LINK_PASS,
        0
    );

    // Verify torn record & DOS short name never entered the arena.
    assert!(find_nodes_named(full.vsp(), "torn_ghost.bin").is_empty());
    assert!(find_nodes_named(full.vsp(), "HL~1.BIN").is_empty());

    // Verify specific feature flags & sizes.
    for idx in 0..full.vsp().node_arena().node_count() {
        let n = full.vsp().node_arena().read_node(idx).unwrap();
        assert_eq!(
            n.flags & NODE_FLAG_PLACEHOLDER,
            0,
            "unresolved placeholder at node {idx}"
        );
    }

    let hl_p = find_nodes_named(full.vsp(), "hl_primary.bin");
    assert_eq!(hl_p.len(), 1);
    assert_eq!(hl_p[0].1.allocated_size, 12_288);
    assert_eq!(hl_p[0].1.flags & NODE_FLAG_IS_HARDLINK_EXTRA, 0);

    let hl_e = find_nodes_named(full.vsp(), "hl_extra.bin");
    assert_eq!(hl_e.len(), 1);
    assert_eq!(hl_e[0].1.allocated_size, 0);
    assert_eq!(hl_e[0].1.logical_size, 10_000);
    assert_ne!(hl_e[0].1.flags & NODE_FLAG_IS_HARDLINK_EXTRA, 0);

    let cloud = find_nodes_named(full.vsp(), "cloud_video.mkv");
    assert_eq!(cloud.len(), 1);
    assert_eq!(cloud[0].1.allocated_size, 0);
    assert_ne!(cloud[0].1.flags & NODE_FLAG_IS_CLOUD_ONLINE, 0);

    let wof = find_nodes_named(full.vsp(), "{3808876b-c176-4e48-b7ae-04046e6cc752}");
    assert_eq!(wof.len(), 1);
    assert_eq!(wof[0].1.logical_size, 80_000);
    assert_eq!(wof[0].1.allocated_size, 20_480);
    assert_eq!(wof[0].1.flags & NODE_FLAG_IS_REPARSE_POINT, 0);
    assert_ne!(wof[0].1.flags & NODE_FLAG_IS_SYSTEM_PROTECTED, 0);

    let comp = find_nodes_named(full.vsp(), "compressed.log");
    assert_eq!(comp.len(), 1);
    assert_eq!(comp[0].1.allocated_size, 16_384);
    assert_eq!(comp[0].1.logical_size, 120_000);

    let tiny = find_nodes_named(full.vsp(), "resident_tiny.txt");
    assert_eq!(tiny.len(), 1);
    assert_eq!(tiny[0].1.allocated_size, 0);
    assert_eq!(tiny[0].1.logical_size, 128);

    for rp_name in ["junc_dir", "symlink_dir"] {
        let rp = find_nodes_named(full.vsp(), rp_name);
        assert_eq!(rp.len(), 1);
        assert_ne!(rp[0].1.flags & NODE_FLAG_IS_DIR, 0);
        assert_ne!(rp[0].1.flags & NODE_FLAG_IS_REPARSE_POINT, 0);
    }

    for sys_name in [
        "$MFT",
        "pagefile.sys",
        "System Volume Information",
        "Windows",
        "WinSxS",
        "amd64_component.dll",
        "WindowsApps",
        "appx.bin",
    ] {
        let found = find_nodes_named(full.vsp(), sys_name);
        assert_eq!(found.len(), 1, "expected system node {sys_name}");
        assert_ne!(
            found[0].1.flags & NODE_FLAG_IS_SYSTEM_PROTECTED,
            0,
            "{sys_name} must have NODE_FLAG_IS_SYSTEM_PROTECTED"
        );
    }

    let serial = full.vsp().header().volume_serial_number;
    drop(full);

    // 2. Cold-Resume Equivalence: pause after chunk 0 (FRN 0..16), inspect, drop, cold resume!
    let vsp_resume = temp.path().join("cold_resume.vsp");
    {
        let vsp = Arc::new(
            VspSessionFile::create_new(&vsp_resume, &tree.to_string_lossy(), serial)
                .expect("create cold_resume.vsp"),
        );
        let mut root = FileNode::new_empty();
        root.name_offset = vsp.alloc_str(&tree.to_string_lossy()).unwrap();
        root.name_len = tree.to_string_lossy().len() as u16;
        root.flags = NODE_FLAG_IS_DIR;
        vsp.alloc_node(root).unwrap();
        vsp.update_header(|h| {
            h.root_node_idx = 0;
            h.active_engine = ACTIVE_ENGINE_RAW_MFT;
            h.mft_record_size_bytes = 1024;
            h.flags |= VSP_FLAG_NEEDS_PARENT_LINK_PASS;
        });
        vsp.flush_and_commit().unwrap();

        struct PauseAfterFirstChunk {
            inner: Box<dyn MftChunkSource>,
            pause: Arc<AtomicBool>,
        }
        impl MftChunkSource for PauseAfterFirstChunk {
            fn stream_chunks(
                &mut self,
                resume_frn: u64,
                record_size: u32,
                _should_pause: &AtomicBool,
                on_chunk: &mut dyn FnMut(u64, &[u8]) -> Result<(), VspError>,
            ) -> Result<MftStreamOutcome, VspError> {
                let flag = &self.pause;
                self.inner.stream_chunks(resume_frn, record_size, flag, &mut |frn, bytes| {
                    on_chunk(frn, bytes)?;
                    flag.store(true, Ordering::Release);
                    Ok(())
                })
            }
        }

        let ctx = Arc::new(EngineBContext::new(
            Arc::clone(&vsp),
            tree.to_string_lossy().into_owned(),
            serial,
            true,
            false,
            Arc::new(NoopExclusionFilter),
            Arc::new(NoopExtRecorder),
        ));
        let inner = opener.open_volume_for_mft("", false).unwrap().source;
        let pause_src = Box::new(PauseAfterFirstChunk {
            inner,
            pause: Arc::new(AtomicBool::new(false)),
        });
        let outcome = run_engine_a_stream(&ctx, pause_src, 1024, 0, 2).unwrap();
        assert_eq!(outcome, EngineARunOutcome::Paused);
        assert_eq!(vsp.header().mft_resume_record_cursor, 16);
        vsp.update_directory_meta(|m| {
            m.scanned_files = ctx.scanned_files.load(Ordering::Acquire);
            m.scanned_dirs = ctx.scanned_dirs.load(Ordering::Acquire);
        });
        vsp.commit_paused_clean().unwrap();
    }

    // Inspect partial paused state (`open_inspect` recomputes partial sums cleanly).
    {
        let inspect = ScanSession::open_inspect(&vsp_resume).expect("open_inspect Engine A");
        let itel = inspect.telemetry();
        assert_eq!(itel.session_state, SESSION_STATE_PAUSED_CLEAN);
        assert_eq!(itel.active_engine, ACTIVE_ENGINE_RAW_MFT);
        assert!(itel.total_allocated_bytes > 0 && itel.total_allocated_bytes < EXPECTED_ALLOC);
    }

    // Cold resume from `mft_resume_record_cursor = 16` + `frn_to_node` reconstruction.
    let resumed = ScanSession::open_and_resume_with_mft_opener(&vsp_resume, false, opener)
        .expect("cold resume synthetic Engine A");
    resumed.wait_until_finished();

    let res_tel = resumed.telemetry();
    let res_hash = resumed.tree_hash();
    eprintln!(
        "[M3 Gate] Synthetic MFT cold-resumed: files={} dirs={} alloc={} logical={} hash={:#018x}",
        res_tel.scanned_files,
        res_tel.scanned_dirs,
        res_tel.total_allocated_bytes,
        res_tel.total_logical_bytes,
        res_hash
    );

    assert_eq!(res_tel.session_state, SESSION_STATE_COMPLETED);
    assert_eq!(res_tel.active_engine, ACTIVE_ENGINE_RAW_MFT);
    assert_eq!(res_tel.scanned_files, full_tel.scanned_files);
    assert_eq!(res_tel.scanned_dirs, full_tel.scanned_dirs);
    assert_eq!(res_tel.total_allocated_bytes, EXPECTED_ALLOC);
    assert_eq!(res_tel.total_logical_bytes, EXPECTED_LOGICAL);
    assert_eq!(res_hash, full_hash);
}

// ---------------------------------------------------------------------------
// Test 2: Windows 11 `IoRing` Registered-Buffer Multi-Extent Streaming Test
// ---------------------------------------------------------------------------

#[test]
fn ioring_registered_buffer_multi_extent_streaming_byte_exact() {
    // 1. Verify `IoRingBufferPool` allocates 16 x 4 MB page-aligned buffers.
    let pool = IoRingBufferPool::new().expect("IoRingBufferPool::new");
    let infos = pool.as_buffer_infos();
    assert_eq!(infos.len(), IORING_BUFFER_COUNT);
    assert_eq!(IORING_BUFFER_BYTES, 4 * 1024 * 1024);
    for info in &infos {
        assert!(!info.address.is_null());
        assert_eq!(info.length as usize, IORING_BUFFER_BYTES);
        assert_eq!((info.address as usize) % 4096, 0);
    }
    drop(pool);

    // 2. Create a 10 MB temporary file (`2560` clusters of `4096` bytes) with deterministic
    //    1024-byte slot markers so every streamed byte is uniquely verifiable.
    let temp = TempM3Dir::new("ioring_stream");
    let file_path = temp.path().join("ioring_10mb.bin");
    const CLUSTER_SIZE: u32 = 4096;
    const SECTOR_SIZE: u32 = 512;
    const REC_SIZE: u32 = 1024;
    const TOTAL_CLUSTERS: usize = 2560; // 10 MB
    let mut backing = vec![0u8; TOTAL_CLUSTERS * (CLUSTER_SIZE as usize)];
    for (rec_idx, chunk) in backing.chunks_exact_mut(REC_SIZE as usize).enumerate() {
        let tag = (rec_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        chunk[0..8].copy_from_slice(&(rec_idx as u64).to_le_bytes());
        chunk[8..16].copy_from_slice(&tag.to_le_bytes());
        chunk[1016..1024].copy_from_slice(&(!tag).to_le_bytes());
    }
    {
        let mut f = File::create(&file_path).expect("create 10MB file");
        f.write_all(&backing).expect("write 10MB file");
        f.sync_all().expect("sync 10MB file");
    }

    let open_ioring_source = |extents: Vec<MftExtent>, valid_len: u64| -> IoRingRawVolumeSource {
        let wide: Vec<u16> = file_path
            .as_os_str()
            .encode_wide()
            .chain(core::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ.0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                None,
            )
            .expect("CreateFileW for IoRingRawVolumeSource")
        };
        let owned = unsafe { OwnedVolumeHandle::from_raw(handle) };
        IoRingRawVolumeSource::new(owned, extents, CLUSTER_SIZE, SECTOR_SIZE, valid_len)
            .expect("IoRingRawVolumeSource::new")
    };

    // Extent 1: VCN 0..1100 -> LCN 1280..2380 (4.5 MB, spans >1 4MB IoRing read & exercises carry)
    // Extent 2: VCN 1100..1200 -> SPARSE_LCN (skipped)
    // Extent 3: VCN 1200..2400 -> LCN 0..1200 (4.9 MB, out-of-order LCN & spans >1 4MB IoRing read)
    let extents = vec![
        MftExtent {
            vcn: 0,
            lcn: 1280,
            cluster_count: 1100,
        },
        MftExtent {
            vcn: 1100,
            lcn: SPARSE_LCN,
            cluster_count: 100,
        },
        MftExtent {
            vcn: 1200,
            lcn: 0,
            cluster_count: 1200,
        },
    ];
    let valid_len = 2400u64 * u64::from(CLUSTER_SIZE);

    let mut source = open_ioring_source(extents.clone(), valid_len);
    let pause = AtomicBool::new(false);
    let mut received_records = 0usize;

    let stream_t = Instant::now();
    let outcome = source
        .stream_chunks(0, REC_SIZE, &pause, &mut |start_frn, bytes| {
            assert_eq!(bytes.len() % (REC_SIZE as usize), 0);
            let recs = bytes.len() / (REC_SIZE as usize);
            for i in 0..recs {
                let frn = start_frn + i as u64;
                let expected_file_rec = if frn < 4400 {
                    // Extent 1 (LCN 1280 * 4 records/cluster = 5120)
                    5120usize + (frn as usize)
                } else {
                    // Extent 3 (VCN >= 1200 -> FRN >= 4800, LCN 0)
                    assert!(frn >= 4800, "unexpected FRN {frn} inside SPARSE_LCN gap");
                    (frn - 4800) as usize
                };
                let got_slice = &bytes[i * 1024..(i + 1) * 1024];
                let exp_slice = &backing[expected_file_rec * 1024..(expected_file_rec + 1) * 1024];
                assert_eq!(got_slice, exp_slice, "byte mismatch at FRN {frn}");
                received_records += 1;
            }
            Ok(())
        })
        .expect("IoRing stream_chunks");
    let stream_elapsed = stream_t.elapsed();

    assert!(!outcome.stopped_early);
    assert_eq!(received_records, (1100 + 1200) * 4);
    eprintln!(
        "[M3 Gate] IoRingRawVolumeSource streamed {} bytes ({} records) across 3 extents in {:.2} ms",
        received_records * 1024,
        received_records,
        stream_elapsed.as_secs_f64() * 1000.0
    );

    // Also verify non-zero `resume_frn` mid-extent resume skips prior records accurately.
    let mut source_resume = open_ioring_source(extents, valid_len);
    let mut resumed_recs = 0usize;
    let resume_from = 4805u64; // 5 records into Extent 3
    let outcome_resume = source_resume
        .stream_chunks(resume_from, REC_SIZE, &pause, &mut |start_frn, bytes| {
            let recs = bytes.len() / (REC_SIZE as usize);
            for i in 0..recs {
                let frn = start_frn + i as u64;
                if frn < resume_from {
                    continue;
                }
                let expected_file_rec = (frn - 4800) as usize;
                let got_slice = &bytes[i * 1024..(i + 1) * 1024];
                let exp_slice = &backing[expected_file_rec * 1024..(expected_file_rec + 1) * 1024];
                assert_eq!(got_slice, exp_slice, "resume byte mismatch at FRN {frn}");
                resumed_recs += 1;
            }
            Ok(())
        })
        .expect("IoRing resume stream_chunks");
    assert!(!outcome_resume.stopped_early);
    assert_eq!(resumed_recs, (1200 * 4) - 5);
}

// ---------------------------------------------------------------------------
// Test 3: Automatic `< 10 ms` Fallback to Engine B
// ---------------------------------------------------------------------------

#[test]
fn engine_a_failure_falls_back_to_engine_b_under_10ms() {
    let temp = TempM3Dir::new("fallback");
    let tree = temp.path().join("tree");
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    std::fs::write(tree.join("a.bin"), vec![0x11u8; 4096]).unwrap();
    std::fs::write(tree.join("sub").join("b.bin"), vec![0x22u8; 8192]).unwrap();
    let vsp_path = temp.path().join("fallback.vsp");

    // 1. Measure raw opener denial timing directly (< 10 ms).
    let t_probe = Instant::now();
    let mock_err = FailingRawVolumeOpener.open_volume_for_mft(r"C:\", false);
    let probe_elapsed = t_probe.elapsed();
    assert!(mock_err.is_err());
    assert!(
        probe_elapsed < Duration::from_millis(10),
        "FailingRawVolumeOpener took {:?}",
        probe_elapsed
    );

    if !is_elevated_with_backup_privilege() {
        let t_win32 = Instant::now();
        let win32_res = Win32RawVolumeOpener.open_volume_for_mft(r"C:\", false);
        let win32_elapsed = t_win32.elapsed();
        assert!(win32_res.is_err());
        eprintln!(
            "[M3 Gate] Non-elevated Win32RawVolumeOpener(\"C:\\\\\") fallback probe: {:.3} ms",
            win32_elapsed.as_secs_f64() * 1000.0
        );
        assert!(
            win32_elapsed < Duration::from_millis(10),
            "Win32RawVolumeOpener fallback took {:?}",
            win32_elapsed
        );
    }

    // 2. Verify end-to-end `ScanSession::start_with_vsp_and_mft_opener` falls back cleanly to Engine B
    //    and sets `WarningCode::EngineAFallback` (with `< 10 ms` probe/fallback decision).
    struct TimedFailingOpener {
        probe_elapsed: Arc<std::sync::Mutex<Option<Duration>>>,
    }
    impl RawVolumeOpener for TimedFailingOpener {
        fn open_volume_for_mft(
            &self,
            root_path: &str,
            io_low_priority: bool,
        ) -> Result<EngineAVolumeProbe, VspError> {
            let t = Instant::now();
            let res = FailingRawVolumeOpener.open_volume_for_mft(root_path, io_low_priority);
            *self.probe_elapsed.lock().unwrap() = Some(t.elapsed());
            res
        }
    }

    let measured_probe = Arc::new(std::sync::Mutex::new(None));
    let session = ScanSession::start_with_vsp_and_mft_opener(
        &tree,
        &vsp_path,
        false,
        Arc::new(TimedFailingOpener {
            probe_elapsed: Arc::clone(&measured_probe),
        }),
        true,
    )
    .expect("start_with_vsp_and_mft_opener should fall back cleanly");
    let fallback_probe_elapsed = measured_probe.lock().unwrap().expect("probe invoked");
    eprintln!(
        "[M3 Gate] ScanSession injected Engine A probe->fallback decision: {:.3} ms",
        fallback_probe_elapsed.as_secs_f64() * 1000.0
    );
    assert!(
        fallback_probe_elapsed < Duration::from_millis(10),
        "Engine A probe->fallback took {:?}, expected < 10 ms",
        fallback_probe_elapsed
    );

    assert_eq!(session.last_warning(), WarningCode::EngineAFallback);
    session.wait_until_finished();

    let tel = session.telemetry();
    assert_eq!(tel.session_state, SESSION_STATE_COMPLETED);
    assert_eq!(tel.active_engine, ACTIVE_ENGINE_DIR_TRAVERSAL);
    assert_eq!(tel.scanned_files, 2);
    assert_eq!(tel.total_logical_bytes, 4096 + 8192);
    assert!(tel.total_allocated_bytes >= 4096 + 8192);
}

// ---------------------------------------------------------------------------
// Test 4: Elevated Live NTFS `C:\` Verification (`#[ignore]`)
// ---------------------------------------------------------------------------

#[test]
#[ignore = "requires elevated administrator privileges"]
fn elevated_ntfs_volume_maps_system_folders_and_accuracy() {
    assert!(
        is_elevated_with_backup_privilege(),
        "Test must be run in an elevated Administrator shell with SeBackupPrivilege"
    );

    let temp = TempM3Dir::new("elevated_c");
    let vsp_path = temp.path().join("c_drive_mft.vsp");

    let volumes = ScanSession::list_volumes().expect("list_volumes");
    let c_vol = volumes
        .iter()
        .find(|v| v.root_path.eq_ignore_ascii_case(r"C:\"))
        .expect("C:\\ volume present");
    assert!(c_vol.is_ntfs, "C:\\ must be NTFS for Engine A test");
    let used_bytes = c_vol.total_bytes.saturating_sub(c_vol.free_bytes);
    assert!(used_bytes > 0);

    let t0 = Instant::now();
    let session =
        ScanSession::start_with_vsp_path(r"C:\", &vsp_path, false).expect("start elevated C:\\");
    assert_eq!(session.last_warning(), WarningCode::Ok);
    session.wait_until_finished();
    let scan_secs = t0.elapsed().as_secs_f64();

    let tel = session.telemetry();
    assert_eq!(tel.session_state, SESSION_STATE_COMPLETED);
    assert_eq!(tel.active_engine, ACTIVE_ENGINE_RAW_MFT);

    // Verify `System Volume Information` and `Windows\WinSxS` are present & flagged system-protected.
    let svi = find_nodes_named(session.vsp(), "System Volume Information");
    assert!(!svi.is_empty(), "System Volume Information missing on C:\\");
    assert!(
        svi.iter()
            .any(|(_, n)| (n.flags & NODE_FLAG_IS_SYSTEM_PROTECTED) != 0)
    );

    let winsxs = find_nodes_named(session.vsp(), "WinSxS");
    assert!(!winsxs.is_empty(), "Windows\\WinSxS missing on C:\\");
    assert!(
        winsxs
            .iter()
            .any(|(_, n)| (n.flags & NODE_FLAG_IS_SYSTEM_PROTECTED) != 0)
    );

    let ratio_pct = (tel.total_allocated_bytes as f64 / used_bytes as f64) * 100.0;
    eprintln!(
        "[M3 Elevated Gate] C:\\ Engine A completed in {scan_secs:.2}s: files={} dirs={} alloc={} volume_used={} ({ratio_pct:.2}%)",
        tel.scanned_files, tel.scanned_dirs, tel.total_allocated_bytes, used_bytes
    );
    assert!(
        ratio_pct >= 99.8,
        "Expected >= 99.8% capacity accuracy vs Total-Free, got {ratio_pct:.2}%"
    );
}
