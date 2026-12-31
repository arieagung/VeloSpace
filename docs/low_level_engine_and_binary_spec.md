# Spesifikasi Engine Kernel, Format Binary `.vsp` & Kontrak FFI
**Proyek:** VeloSpace — Core Engine Engineering Specification  
**Target Pembaca:** AI Developer Agents (Rust Systems Implementation)  

---

## 1. Spesifikasi Format Binary `.vsp` (Zero-Copy Persistence)

File sesi disimpan di `%LOCALAPPDATA%\VeloSpace\Sessions\vol_<serial_hex>_<hash>.vsp` dengan ACL khusus pemilik sesi. Seluruh bilangan menggunakan urutan byte **Little-Endian** (standar native `x86_64` dan `ARM64` Windows 11).

### 1.1. Tata Letak Segmen File `.vsp`

| Offset File | Ukuran | Nama Segmen | Keterangan |
| :--- | :--- | :--- | :--- |
| `0x0000_0000` | $4.096\text{ B}$ | **Header Slot A** | Header utama (*Double-Buffered Slot 0*), selaras ukuran halaman $4\text{ KB}$. |
| `0x0000_1000` | $4.096\text{ B}$ | **Header Slot B** | Header cadangan (*Double-Buffered Slot 1*), mencegah korupsi saat listrik mati. |
| `0x0000_2000` | $256\text{ KB}$ | **Directory Table & Exclusion Blob** | Tabel offset *chunk* (`NodeChunkOffsets[256]`, `StringChunkOffsets[256]`) + daftar aturan *Exclude* aktif. |
| `0x0004_2000` | $16\text{ MB}$ | **Pending Work Queue Region** | Ring buffer berisi `u32` (`NodeIndex`) direktori yang belum dipindai (untuk *Resume* Engine B). |
| `0x0104_2000+` | Kelipatan $64\text{ MB}$ | **Data Chunks (`NodeChunk` & `StringChunk`)** | Blok kontigu `FileNode` ($64\text{ B} \times 1.048.576$) dan blok teks nama file UTF-8. |

### 1.2. Struktur `VspHeader` (Double-Buffered Crash-Safe Commit)

Saat melakukan *flush* (setiap $5\text{ detik}$ di latar belakang maupun saat *Pause* / *Close App*), mesin menulis ke slot dengan `commit_seq` paling tua, memanggil `FlushViewOfFile` pada data, menghitung `xxh3_64` atas byte `0..504`, menulis *checksum* di offset `504`, lalu memanggil `FlushViewOfFile` pada halaman *header*. Saat *Resume*, mesin memilih slot (A atau B) yang memiliki `xxh3_64` **valid** dan `commit_seq` **terbesar**.

```rust
#[repr(C, align(4096))]
pub struct VspHeader {
    pub magic: [u8; 8],                 // Harus b"VELOSPC1"
    pub format_version: u32,            // 1
    pub arch_tag: u32,                  // 1 = x86_64, 2 = aarch64
    pub commit_seq: u64,                // Nomor urut commit monotonik (1, 2, 3...)
    pub session_state: u32,             // 1 = Scanning, 2 = PausedClean, 3 = Completed
    pub active_engine: u32,             // 1 = EngineA_RawMft, 2 = EngineB_DirTraversal
    pub volume_serial_number: u64,      // Dari GetVolumeInformationByHandleW
    pub volume_total_bytes: u64,
    pub volume_free_bytes: u64,
    pub cluster_size_bytes: u32,
    pub mft_record_size_bytes: u32,     // Umumnya 1024 byte pada NTFS
    pub usn_journal_id: u64,            // UsnJournalID untuk validasi resume
    pub last_recorded_usn: i64,         // Titik USN saat sesi dimulai / di-checkpoint
    pub mft_resume_record_cursor: u64,  // Cursor resume untuk Engine A
    pub node_count: u32,                // Total FileNode teralokasi saat ini
    pub root_node_idx: u32,             // Biasanya 0 (sentinel: u32::MAX)
    pub queue_head: u32,                // Indeks baca pada PendingWorkQueue
    pub queue_tail: u32,                // Indeks tulis pada PendingWorkQueue
    pub string_bytes_used: u64,         // Offset tulis berikutnya pada StringArena
    pub excluded_total_bytes: u64,      // Akumulasi byte folder yang di-exclude
    pub excluded_rule_count: u32,
    pub flags: u32,                     // Bit 0: AdminPrivilegesUsed, Bit 1: NeedsParentLinkPass
    pub last_saved_unix_ms: i64,
    pub root_path_utf16: [u16; 192],    // Path target scan (mis. "C:\" atau "D:\Projects")
    pub reserved: [u8; 4],
    pub header_xxh3_checksum: u64,      // Offset 504: XXH3-64 dari byte [0..504]
    pub page_padding: [u8; 3584],       // Padding hingga tepat 4096 byte
}
```

### 1.3. Struktur `FileNode` ($64\text{ Byte}$ Tepat — Selaras 1 CPU Cache Line)

Agen pengembang **wajib** menyertakan *static assertion* `const _: () = assert!( core::mem::size_of::<FileNode>() == 64 );`. Tidak boleh ada `String`, `Vec`, atau pointer memori di dalam struct ini! Nilai sentinel kosong adalah `NO_NODE = u32::MAX`.

```rust
pub const NO_NODE: u32 = u32::MAX;

// Bitmask untuk FileNode::flags
pub const NODE_FLAG_IS_DIR: u32             = 1 << 0;
pub const NODE_FLAG_IS_SYSTEM_PROTECTED: u32= 1 << 1;
pub const NODE_FLAG_IS_EXCLUDED: u32        = 1 << 2; // Folder ini di-exclude langsung oleh user
pub const NODE_FLAG_ANCESTOR_EXCLUDED: u32  = 1 << 3; // Turunan dari folder yang di-exclude
pub const NODE_FLAG_IS_CLOUD_ONLINE: u32    = 1 << 4; // OneDrive/Cloud unhydrated placeholder
pub const NODE_FLAG_IS_REPARSE_POINT: u32   = 1 << 5; // Junction / Symlink (jangan ditelusuri!)
pub const NODE_FLAG_IS_HARDLINK_EXTRA: u32  = 1 << 6; // Tautan ke-2 dst (allocated_size = 0 agar tak ganda)
pub const NODE_FLAG_DIR_SCANNED: u32        = 1 << 7; // Seluruh anak langsung direktori ini sudah dibaca

#[repr(C, align(64))]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
pub struct FileNode {
    pub logical_size: u64,          // [0..8]   Untuk direktori: total rekursif logical_size anak aktif
    pub allocated_size: u64,        // [8..16]  Untuk direktori: total rekursif allocated_size anak aktif
    pub parent_idx: u32,            // [16..20] Indeks induk (NO_NODE untuk root)
    pub first_child_idx: u32,       // [20..24] Indeks anak pertama (Intrusive singly-linked sibling list)
    pub next_sibling_idx: u32,      // [24..28] Indeks saudara berikutnya
    pub name_offset: u32,           // [28..32] Offset byte pada StringArena (mendukung hingga 4 GB teks nama!)
    pub descendant_files: u32,      // [32..36] Jumlah rekursif file aktif di bawah node ini
    pub descendant_dirs: u32,       // [36..40] Jumlah rekursif sub-folder aktif di bawah node ini
    pub mtime_unix_sec: i64,        // [40..48] Waktu modifikasi terakhir (detik epoch UNIX)
    pub file_id_64: u64,            // [48..56] 48-bit MFT Record Index + 16-bit Seq (untuk USN & Hardlink)
    pub name_len: u16,              // [56..58] Panjang nama UTF-8 dalam byte
    pub ext_id: u16,                // [58..60] ID ekstensi ter-interning (0 = folder/tanpa ekstensi)
    pub flags: u32,                 // [60..64] Bitmask NODE_FLAG_*
}
```

---

## 2. Spesifikasi Algoritma Kernel Windows 11

### 2.1. Engine A: Direct NTFS `$MFT` Streamer + Windows 11 `IoRing`
Digunakan otomatis bila: (1) target adalah *root* volume lokal (misal `C:\`), (2) *filesystem* adalah `NTFS`, dan (3) pembukaan *raw volume* `\\.\C:` dengan `GENERIC_READ | FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` diizinkan. Jika gagal (misalnya diblokir EDR korporat), langsung *fallback* dalam $< 10\text{ ms}$ ke **Engine B**.

1. **Inisialisasi Metadata Volume & Jurnal USN:**
   * Panggil `DeviceIoControl` dengan `FSCTL_GET_NTFS_VOLUME_DATA` untuk memperoleh `BytesPerCluster`, `BytesPerFileRecordSegment` ($1.024\text{ B}$), dan `MftValidDataLength`.
   * Panggil `FSCTL_QUERY_USN_JOURNAL` untuk mencatat `UsnJournalID` dan `NextUsn` sebagai `last_recorded_usn` sebelum rekaman pertama dibaca.
   * Buka `$MFT` (`\\.\C:\$MFT` dengan `FILE_FLAG_BACKUP_SEMANTICS` atau baca *File Record 0* dari volume) dan panggil `FSCTL_GET_RETRIEVAL_POINTERS` guna memperoleh daftar lengkap rentang lokasi fisik `(VirtualCluster, PhysicalLcn, ClusterCount)` dari seluruh fragmen `$MFT`.
2. **Streaming Asinkron via Windows 11 `IoRing`:**
   * Buat ring dengan `CreateIoRing(IORING_VERSION_3, flags, 64, 128, &handle)`.
   * Alokasikan kolam $16$ *buffer* selaras halaman ($4\text{ MB}$ per *buffer*, total $64\text{ MB}$ *ring buffer*) menggunakan `VirtualAlloc`, lalu daftarkan sekali ke kernel dengan `BuildIoRingRegisterBuffers` dan daftarkan *volume handle* dengan `BuildIoRingRegisterFileHandles`.
   * Antrekan operasi baca berurutan menggunakan `BuildIoRingReadFile` pada setiap *extent* LCN `$MFT` mulai dari `mft_resume_record_cursor`! Kernel Windows 11 menyalin blok disk langsung ke *pre-registered buffers* tanpa biaya *pinning/unpinning* halaman memori per panggilan.
3. **Penguraian Rekaman MFT Paralel (*Multi-Threaded Record Parser*):**
   * Verifikasi tanda tangan `FILE` (`0x454C4946`), terapkan *Update Sequence Array* (USA Fixup) pada akhir tiap sektor $512\text{ byte}$, dan pastikan bit `IN_USE` (`0x0001`) pada `Flags` bernilai aktif.
   * Iterasi atribut rekaman:
     * **`$STANDARD_INFORMATION` (`0x10`):** Ambil *timestamp* modifikasi dan atribut *file/cloud* (`FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`, `FILE_ATTRIBUTE_SYSTEM`, `FILE_ATTRIBUTE_REPARSE_POINT`).
     * **`$FILE_NAME` (`0x30`):** Abaikan namespace `DOS` (`2`) bila terdapat namespace `Win32` (`1`) atau `Win32 & DOS` (`3`). Ambil `ParentDirectory` FRN dan nama file. Jika terdapat lebih dari satu atribut `$FILE_NAME` non-DOS pada rekaman yang sama, tandai tautan tambahan dengan `NODE_FLAG_IS_HARDLINK_EXTRA` (`allocated_size = 0`) agar ukuran fisik tidak terhitung ganda!
     * **`$DATA` (`0x80`):** Untuk aliran utama tanpa nama (*unnamed default stream*) maupun *Alternate Data Streams* (ADS):
       * Jika *Resident*: `logical_size = value_length`, `allocated_size = 0` (data tinggal langsung di dalam $1\text{ KB}$ slot MFT).
       * Jika *Non-Resident*: `logical_size = data_size`. Jika atribut memiliki bendera `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` / *unhydrated cloud tag*, set `allocated_size = 0` dan `NODE_FLAG_IS_CLOUD_ONLINE`. Selain itu, gunakan `allocated_size` (atau `compressed_size` pada file terkompresi NTFS/WOF!).
     * **`$ATTRIBUTE_LIST` (`0x20`):** Untuk file sangat terfragmentasi yang atributnya meluber ke *extension MFT records*, gabungkan ke `BaseFileRecordSegment` induknya.
4. **Penyambungan Pohon $O(N)$ & Agregasi Ukuran Bottom-Up:**
   * Peta indeks `frn_to_node: Vec<u32>` memetakan `48-bit MFT Record Number` ke `NodeIndex` dalam $O(1)$.
   * Setelah gelombang *chunk* atau di akhir aliran MFT, hubungkan `parent_idx` -> `first_child_idx` / `next_sibling_idx`, terapkan filter *Exclusion Trie*, lalu jalankan propagasi ukuran *bottom-up* (melalui urutan *topological post-order*).
5. **Verifikasi Ruang `System Volume Information` (VSS Shadow Copies):**
   * Rekaman file *diff area* VSS (`{3808876b-c176-4e48-b7ae-04046e6cc752}`) berada di dalam `$MFT` dan secara otomatis ikut terbaca beserta ukuran *allocated cluster*-nya tanpa terkena `ERROR_SHARING_VIOLATION`!

---

### 2.2. Engine B: `NtQueryDirectoryFileEx` + Work-Stealing Traversal
Digunakan otomatis untuk: *Windows 11 Dev Drive* (`ReFS`), `ExFAT`, `FAT32`, *Network Drives* (`SMB`), pemindaian sub-folder spesifik (misal `C:\Users\Budi`), atau *fallback* bila akses *raw volume* ditolak.

1. **Pembukaan Handle Direktori Tahan Proteksi Sistem:**
   * Buka direktori menggunakan `NtOpenFile` (atau `CreateFileW`) dengan hak minimal `FILE_LIST_DIRECTORY | SYNCHRONIZE`, *share mode* penuh `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`, serta opsi:
     `FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT | FILE_OPEN_REPARSE_POINT`.
   * **Mengapa File Sistem Terkunci Tidak Pernah Gagal:** Bendera `FILE_OPEN_FOR_BACKUP_INTENT` (dengan `SeBackupPrivilege` aktif) mengizinkan pembukaan `System Volume Information` dan `WindowsApps`. Ukuran `pagefile.sys`, `hiberfil.sys`, dan file *shadow copy* dibaca langsung dari struktur entri direktori induknya **tanpa pernah membuka *handle* ke file terkunci tersebut**!
2. **Sapuan Direktori Berkecepatan Tinggi:**
   * Setiap *worker thread* memiliki satu *buffer* privat $64\text{ KB}$ selaras $64\text{-byte}$ dan memanggil `NtQueryDirectoryFileEx` dengan kelas `FileIdExtdDirectoryInfo` (`60`).
   * Kelas `FileIdExtdDirectoryInfo` langsung mengembalikan dalam satu *syscall*: `FileName`, `EndOfFile` (*logical size*), `AllocationSize` (*allocated size*), `FileAttributes`, `ReparsePointTag`, dan `FileId` ($128\text{-bit}$ `FILE_ID_128`, esensial untuk ReFS & deduplikasi *hardlink*!).
3. **Deteksi Cloud Placeholder & Reparse Point:**
   * Periksa `CfGetPlaceholderStateFromAttributeTag(FileAttributes, ReparsePointTag)`: jika mengandung `CF_PLACEHOLDER_STATE_PARTIAL` atau *unhydrated*, tandai `NODE_FLAG_IS_CLOUD_ONLINE` dan gunakan `AllocationSize` aktual di disk lokal (biasanya $0\text{ B}$).
   * Jika `FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0` dan bukan sekadar placeholder direktori OneDrive lokal yang terhidrasi (yaitu merupakan *Mount Point*, *Directory Junction* `IO_REPARSE_TAG_MOUNT_POINT`, atau *Symlink* `IO_REPARSE_TAG_SYMLINK`), catat *node*-nya dengan `NODE_FLAG_IS_REPARSE_POINT` dan **JANGAN masukkan ke antrean *traversal*** (mencegah *infinite loop*!).
4. **Penjadwalan Work-Stealing & Persistensi Antrean:**
   * Sub-direktori baru dialokasikan di `NodeArena`, dicek terhadap *RCU Exclusion Trie*, dan jika lolos didorong ke `PendingWorkQueue` (di memori `.vsp`) sekaligus didistribusikan melalui `crossbeam_deque::Worker<u32>`. Saat sebuah direktori selesai dipindai, *worker* menandai `NODE_FLAG_DIR_SCANNED` dan menambahkan akumulasi ukuran anak-anaknya ke rantai leluhur (`fetch_add` atomik pada bayangan agregat atau agregasi per-batch bebas kontensi).

---

## 3. Siklus Hidup Pause, Close-Run Resume & USN Delta Sync

### 3.1. Algoritma Pause & Close (< 150 ms)
1. UI memanggil `vs_scan_pause(session_handle)` atau `vs_session_hibernate_and_close(session_handle)`.
2. Flag global `AtomicU8` diubah ke `STATE_PAUSING`.
3. Semua *worker* memeriksa flag ini di setiap batas *buffer* ($64\text{ KB}$ pada Engine B atau $4\text{ MB}$ pada Engine A — waktu tunggu rata-rata $< 5\text{ ms}$).
4.Pada **Engine B**, setiap *worker* menguras sisa `NodeIndex` dari *local work-stealing deque* kembali ke `PendingWorkQueue` di file `.vsp`. Pada **Engine A**, posisi rekaman MFT terakhir yang sudah terkomit penuh dicatat ke `mft_resume_record_cursor`.
5. Orkestrator menulis *Double-Buffered `VspHeader`* baru dengan `session_state = PausedClean`, menghitung `xxh3_64`, dan memanggil `FlushViewOfFile`.

### 3.2. Algoritma Resume & Rekonsiliasi `$UsnJrnl`
Saat aplikasi dibuka kembali dan pengguna menekan **Resume** pada sesi `.vsp`:
1. Petakan file `.vsp` dengan `MapViewOfFile`, validasi *Header Slot A vs Slot B* menggunakan `xxh3_64`, dan cocokkan `volume_serial_number` dengan drive target.
2. **Rekonsiliasi Delta `$UsnJrnl` (Jika Volume Mendukung USN Journal):**
   * Panggil `FSCTL_QUERY_USN_JOURNAL`.
   * Pastikan `UsnJournalID == header.usn_journal_id` dan `header.last_recorded_usn >= FirstUsn`. (Jika jurnal tergulung/dihapus OS karena sesi ditinggal berbulan-bulan, beri kode status `VS_WARN_USN_WRAPPED` ke UI agar pengguna dapat memilih lanjut apa adanya atau *fast rescan*).
   * Baca rekaman perubahan dari `header.last_recorded_usn` hingga `NextUsn` menggunakan `FSCTL_READ_USN_JOURNAL` (`READ_USN_JOURNAL_DATA_V1`):
     * `USN_REASON_FILE_DELETE`: Cari `FileReferenceNumber` pada tabel indeks `file_id_64 -> NodeIndex`. Jika node tersebut sudah terpindai sebelumnya, kurangi ukurannya dari seluruh leluhur dan tandai node telah dihapus.
     * `USN_REASON_FILE_CREATE | USN_REASON_DATA_EXTEND | USN_REASON_DATA_TRUNCATION`: Jika direktori induknya (`ParentFileReferenceNumber`) sudah memiliki flag `NODE_FLAG_DIR_SCANNED`, ambil ukuran terbaru file tersebut via `GetFileInformationByHandleEx`, perbarui selisih (*delta*) ukurannya ke rantai leluhur! (Jika induknya belum dipindai, abaikan karena nanti akan terpindai secara alami saat giliran antreannya tiba).
   * Perbarui `header.last_recorded_usn = current_next_usn`.
3. Lanjutkan pemindaian dari `mft_resume_record_cursor` (Engine A) atau isi ulang *work-stealing pool* dari `PendingWorkQueue[queue_head..queue_tail]` (Engine B).

---

## 4. Algoritma On-the-Fly Folder Exclusion (Lock-Free RCU)

### 4.1. Struktur Data `ExclusionSnapshot`
Dipegang di dalam `arc_swap::ArcSwap<ExclusionSnapshot>` sehingga ratusan juta pembacaan oleh *worker thread* berjalan **tanpa lock (`load()`)**:
* `excluded_node_ids: HashSet<u32>`: Kumpulan `NodeIndex` spesifik yang dikecualikan lewat klik kanan.
* `exact_folder_names_lower: HashSet<Box<str>>`: Pencocokan $O(1)$ *case-insensitive* nama folder (misal `"node_modules"`, `".git"`).
* `path_prefix_trie: RadixTrie`: Pencocokan prefiks path absolut dalam $O(\text{jumlah segmen})$.
* `glob_matcher: GlobSet`: Pencocokan pola *wildcard* (dikompilasi menjadi satu DFA terpadu).

### 4.2. Prosedur *Live Exclude* Saat Scanning Berjalan
Ketika pengguna mengecualikan `target_node_idx` (atau pola nama folder `P`) saat pemindaian aktif:
1. **Atomic RCU Swap:** Klon `ExclusionSnapshot`, tambahkan aturan baru, simpan ke `ExclusionBlob` di `.vsp`, dan panggil `rcu_rules.store(Arc::new(new_snapshot))`. Mulai mikrodetik itu, seluruh *worker* otomatis mengabaikan sub-direktori baru yang cocok dengan aturan tersebut (*Zero-Syscall Queue Pruning*).
2. **Instant Ancestor Subtraction ($O(D)$):** Untuk setiap node tertinggi `X` di `NodeArena` yang baru terkena aturan ini dan belum memiliki `NODE_FLAG_IS_EXCLUDED | NODE_FLAG_ANCESTOR_EXCLUDED`:
   * Set `Node[X].flags |= NODE_FLAG_IS_EXCLUDED`.
   * Ambil `delta_logical = Node[X].logical_size`, `delta_alloc = Node[X].allocated_size`, `delta_files = Node[X].descendant_files`, `delta_dirs = Node[X].descendant_dirs + 1`.
   * Tambahkan `delta_alloc` ke `header.excluded_total_bytes`.
   * Telusuri ke atas `curr = Node[X].parent_idx` hingga `root`: kurangi `logical_size`, `allocated_size`, `descendant_files`, dan `descendant_dirs` pada `Node[curr]` sebesar nilai *delta* tersebut!
   * Tandai halaman tampilan UI sebagai *dirty* (`ui_generation.fetch_add(1)`). Dalam frame berikutnya ($< 16\text{ ms}$), *TreeGrid* dan *Direct2D Treemap* langsung menyusut dan merefleksikan ruang tanpa folder tersebut!
3. **Un-Exclude (Pembatalan Pengecualian):**
   * Hapus aturan dari `ExclusionSnapshot`, bersihkan `NODE_FLAG_IS_EXCLUDED`.
   * Jika sub-pohon `X` sudah terpindai lengkap (`NODE_FLAG_DIR_SCANNED` secara rekursif), cukup tambahkan kembali `Node[X].allocated_size` ke rantai leluhurnya dalam $O(D)$! Jika sebelumnya pemindaian sub-pohon `X` terpotong di tengah jalan, masukkan sub-direktori di bawah `X` yang belum memiliki `NODE_FLAG_DIR_SCANNED` ke antrean **Engine B** untuk dipindai secara inkremental!

---

## 5. Kontrak Lengkap C-ABI FFI (`velospace_ffi`)

Fungsi-fungsi berikut diekspor oleh `velospace-ffi` (`cdylib`) dan di-generate otomatis ke C# menggunakan `csbindgen`:

```rust
#[repr(C)]
pub struct VsTelemetrySnapshot {
    pub session_state: u32,          // 0=Idle, 1=Scanning, 2=Paused, 3=Completed, 4=Error
    pub active_engine: u32,          // 1=RawMFT, 2=NtDirTraversal
    pub is_elevated_admin: u8,
    pub progress_permille: u16,      // 0..=1000 (mis. 684 = 68.4%)
    pub scanned_files: u64,
    pub scanned_dirs: u64,
    pub total_allocated_bytes: u64,
    pub total_logical_bytes: u64,
    pub excluded_bytes: u64,
    pub throughput_files_per_sec: u32,
    pub ui_tree_generation: u64,     // Bertambah setiap kali data agregat berubah
}

#[repr(C)]
pub struct VsUiRowDto {
    pub node_idx: u32,
    pub depth: u16,
    pub is_expanded: u8,
    pub has_children: u8,
    pub flags: u32,                  // Bitmask: Dir, System, Excluded, Cloud, Reparse
    pub allocated_size: u64,
    pub logical_size: u64,
    pub parent_share_permille: u16,  // Persentase terhadap parent (0..=1000)
    pub ext_color_rgba: u32,
    pub descendant_files: u32,
    pub descendant_dirs: u32,
    pub mtime_unix_sec: i64,
    pub name_utf8_ptr: *const u8,    // Pointer langsung ke StringArena (valid selama sesi hidup!)
    pub name_utf8_len: u16,
}

// --- Lifecycle & Privilese ---
#[unsafe(no_mangle)] pub extern "C" fn vs_init_runtime() -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_is_admin_with_backup_priv() -> u8;
#[unsafe(no_mangle)] pub extern "C" fn vs_list_saved_sessions(out_json_buf: *mut u8, cap: u32) -> i32;

// --- Kontrol Pemindaian & Sesi ---
#[unsafe(no_mangle)] pub extern "C" fn vs_scan_start(root_utf16: *const u16, io_low_priority: u8, out_session: *mut usize) -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_scan_pause(session: usize) -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_scan_resume_in_memory(session: usize) -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_session_open_and_resume(vsp_path_utf16: *const u16, apply_usn_sync: u8, out_session: *mut usize) -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_session_hibernate_and_close(session: usize) -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_session_discard(vsp_path_utf16: *const u16) -> i32;

// --- On-the-Fly Exclusion ---
#[unsafe(no_mangle)] pub extern "C" fn vs_exclude_node_live(session: usize, node_idx: u32) -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_exclude_pattern_live(session: usize, pattern_utf8: *const u8, len: u32, rule_kind: u32) -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_unexclude_rule_live(session: usize, rule_id: u32) -> i32;

// --- Proyeksi Virtualized TreeGrid (O(ViewportSize), Zero Managed Heap Bloat) ---
#[unsafe(no_mangle)] pub extern "C" fn vs_tree_set_sort(session: usize, column: u32, descending: u8) -> u32; // Mengembalikan total_visible_flat_rows
#[unsafe(no_mangle)] pub extern "C" fn vs_tree_toggle_expand(session: usize, node_idx: u32) -> u32;         // Mengembalikan total_visible_flat_rows
#[unsafe(no_mangle)] pub extern "C" fn vs_tree_fetch_viewport(
    session: usize,
    start_flat_row: u32,
    row_count: u32,
    out_rows: *mut VsUiRowDto
) -> u32;

// --- Direct2D GPU Treemap Interop (WinUI 3 SwapChainPanel) ---
#[unsafe(no_mangle)] pub extern "C" fn vs_treemap_attach_panel(session: usize, swapchain_panel_unk: *mut core::ffi::c_void, width: f32, height: f32, dpi_scale: f32) -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_treemap_resize(session: usize, width: f32, height: f32, dpi_scale: f32) -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_treemap_set_zoom_root(session: usize, node_idx: u32) -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_treemap_hit_test(session: usize, x_dip: f32, y_dip: f32, out_node_idx: *mut u32) -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_treemap_render_frame(session: usize, hovered_node_idx: u32, selected_node_idx: u32) -> i32;
#[unsafe(no_mangle)] pub extern "C" fn vs_get_telemetry(session: usize, out_telemetry: *mut VsTelemetrySnapshot) -> i32;
```