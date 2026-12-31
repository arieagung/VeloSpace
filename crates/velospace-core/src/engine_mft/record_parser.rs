//! Zero-allocation NTFS `$MFT` record parser (`FILE` magic + 512-byte USA fixup,
//! `$STANDARD_INFORMATION`, `$ATTRIBUTE_LIST`, `$FILE_NAME`, `$DATA` resident/non-resident/
//! compressed/WOF/ADS, `$REPARSE_POINT`, and `$MFT` Record 0 runlist decoding).

use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
};

use crate::engine_dir::cloud_reparse::{
    IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK, IO_REPARSE_TAG_WOF, is_cloud_unhydrated,
};
use crate::engine_dir::nt_dir_query::{filetime_to_unix_sec, utf16_to_utf8_stack};
use crate::engine_mft::ioring_reader::{MftExtent, SPARSE_LCN};
use crate::{
    NODE_FLAG_IS_CLOUD_ONLINE, NODE_FLAG_IS_DIR, NODE_FLAG_IS_REPARSE_POINT,
    NODE_FLAG_IS_SYSTEM_PROTECTED, VspError, VspSessionFile,
};

/// NTFS `$MFT` record signature (`"FILE"` in little-endian).
pub const MFT_RECORD_MAGIC: [u8; 4] = *b"FILE";
/// Maximum supported MFT record size (`4096` bytes; standard is `1024`).
pub const MAX_MFT_RECORD_BYTES: usize = 4096;
/// Maximum `$FILE_NAME` links stored inline per MFT record without heap allocation.
pub const MAX_INLINE_FN_LINKS: usize = 8;

// NTFS record header flags.
const MFT_RECORD_IN_USE: u16 = 0x0001;
const MFT_RECORD_IS_DIR: u16 = 0x0002;

// NTFS attribute type codes.
const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_DATA: u32 = 0x80;
const ATTR_REPARSE_POINT: u32 = 0xC0;
const ATTR_END_MARKER: u32 = 0xFFFF_FFFF;

// NTFS `$FILE_NAME` namespace identifiers.
const FN_NAMESPACE_DOS: u8 = 2;

/// Single `$FILE_NAME` link captured from an MFT record with its UTF-8 slice already interned in
/// `StringPool` (zero heap allocations).
#[derive(Copy, Clone, Debug, Default)]
pub struct ParsedFileNameLink {
    pub parent_file_ref_64: u64,
    pub name_offset: u32,
    pub name_len: u16,
    pub namespace: u8,
    pub is_system_name_hint: bool,
}

impl ParsedFileNameLink {
    #[inline]
    #[must_use]
    pub const fn parent_frn48(&self) -> u64 {
        self.parent_file_ref_64 & 0x0000_FFFF_FFFF_FFFF
    }
}

/// Fixed-size, zero-heap-allocation parsed representation of a single in-use MFT record.
#[derive(Copy, Clone, Debug)]
pub struct ParsedMftRecord {
    /// 48-bit MFT record number of this segment.
    pub frn48: u64,
    /// Full 64-bit NTFS File Reference Number (`(seq << 48) | frn48`).
    pub file_ref_64: u64,
    /// Low 48 bits of `BaseFileRecordSegment` (`0` if base record, non-zero if extension segment).
    pub base_frn48: u64,
    /// Full 64-bit `BaseFileRecordSegment` (`0` if base record).
    pub base_file_ref_64: u64,
    pub logical_size: u64,
    pub allocated_size: u64,
    pub mtime_unix_sec: i64,
    pub file_attributes: u32,
    pub reparse_tag: u32,
    pub node_flags: u32,
    pub is_dir: bool,
    pub is_cloud_unhydrated: bool,
    pub has_attr_list: bool,
    pub link_count: u8,
    pub links: [ParsedFileNameLink; MAX_INLINE_FN_LINKS],
}

impl ParsedMftRecord {
    #[inline]
    #[must_use]
    pub const fn is_extension(&self) -> bool {
        self.base_frn48 != 0
    }
}

/// Per-worker reusable scratch buffers (allocated once on stack/worker, zero per-record heap allocs).
pub struct MftRecordScratch {
    pub record_buf: [u8; MAX_MFT_RECORD_BYTES],
    pub utf8_buf: [u8; 1024],
}

impl Default for MftRecordScratch {
    fn default() -> Self {
        Self {
            record_buf: [0u8; MAX_MFT_RECORD_BYTES],
            utf8_buf: [0u8; 1024],
        }
    }
}

#[derive(Copy, Clone, Debug, Default)]
struct RawFnSlice {
    parent_file_ref_64: u64,
    name_start_in_rec: usize,
    name_u16_len: usize,
    namespace: u8,
}

/// Applies NTFS 512-byte sector Update Sequence Array (USA) fixup in-place on `rec_buf`.
///
/// Returns `true` if magic is `"FILE"` and every sector's trailing 2 bytes match `usa[0]` (i.e. not
/// a torn/corrupt record), `false` otherwise.
#[inline]
pub fn apply_usa_fixup(rec_buf: &mut [u8]) -> bool {
    let rec_len = rec_buf.len();
    if rec_len < 512 || !rec_len.is_multiple_of(512) || rec_buf[0..4] != MFT_RECORD_MAGIC {
        return false;
    }

    let usa_offset = u16::from_le_bytes([rec_buf[4], rec_buf[5]]) as usize;
    let usa_count = u16::from_le_bytes([rec_buf[6], rec_buf[7]]) as usize;
    let sector_count = rec_len / 512;

    if usa_offset < 42
        || usa_count < 1 + sector_count
        || usa_offset.saturating_add(usa_count * 2) > rec_len
    {
        return false;
    }

    let usn0 = rec_buf[usa_offset];
    let usn1 = rec_buf[usa_offset + 1];

    for sector in 0..sector_count {
        let sector_end = (sector + 1) * 512 - 2;
        if rec_buf[sector_end] != usn0 || rec_buf[sector_end + 1] != usn1 {
            return false;
        }
        let fix_off = usa_offset + 2 + sector * 2;
        rec_buf[sector_end] = rec_buf[fix_off];
        rec_buf[sector_end + 1] = rec_buf[fix_off + 1];
    }

    true
}

/// Parses a single raw `$MFT` record slice (`raw_record.len() == record_size`) in a single
/// zero-allocation pass, interning selected `$FILE_NAME` UTF-8 strings directly into `StringPool`.
///
/// Returns `Ok(None)` if the record is not in use, has invalid magic/USA fixup (torn write),
/// or carries no usable attributes.
pub fn parse_mft_record(
    raw_record: &[u8],
    frn: u64,
    is_os_volume: bool,
    vsp: &VspSessionFile,
    scratch: &mut MftRecordScratch,
) -> Result<Option<ParsedMftRecord>, VspError> {
    let rec_len = raw_record.len();
    if rec_len < 512 || rec_len > MAX_MFT_RECORD_BYTES || !rec_len.is_multiple_of(512) {
        return Ok(None);
    }

    // Quick check before copying into scratch buffer.
    if raw_record[0..4] != MFT_RECORD_MAGIC {
        return Ok(None);
    }

    let rec_buf = &mut scratch.record_buf[..rec_len];
    rec_buf.copy_from_slice(raw_record);

    if !apply_usa_fixup(rec_buf) {
        return Ok(None);
    }

    let flags = u16::from_le_bytes([rec_buf[0x16], rec_buf[0x17]]);
    if (flags & MFT_RECORD_IN_USE) == 0 {
        return Ok(None);
    }

    let seq_num = u16::from_le_bytes([rec_buf[0x10], rec_buf[0x11]]);
    let first_attr_offset = u16::from_le_bytes([rec_buf[0x14], rec_buf[0x15]]) as usize;
    let bytes_in_use = u32::from_le_bytes([
        rec_buf[0x18],
        rec_buf[0x19],
        rec_buf[0x1A],
        rec_buf[0x1B],
    ]) as usize;
    let base_file_ref_64 = u64::from_le_bytes([
        rec_buf[0x20],
        rec_buf[0x21],
        rec_buf[0x22],
        rec_buf[0x23],
        rec_buf[0x24],
        rec_buf[0x25],
        rec_buf[0x26],
        rec_buf[0x27],
    ]);

    let limit = bytes_in_use.min(rec_len);
    if first_attr_offset < 42 || first_attr_offset >= limit {
        return Ok(None);
    }

    let frn48 = frn & 0x0000_FFFF_FFFF_FFFF;
    let file_ref_64 = (u64::from(seq_num) << 48) | frn48;
    let base_frn48 = base_file_ref_64 & 0x0000_FFFF_FFFF_FFFF;
    let is_extension = base_frn48 != 0;
    let is_dir = (flags & MFT_RECORD_IS_DIR) != 0;

    let mut mtime_unix_sec = 0i64;
    let mut si_file_attrs = 0u32;
    let mut fn_fallback_attrs = 0u32;
    let mut saw_si = false;
    let mut reparse_tag = 0u32;
    let mut has_attr_list = false;

    let mut unnamed_logical = 0u64;
    let mut unnamed_alloc = 0u64;
    let mut wof_logical = 0u64;
    let mut wof_alloc = 0u64;
    let mut saw_wof_stream = false;
    let mut other_ads_logical = 0u64;
    let mut other_ads_alloc = 0u64;

    let mut non_dos_links = [RawFnSlice::default(); MAX_INLINE_FN_LINKS];
    let mut non_dos_count = 0usize;
    let mut dos_fallback: Option<RawFnSlice> = None;

    let mut pos = first_attr_offset;
    while pos + 8 <= limit {
        let attr_type = u32::from_le_bytes([
            rec_buf[pos],
            rec_buf[pos + 1],
            rec_buf[pos + 2],
            rec_buf[pos + 3],
        ]);
        if attr_type == ATTR_END_MARKER {
            break;
        }
        let attr_len = u32::from_le_bytes([
            rec_buf[pos + 4],
            rec_buf[pos + 5],
            rec_buf[pos + 6],
            rec_buf[pos + 7],
        ]) as usize;
        if attr_len < 16 || pos + attr_len > limit {
            break;
        }

        let attr = &rec_buf[pos..pos + attr_len];
        let non_resident = attr[8];
        let attr_name_len = attr[9] as usize;
        let attr_name_off = u16::from_le_bytes([attr[10], attr[11]]) as usize;
        let attr_flags = u16::from_le_bytes([attr[12], attr[13]]);

        match attr_type {
            ATTR_STANDARD_INFORMATION => {
                if non_resident == 0 && attr_len >= 24 {
                    let val_len = u32::from_le_bytes([attr[16], attr[17], attr[18], attr[19]]) as usize;
                    let val_off = u16::from_le_bytes([attr[20], attr[21]]) as usize;
                    if val_off + val_len <= attr_len && val_len >= 0x24 {
                        let val = &attr[val_off..val_off + val_len];
                        let last_write_ft = i64::from_le_bytes([
                            val[8], val[9], val[10], val[11], val[12], val[13], val[14], val[15],
                        ]);
                        mtime_unix_sec = filetime_to_unix_sec(last_write_ft);
                        si_file_attrs = u32::from_le_bytes([val[0x20], val[0x21], val[0x22], val[0x23]]);
                        saw_si = true;
                    }
                }
            }
            ATTR_ATTRIBUTE_LIST => {
                has_attr_list = true;
            }
            ATTR_FILE_NAME => {
                if non_resident == 0 && attr_len >= 24 {
                    let val_len = u32::from_le_bytes([attr[16], attr[17], attr[18], attr[19]]) as usize;
                    let val_off = u16::from_le_bytes([attr[20], attr[21]]) as usize;
                    if val_off + val_len <= attr_len && val_len >= 0x42 {
                        let val = &attr[val_off..val_off + val_len];
                        let parent_ref_64 = u64::from_le_bytes([
                            val[0], val[1], val[2], val[3], val[4], val[5], val[6], val[7],
                        ]);
                        fn_fallback_attrs =
                            u32::from_le_bytes([val[0x38], val[0x39], val[0x3A], val[0x3B]]);
                        let name_u16_len = val[0x40] as usize;
                        let namespace = val[0x41];
                        if name_u16_len > 0 && 0x42 + name_u16_len * 2 <= val_len {
                            let slice_info = RawFnSlice {
                                parent_file_ref_64: parent_ref_64,
                                name_start_in_rec: pos + val_off + 0x42,
                                name_u16_len,
                                namespace,
                            };
                            if namespace != FN_NAMESPACE_DOS {
                                if non_dos_count < MAX_INLINE_FN_LINKS {
                                    non_dos_links[non_dos_count] = slice_info;
                                    non_dos_count += 1;
                                }
                            } else if dos_fallback.is_none() {
                                dos_fallback = Some(slice_info);
                            }
                        }
                    }
                }
            }
            ATTR_DATA => {
                let is_unnamed = attr_name_len == 0;
                let is_wof_stream = attr_name_len == 17
                    && attr_name_matches_ascii(attr, attr_name_off, b"WofCompressedData");
                let is_badclus_bad = frn48 == 8
                    && attr_name_len == 4
                    && attr_name_matches_ascii(attr, attr_name_off, b"$Bad");

                if !is_badclus_bad {
                    if non_resident == 0 {
                        if attr_len >= 24 {
                            let val_len =
                                u64::from(u32::from_le_bytes([attr[16], attr[17], attr[18], attr[19]]));
                            if is_wof_stream {
                                wof_logical = wof_logical.saturating_add(val_len);
                                saw_wof_stream = true;
                            } else if is_unnamed {
                                unnamed_logical = unnamed_logical.saturating_add(val_len);
                            } else {
                                other_ads_logical = other_ads_logical.saturating_add(val_len);
                            }
                        }
                    } else if attr_len >= 0x40 {
                        let lowest_vcn = u64::from_le_bytes([
                            attr[0x10], attr[0x11], attr[0x12], attr[0x13], attr[0x14], attr[0x15],
                            attr[0x16], attr[0x17],
                        ]);
                        if lowest_vcn == 0 {
                            let mapping_pairs_off =
                                u16::from_le_bytes([attr[0x20], attr[0x21]]) as usize;
                            let compression_unit = attr[0x22];
                            let alloc_sz = u64::from_le_bytes([
                                attr[0x28], attr[0x29], attr[0x2A], attr[0x2B], attr[0x2C],
                                attr[0x2D], attr[0x2E], attr[0x2F],
                            ]);
                            let data_sz = u64::from_le_bytes([
                                attr[0x30], attr[0x31], attr[0x32], attr[0x33], attr[0x34],
                                attr[0x35], attr[0x36], attr[0x37],
                            ]);
                            let is_compressed_or_sparse =
                                compression_unit > 0 || (attr_flags & 0x8001) != 0;
                            let effective_alloc = if is_compressed_or_sparse
                                && mapping_pairs_off >= 0x48
                                && attr_len >= 0x48
                            {
                                u64::from_le_bytes([
                                    attr[0x40], attr[0x41], attr[0x42], attr[0x43], attr[0x44],
                                    attr[0x45], attr[0x46], attr[0x47],
                                ])
                            } else {
                                alloc_sz
                            };

                            if is_wof_stream {
                                wof_logical = wof_logical.saturating_add(data_sz);
                                wof_alloc = wof_alloc.saturating_add(effective_alloc);
                                saw_wof_stream = true;
                            } else if is_unnamed {
                                unnamed_logical = unnamed_logical.saturating_add(data_sz);
                                unnamed_alloc = unnamed_alloc.saturating_add(effective_alloc);
                            } else {
                                other_ads_logical = other_ads_logical.saturating_add(data_sz);
                                other_ads_alloc = other_ads_alloc.saturating_add(effective_alloc);
                            }
                        }
                    }
                }
            }
            ATTR_REPARSE_POINT => {
                if non_resident == 0 && attr_len >= 24 {
                    let val_len = u32::from_le_bytes([attr[16], attr[17], attr[18], attr[19]]) as usize;
                    let val_off = u16::from_le_bytes([attr[20], attr[21]]) as usize;
                    if val_len >= 4 && val_off + 4 <= attr_len {
                        reparse_tag = u32::from_le_bytes([
                            attr[val_off],
                            attr[val_off + 1],
                            attr[val_off + 2],
                            attr[val_off + 3],
                        ]);
                    }
                }
            }
            _ => {}
        }

        pos += attr_len;
    }

    let file_attributes = if saw_si { si_file_attrs } else { fn_fallback_attrs };

    // Determine whether this record is WOF/CompactOS-backed so `"WofCompressedData"` does not
    // double-count `logical_size` alongside the unnamed `$DATA` stream.
    let is_wof_file = reparse_tag == IO_REPARSE_TAG_WOF
        || (saw_wof_stream
            && (is_extension || (file_attributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0));

    let logical_size = unnamed_logical
        .saturating_add(other_ads_logical)
        .saturating_add(if is_wof_file { 0 } else { wof_logical });

    let recall_data = (file_attributes & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0) != 0;
    let recall_open = (file_attributes & FILE_ATTRIBUTE_RECALL_ON_OPEN.0) != 0;
    let cloud_unhydrated = if recall_data {
        true
    } else if !is_wof_file && reparse_tag != 0 {
        is_cloud_unhydrated(file_attributes, reparse_tag)
            || (recall_open && !is_dir && reparse_tag != IO_REPARSE_TAG_MOUNT_POINT && reparse_tag != IO_REPARSE_TAG_SYMLINK)
    } else {
        false
    };

    let allocated_size = if cloud_unhydrated {
        0
    } else {
        unnamed_alloc
            .saturating_add(wof_alloc)
            .saturating_add(other_ads_alloc)
    };

    let mut node_flags = 0u32;
    if is_dir && !is_extension {
        node_flags |= NODE_FLAG_IS_DIR;
    }
    if cloud_unhydrated {
        node_flags |= NODE_FLAG_IS_CLOUD_ONLINE;
    }
    // Mark `NODE_FLAG_IS_REPARSE_POINT` ONLY for directory junctions / symlinks, NOT `IO_REPARSE_TAG_WOF`.
    if reparse_tag == IO_REPARSE_TAG_MOUNT_POINT || reparse_tag == IO_REPARSE_TAG_SYMLINK {
        node_flags |= NODE_FLAG_IS_REPARSE_POINT;
    }

    // Select `$FILE_NAME` links: ignore DOS (`2`) when any non-DOS link exists.
    let selected_count;
    let selected_slice: &[RawFnSlice] = if non_dos_count > 0 {
        selected_count = non_dos_count;
        &non_dos_links[..selected_count]
    } else if let Some(ref dos) = dos_fallback {
        non_dos_links[0] = *dos;
        selected_count = 1;
        &non_dos_links[..1]
    } else {
        selected_count = 0;
        &[]
    };

    // Base records without any `$FILE_NAME` (and not root FRN 5) carry no directory path entry.
    if !is_extension && selected_count == 0 && frn48 != 5 {
        return Ok(None);
    }

    let mut links = [ParsedFileNameLink::default(); MAX_INLINE_FN_LINKS];
    let mut is_any_system_protected = frn48 < 16 && frn48 != 5;

    for (i, raw_fn) in selected_slice.iter().enumerate() {
        let mut stack_u16 = [0u16; 260];
        let u16_len = raw_fn.name_u16_len.min(stack_u16.len());
        for (k, dst) in stack_u16.iter_mut().take(u16_len).enumerate() {
            let b_idx = raw_fn.name_start_in_rec + k * 2;
            *dst = u16::from_le_bytes([rec_buf[b_idx], rec_buf[b_idx + 1]]);
        }
        let utf8_len = utf16_to_utf8_stack(&stack_u16[..u16_len], &mut scratch.utf8_buf);
        let name_bytes = &scratch.utf8_buf[..utf8_len];

        // Do not overwrite root node `0` (`FRN 5`) name in StringPool; keep root's drive path.
        let (name_offset, name_len) = if !is_extension && frn48 == 5 && i == 0 {
            (0, 0)
        } else {
            let off = vsp.alloc_bytes(name_bytes)?;
            (off, utf8_len.min(u16::MAX as usize) as u16)
        };

        let parent_frn48 = raw_fn.parent_file_ref_64 & 0x0000_FFFF_FFFF_FFFF;
        let is_sys_hint = is_mft_entry_system_protected(
            frn48,
            parent_frn48,
            name_bytes,
            file_attributes,
            is_os_volume,
        );
        if is_sys_hint {
            is_any_system_protected = true;
        }

        links[i] = ParsedFileNameLink {
            parent_file_ref_64: raw_fn.parent_file_ref_64,
            name_offset,
            name_len,
            namespace: raw_fn.namespace,
            is_system_name_hint: is_sys_hint,
        };
    }

    if is_any_system_protected {
        node_flags |= NODE_FLAG_IS_SYSTEM_PROTECTED;
    }

    Ok(Some(ParsedMftRecord {
        frn48,
        file_ref_64,
        base_frn48,
        base_file_ref_64,
        logical_size,
        allocated_size,
        mtime_unix_sec,
        file_attributes,
        reparse_tag,
        node_flags,
        is_dir,
        is_cloud_unhydrated: cloud_unhydrated,
        has_attr_list,
        link_count: selected_count as u8,
        links,
    }))
}

#[inline]
fn attr_name_matches_ascii(attr: &[u8], name_off: usize, expected_ascii: &[u8]) -> bool {
    let byte_len = expected_ascii.len() * 2;
    if name_off.saturating_add(byte_len) > attr.len() {
        return false;
    }
    for (i, &ch) in expected_ascii.iter().enumerate() {
        let lo = attr[name_off + i * 2];
        let hi = attr[name_off + i * 2 + 1];
        if lo != ch || hi != 0 {
            return false;
        }
    }
    true
}

/// Checks zero-alloc MFT system-folder / metadata classification before full parent linking.
/// Additional ancestor-based inheritance (e.g. `Program Files\WindowsApps`, `Windows\*`,
/// `System Volume Information\*`) is propagated during tree linking.
#[inline]
#[must_use]
pub fn is_mft_entry_system_protected(
    frn48: u64,
    parent_frn48: u64,
    name_utf8: &[u8],
    file_attributes: u32,
    is_os_volume: bool,
) -> bool {
    if frn48 < 16 && frn48 != 5 {
        return true;
    }
    if name_utf8.eq_ignore_ascii_case(b"System Volume Information")
        || name_utf8.eq_ignore_ascii_case(b"$Recycle.Bin")
        || name_utf8.eq_ignore_ascii_case(b"Config.Msi")
    {
        return true;
    }
    if parent_frn48 == 5 {
        if name_utf8.starts_with(b"$")
            || name_utf8.eq_ignore_ascii_case(b"Windows")
            || name_utf8.eq_ignore_ascii_case(b"pagefile.sys")
            || name_utf8.eq_ignore_ascii_case(b"hiberfil.sys")
            || name_utf8.eq_ignore_ascii_case(b"swapfile.sys")
        {
            return true;
        }
        if is_os_volume && (file_attributes & FILE_ATTRIBUTE_SYSTEM.0) != 0 {
            return true;
        }
    }
    false
}

/// Checks if a node's name matches `WindowsApps` under `Program Files`, or inherits system
/// protection recursively from any already-tagged `NODE_FLAG_IS_SYSTEM_PROTECTED` ancestor
/// (callers skip `root_idx`).
#[inline]
#[must_use]
pub fn should_inherit_system_protected(
    parent_name_utf8: &[u8],
    parent_flags: u32,
    child_name_utf8: &[u8],
) -> bool {
    if child_name_utf8.eq_ignore_ascii_case(b"WindowsApps")
        && parent_name_utf8.eq_ignore_ascii_case(b"Program Files")
    {
        return true;
    }
    (parent_flags & NODE_FLAG_IS_SYSTEM_PROTECTED) != 0
}

/// Fallback: extracts `$MFT` physical LCN extents by parsing the unnamed non-resident `$DATA`
/// runlist of `$MFT` Record `0` directly.
pub fn parse_mft_record_0_runlist(raw_record_0: &[u8]) -> Result<Vec<MftExtent>, VspError> {
    let rec_len = raw_record_0.len();
    if rec_len < 512 || rec_len > MAX_MFT_RECORD_BYTES || !rec_len.is_multiple_of(512) {
        return Err(VspError::InvalidFormat("invalid MFT Record 0 size"));
    }
    let mut rec_buf = [0u8; MAX_MFT_RECORD_BYTES];
    let buf = &mut rec_buf[..rec_len];
    buf.copy_from_slice(raw_record_0);

    if !apply_usa_fixup(buf) {
        return Err(VspError::InvalidFormat(
            "MFT Record 0 failed magic or USA fixup validation",
        ));
    }

    let first_attr_offset = u16::from_le_bytes([buf[0x14], buf[0x15]]) as usize;
    let bytes_in_use = u32::from_le_bytes([buf[0x18], buf[0x19], buf[0x1A], buf[0x1B]]) as usize;
    let limit = bytes_in_use.min(rec_len);
    if first_attr_offset < 42 || first_attr_offset >= limit {
        return Err(VspError::InvalidFormat("invalid MFT Record 0 attribute offset"));
    }

    let mut pos = first_attr_offset;
    while pos + 8 <= limit {
        let attr_type = u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
        if attr_type == ATTR_END_MARKER {
            break;
        }
        let attr_len =
            u32::from_le_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]) as usize;
        if attr_len < 16 || pos + attr_len > limit {
            break;
        }
        let attr = &buf[pos..pos + attr_len];
        let non_resident = attr[8];
        let attr_name_len = attr[9];

        if attr_type == ATTR_DATA && non_resident != 0 && attr_name_len == 0 && attr_len >= 0x40 {
            let mapping_pairs_off = u16::from_le_bytes([attr[0x20], attr[0x21]]) as usize;
            if mapping_pairs_off < attr_len {
                return decode_ntfs_mapping_pairs(&attr[mapping_pairs_off..]);
            }
        }
        pos += attr_len;
    }

    Err(VspError::InvalidFormat(
        "MFT Record 0 contained no non-resident unnamed $DATA runlist",
    ))
}

/// Decodes NTFS variable-length Mapping Pairs (`data runs`) into `(vcn, lcn, cluster_count)`.
pub fn decode_ntfs_mapping_pairs(runs: &[u8]) -> Result<Vec<MftExtent>, VspError> {
    let mut extents = Vec::new();
    let mut p = 0usize;
    let mut cur_vcn = 0u64;
    let mut cur_lcn = 0i64;

    while p < runs.len() {
        let header = runs[p];
        p += 1;
        if header == 0 {
            break;
        }
        let len_bytes = (header & 0x0F) as usize;
        let off_bytes = ((header >> 4) & 0x0F) as usize;
        if len_bytes == 0 || len_bytes > 8 || off_bytes > 8 || p + len_bytes + off_bytes > runs.len()
        {
            return Err(VspError::InvalidFormat("corrupt NTFS $DATA mapping pairs"));
        }

        let mut cluster_count = 0u64;
        for i in 0..len_bytes {
            cluster_count |= u64::from(runs[p + i]) << (i * 8);
        }
        p += len_bytes;

        let lcn = if off_bytes == 0 {
            SPARSE_LCN
        } else {
            let mut raw = 0i64;
            for i in 0..off_bytes {
                raw |= i64::from(runs[p + i]) << (i * 8);
            }
            // Sign-extend two's-complement `off_bytes`-byte delta LCN.
            let shift = (8 - off_bytes) * 8;
            let delta = (raw << shift) >> shift;
            cur_lcn = cur_lcn.wrapping_add(delta);
            if cur_lcn < 0 {
                return Err(VspError::InvalidFormat("negative NTFS LCN in mapping pairs"));
            }
            cur_lcn as u64
        };
        p += off_bytes;

        extents.push(MftExtent {
            vcn: cur_vcn,
            lcn,
            cluster_count,
        });
        cur_vcn = cur_vcn.saturating_add(cluster_count);
    }

    Ok(extents)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to construct a valid 1024-byte raw MFT record with USA fixup applied.
    fn build_test_mft_record(
        seq_num: u16,
        flags: u16,
        base_file_ref: u64,
        attrs: &[u8],
    ) -> [u8; 1024] {
        let mut rec = [0u8; 1024];
        rec[0..4].copy_from_slice(&MFT_RECORD_MAGIC);
        let usa_offset: u16 = 48;
        let usa_count: u16 = 3; // 1 USN + 2 sectors (1024 / 512)
        rec[4..6].copy_from_slice(&usa_offset.to_le_bytes());
        rec[6..8].copy_from_slice(&usa_count.to_le_bytes());
        rec[0x10..0x12].copy_from_slice(&seq_num.to_le_bytes());
        let first_attr: u16 = 56;
        rec[0x14..0x16].copy_from_slice(&first_attr.to_le_bytes());
        rec[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
        let bytes_in_use = (first_attr as usize + attrs.len() + 4) as u32;
        rec[0x18..0x1C].copy_from_slice(&bytes_in_use.to_le_bytes());
        rec[0x1C..0x20].copy_from_slice(&1024u32.to_le_bytes());
        rec[0x20..0x28].copy_from_slice(&base_file_ref.to_le_bytes());

        let attr_end = first_attr as usize + attrs.len();
        rec[first_attr as usize..attr_end].copy_from_slice(attrs);
        rec[attr_end..attr_end + 4].copy_from_slice(&ATTR_END_MARKER.to_le_bytes());

        // Apply reverse USA fixup so `apply_usa_fixup` validates and restores sector tails.
        let usn: u16 = 0x1234;
        let tail0 = [rec[510], rec[511]];
        let tail1 = [rec[1022], rec[1023]];
        rec[48..50].copy_from_slice(&usn.to_le_bytes());
        rec[50..52].copy_from_slice(&tail0);
        rec[52..54].copy_from_slice(&tail1);
        rec[510..512].copy_from_slice(&usn.to_le_bytes());
        rec[1022..1024].copy_from_slice(&usn.to_le_bytes());
        rec
    }

    #[test]
    fn usa_fixup_rejects_torn_sector_and_decodes_record0_runlist() {
        // Build Record 0 with a non-resident unnamed `$DATA` mapping pair:
        // Run 1: 16 clusters at LCN 100 (header 0x11, len=16, lcn_delta=+100)
        // Run 2: 8 clusters sparse (header 0x01, len=8)
        // Run 3: 32 clusters at LCN 60 (delta = -40 = 0xD8, header 0x11, len=32, lcn_delta=-40)
        let runs = [0x11u8, 16, 100, 0x01, 8, 0x11, 32, 0xD8u8, 0x00];
        let mut attr = vec![0u8; 0x48 + runs.len() + 7];
        attr[0..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
        let attr_len = ((0x40 + runs.len() + 7) & !7) as u32;
        attr.truncate(attr_len as usize);
        attr[4..8].copy_from_slice(&attr_len.to_le_bytes());
        attr[8] = 1; // non-resident
        attr[0x20..0x22].copy_from_slice(&0x40u16.to_le_bytes());
        attr[0x40..0x40 + runs.len()].copy_from_slice(&runs);

        let rec = build_test_mft_record(1, MFT_RECORD_IN_USE, 0, &attr);
        let extents = parse_mft_record_0_runlist(&rec).expect("decode runlist");
        assert_eq!(
            extents,
            vec![
                MftExtent {
                    vcn: 0,
                    lcn: 100,
                    cluster_count: 16
                },
                MftExtent {
                    vcn: 16,
                    lcn: SPARSE_LCN,
                    cluster_count: 8
                },
                MftExtent {
                    vcn: 24,
                    lcn: 60,
                    cluster_count: 32
                },
            ]
        );

        // Corrupt sector 1 tail byte -> torn write must be rejected.
        let mut torn = rec;
        torn[1022] ^= 0xFF;
        assert!(!apply_usa_fixup(&mut torn));
    }

    #[test]
    fn parse_mft_wof_record_does_not_double_count_logical_size() {
        let mut attrs = Vec::new();
        // $STANDARD_INFORMATION (48 bytes value)
        let si_len = 24u32 + 48u32;
        let mut si = vec![0u8; si_len as usize];
        si[0..4].copy_from_slice(&ATTR_STANDARD_INFORMATION.to_le_bytes());
        si[4..8].copy_from_slice(&si_len.to_le_bytes());
        si[16..20].copy_from_slice(&48u32.to_le_bytes());
        si[20..22].copy_from_slice(&24u16.to_le_bytes());
        si[24 + 0x20..24 + 0x24].copy_from_slice(&FILE_ATTRIBUTE_REPARSE_POINT.0.to_le_bytes());
        attrs.extend_from_slice(&si);

        // $FILE_NAME (Win32)
        let name_u16: Vec<u16> = "compact.dll".encode_utf16().collect();
        let fn_val_len = 0x42 + name_u16.len() * 2;
        let fn_attr_len = (24 + fn_val_len + 7) & !7;
        let mut fn_attr = vec![0u8; fn_attr_len];
        fn_attr[0..4].copy_from_slice(&ATTR_FILE_NAME.to_le_bytes());
        fn_attr[4..8].copy_from_slice(&(fn_attr_len as u32).to_le_bytes());
        fn_attr[16..20].copy_from_slice(&(fn_val_len as u32).to_le_bytes());
        fn_attr[20..22].copy_from_slice(&24u16.to_le_bytes());
        fn_attr[24..32].copy_from_slice(&5u64.to_le_bytes());
        fn_attr[24 + 0x40] = name_u16.len() as u8;
        fn_attr[24 + 0x41] = 1; // Win32
        for (i, ch) in name_u16.iter().enumerate() {
            fn_attr[24 + 0x42 + i * 2..24 + 0x44 + i * 2].copy_from_slice(&ch.to_le_bytes());
        }
        attrs.extend_from_slice(&fn_attr);

        // Unnamed non-resident $DATA (logical = 100_000, alloc = 0)
        let mut d_main = vec![0u8; 0x48];
        d_main[0..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
        d_main[4..8].copy_from_slice(&0x48u32.to_le_bytes());
        d_main[8] = 1;
        d_main[0x20..0x22].copy_from_slice(&0x40u16.to_le_bytes());
        d_main[0x28..0x30].copy_from_slice(&0u64.to_le_bytes());
        d_main[0x30..0x38].copy_from_slice(&100_000u64.to_le_bytes());
        attrs.extend_from_slice(&d_main);

        // Named "WofCompressedData" non-resident $DATA (compressed_size = 32_768, data_size = 100_000)
        let wof_name: Vec<u16> = "WofCompressedData".encode_utf16().collect();
        let wof_name_off = 0x48usize;
        let wof_len = (wof_name_off + wof_name.len() * 2 + 7) & !7;
        let mut d_wof = vec![0u8; wof_len];
        d_wof[0..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
        d_wof[4..8].copy_from_slice(&(wof_len as u32).to_le_bytes());
        d_wof[8] = 1;
        d_wof[9] = wof_name.len() as u8;
        d_wof[10..12].copy_from_slice(&(wof_name_off as u16).to_le_bytes());
        d_wof[0x20..0x22].copy_from_slice(&(wof_len as u16).to_le_bytes());
        d_wof[0x22] = 4; // compression_unit
        d_wof[0x28..0x30].copy_from_slice(&65_536u64.to_le_bytes());
        d_wof[0x30..0x38].copy_from_slice(&100_000u64.to_le_bytes());
        d_wof[0x40..0x48].copy_from_slice(&32_768u64.to_le_bytes());
        for (i, ch) in wof_name.iter().enumerate() {
            d_wof[wof_name_off + i * 2..wof_name_off + 2 + i * 2]
                .copy_from_slice(&ch.to_le_bytes());
        }
        attrs.extend_from_slice(&d_wof);

        // $REPARSE_POINT (IO_REPARSE_TAG_WOF)
        let mut rp = vec![0u8; 32];
        rp[0..4].copy_from_slice(&ATTR_REPARSE_POINT.to_le_bytes());
        rp[4..8].copy_from_slice(&32u32.to_le_bytes());
        rp[16..20].copy_from_slice(&8u32.to_le_bytes());
        rp[20..22].copy_from_slice(&24u16.to_le_bytes());
        rp[24..28].copy_from_slice(&IO_REPARSE_TAG_WOF.to_le_bytes());
        attrs.extend_from_slice(&rp);

        let rec = build_test_mft_record(7, MFT_RECORD_IN_USE, 0, &attrs);
        let temp_vsp = std::env::temp_dir().join(format!(
            "velospace_parser_test_{}.vsp",
            std::process::id()
        ));
        let vsp = VspSessionFile::create_new(&temp_vsp, r"C:\", 1).unwrap();
        let mut scratch = MftRecordScratch::default();
        let parsed = parse_mft_record(&rec, 42, true, &vsp, &mut scratch)
            .unwrap()
            .expect("parsed WOF record");

        assert_eq!(parsed.logical_size, 100_000);
        assert_eq!(parsed.allocated_size, 32_768);
        assert_eq!(parsed.node_flags & NODE_FLAG_IS_REPARSE_POINT, 0);
        assert_eq!(parsed.link_count, 1);
        assert_eq!(
            vsp.string_pool()
                .get_str(parsed.links[0].name_offset, parsed.links[0].name_len),
            Some("compact.dll")
        );

        drop(vsp);
        let _ = std::fs::remove_file(&temp_vsp);
    }
}
