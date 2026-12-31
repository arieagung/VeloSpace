# Spesifikasi GUI WinUI 3, Struktur Monorepo & Playbook AI Agent
**Proyek:** VeloSpace — GUI Specification & Autonomous Agent Implementation Guide  
**Target Pembaca:** AI Developer Agents & Frontend/Desktop Engineers  

---

## 1. Struktur Monorepo Standar

Agen pengembang **harus** mengikuti tata letak direktori berikut secara presisi agar skrip *build*, pembangkitan FFI `csbindgen`, dan *output DLL* tersambung otomatis tanpa konfigurasi manual:

```
velospace/
├── Cargo.toml                          # Rust Workspace Root (resolver = "2")
├── scripts/
│   ├── build_all.ps1                   # Build Rust release -> generate C# FFI -> build WinUI 3
│   └── verify_admin_tests.ps1          # Pengujian integrasi System Folders & Crash-Resume
├── crates/
│   ├── velospace-core/                 # Mesin inti bebas-GUI (mudah diuji via cargo test)
│   │   ├── src/
│   │   │   ├── lib.rs
│   │   │   ├── arena/                  # Chunked mmap .vsp, Double-Buffered Header, FileNode
│   │   │   │   ├── mod.rs
│   │   │   │   ├── header.rs
│   │   │   │   └── string_pool.rs
│   │   │   ├── privileges.rs           # SeBackupPrivilege, SeSecurityPrivilege, UAC helper
│   │   │   ├── engine_mft/             # Engine A: Raw NTFS $MFT + Win11 IoRing reader
│   │   │   │   ├── mod.rs
│   │   │   │   ├── ioring_reader.rs
│   │   │   │   └── record_parser.rs
│   │   │   ├── engine_dir/             # Engine B: NtQueryDirectoryFileEx + Work-Stealing
│   │   │   │   ├── mod.rs
│   │   │   │   ├── nt_dir_query.rs
│   │   │   │   └── cloud_reparse.rs
│   │   │   ├── usn_sync.rs             # Rekonsiliasi delta $UsnJrnl saat Resume
│   │   │   ├── exclusion.rs            # Lock-Free ArcSwap Radix Trie + O(D) delta subtraction
│   │   │   └── flat_projection.rs      # Indeks baris visible TreeGrid terurut untuk UI
│   │   └── tests/                      # Unit & integration tests (arena crash, exclusion math)
│   ├── velospace-render-d2d/           # Direct2D 1.3 + DirectWrite + DXGI Squarified Treemap
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── layout_squarified.rs    # Perhitungan persegi panjang Treemap paralel
│   │       └── d2d_swapchain.rs        # ISwapChainPanelNative COM binding & cushion shader/brush
│   ├── velospace-ffi/                  # Crate cdylib pengekspor C-ABI + build.rs (csbindgen)
│   │   ├── build.rs                    # Menulis NativeMethods.g.cs ke gui/VeloSpace.App/Interop/
│   │   └── src/lib.rs
│   └── velospace-shellext/             # Native COM DLL ringan untuk IExplorerCommand Win11
│       └── src/lib.rs
└── gui/
    └── VeloSpace.App/                  # Proyek C# WinUI 3 Unpackaged
        ├── VeloSpace.App.csproj
        ├── app.manifest                # PerMonitorV2, longPathAware, asInvoker
        ├── App.xaml / App.xaml.cs
        ├── Interop/
        │   ├── NativeMethods.g.cs      # Auto-generated oleh csbindgen (JANGAN DIEDIT MANUAL)
        │   └── EngineSessionSafeHandle.cs
        ├── ViewModels/
        │   ├── MainWorkspaceViewModel.cs
        │   ├── ExclusionManagerViewModel.cs
        │   └── SavedSessionBannerViewModel.cs
        ├── Controls/
        │   ├── VirtualTreeGrid.xaml    # Kontrol berbasis ScrollViewer + ItemsRepeater kustom
        │   └── Direct2DTreemapHost.cs  # Wrapper SwapChainPanel + pointer/tooltip dispatcher
        └── Views/
            ├── MainWindow.xaml
            ├── ExclusionFlyout.xaml
            └── SystemDeleteGuardDialog.xaml
```

### Konfigurasi Kunci `VeloSpace.App.csproj`
Pastikan properti berikut selalu aktif pada proyek WinUI 3:
```xml
<PropertyGroup>
  <OutputType>WinExe</OutputType>
  <TargetFramework>net9.0-windows10.0.26100.0</TargetFramework>
  <TargetPlatformMinVersion>10.0.22000.0</TargetPlatformMinVersion>
  <WindowsPackageType>None</WindowsPackageType>
  <WindowsAppSDKSelfContained>true</WindowsAppSDKSelfContained>
  <AllowUnsafeBlocks>true</AllowUnsafeBlocks>
  <ApplicationManifest>app.manifest</ApplicationManifest>
  <Platforms>x64;ARM64</Platforms>
</PropertyGroup>
```

---

## 2. Arsitektur Detail GUI (WinUI 3 + Direct2D)

### 2.1. Tata Letak Jendela Utama (Wireframe Fungsional)

```
+---------------------------------------------------------------------------------------+
| [VeloSpace]  Pemetaan Penyimpanan                         [ADMIN: SYSTEM READY] [_][X]|
+---------------------------------------------------------------------------------------+
| [Drive: C:\ NVMe NTFS (812/931 GB) v] [ || Pause ] [ Stop ] | [Exclusions (3)] [Elevate]|
+---------------------------------------------------------------------------------------+
| (!) Sesi Tertunda: Drive D:\ Media (74,2% - 2,1 Juta file)  [Resume] [Lihat] [Hapus]  |
+-------------------------------------------------------+-------------------------------+
| HIRARKI DIREKTORI (TreeGrid)                          | EKSTENSI & TIPE FILE          |
| Nama                         Alokasi    %    File     | [■] .vhdx   142,4 GB  (17,5%) |
| v [C:\]                      812,4 GB  100%  1.842.110| [■] .sys     68,1 GB   (8,4%) |
|   > Users                    390,2 GB   48%    912.004| [■] .dll     54,9 GB   (6,7%) |
|   > Windows [SYSTEM]         118,6 GB   14%    420.118| [■] .mp4     49,0 GB   (6,0%) |
|   > System Volume Info [SYS]  64,0 GB    8%        142| [■] .pak     22,3 GB   (2,7%) |
|   > Program Files\WindowsApps 48,1 GB    6%    195.330| ...                           |
+-------------------------------------------------------+-------------------------------+
| PETA VISUAL RUANG PENYIMPANAN (Direct2D 120 FPS Interactive Cushion Treemap)          |
| +-----------------------------------+-----------------------+-----------------------+ |
| | Users\Budi\AppData\Local\Docker   | Windows\WinSxS        | System Volume Info    | |
| | ext4.vhdx (128,0 GB)              |                       | {3808876b...} (60 GB) | |
| |                                   +-----------+-----------+-----------------------+ |
| |                                   | Installer | pagefile  | WindowsApps           | |
| +-----------------------------------+-----------+-----------+-----------------------+ |
+---------------------------------------------------------------------------------------+
| Engine: Raw NTFS MFT + IoRing | 642.000 file/dtk | Excluded: 18,4 GB | Sesi Tersimpan |
+---------------------------------------------------------------------------------------+
```

### 2.2. Mekanisme *Virtualized Flat-Tree Projection* (`VirtualTreeGrid`)
Kesalahan fatal yang **dilarang dilakukan agen** adalah menggunakan kontrol bawaan `Microsoft.UI.Xaml.Controls.TreeView` dengan mengikat jutaan `ObservableCollection<FolderItem>`.
* **Implementasi Wajib:**
  1. Di sisi Rust (`flat_projection.rs`), simpan daftar datar `visible_rows: Vec<(u32 /* node_idx */, u16 /* depth */)>` yang hanya memuat baris-baris dari cabang pohon yang sedang dibuka (*expanded*) oleh pengguna (biasanya hanya beberapa ratus hingga beberapa ribu baris, meskipun total file di arena mencapai $10.000.000$!).
  2. Di sisi WinUI 3, gunakan `ScrollViewer` vertikal yang tingginya diatur ke `total_visible_flat_rows * ROW_HEIGHT_DIP` ($28\text{ DIP}$ per baris).
  3. Saat pengguna menggulir layar (*scroll*) atau setiap `DispatcherQueueTimer` berdetak ($30\text{ Hz}$ saat pemindaian aktif), C# menghitung indeks baris pertama yang tampak (`firstRow = (uint)(VerticalOffset / 28.0)`) dan jumlah baris di layar (`count = (uint)(ViewportHeight / 28.0) + 4`), lalu memanggil `vs_tree_fetch_viewport(session, firstRow, count, spanPtr)` dan memperbarui pool tetap $\approx 45$ elemen visual XAML di layar (*DOM/XAML Recycling*).
  4. Hasil: Konsumsi RAM UI konstan $O(1)$ dan *scrolling* sehalus $120\text{ FPS}$ pada volume $50\text{ juta}$ file!

### 2.3. Integrasi `SwapChainPanel` Direct2D & Cushion Treemap
1. Saat `SwapChainPanel` dimuat di XAML, C# mengambil pointer COM `IUnknown` dari panel tersebut (`WinRT.MarshalInspectable<SwapChainPanel>.FromManaged(panel)`) dan mengirimkannya sekali ke Rust melalui `vs_treemap_attach_panel(...)`.
2. Di Rust (`d2d_swapchain.rs`):
   * Buat perangkat Direct3D 11 (`D3D11_CREATE_DEVICE_BGRA_SUPPORT`), peroleh `IDXGIDevice`, buat `ID2D1Device` & `ID2D1DeviceContext`, serta buat `IDXGISwapChain1` (`DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL`).
   * Lakukan `QueryInterface` ke `ISwapChainPanelNative` pada pointer WinUI 3, lalu panggil `SetSwapChain(&swapchain)`.
3. **Algoritma *Squarified Treemap*:**
   * Gunakan algoritma *Squarified Treemap* (Bruls, Huizing, van Wijk) yang menjaga rasio aspek persegi panjang mendekati $1:1$.
   * **Pruning Piksel Sub-Ambang:** Hentikan pembagian rekursif kotak apabila luas kotak pada layar $< 4,0\text{ DIP}^2$ (menggambar satu kotak agregat berwarna rata-rata jauh lebih tajam dan menjaga waktu *render* per frame selalu $< 2\text{ ms}$!).
   * Gunakan gradien radial/linier halus (*2D Cushion Shading* via `ID2D1LinearGradientBrush` ber-cache) agar batas hierarki direktori terlihat jelas secara tiga dimensi.
4. **Interaksi Mouse Instan:**
   * `PointerMoved` pada `SwapChainPanel` memanggil `vs_treemap_hit_test(x, y)` (menelusuri kotak ter-cache dalam $< 50\ \mu\text{s}$), menggambar *highlight border* putih tajam via `vs_treemap_render_frame`, dan menampilkan *TeachingTip / Tooltip* berisi path lengkap, *Allocated Size*, *Logical Size*, dan jumlah file.
   * Klik ganda (*Double-Tap*) memanggil `vs_treemap_set_zoom_root(hit_node)` untuk masuk ke sub-folder (dilengkapi bar navigasi *Breadcrumb* di atas Treemap untuk kembali ke induk).
   * Klik kanan membuka `MenuFlyout` WinUI 3 yang sama persis dengan klik kanan pada *TreeGrid*, termasuk aksi **Exclude This Folder Now**!

### 2.4. Guardrails Keamanan UI untuk Folder `[SYSTEM]`
* Setiap baris dengan bit `NODE_FLAG_IS_SYSTEM_PROTECTED` (atau berada di bawah `C:\Windows`, `C:\System Volume Information`, `C:\Program Files\WindowsApps`, serta file sistem root seperti `pagefile.sys` / `hiberfil.sys`) diberi lencana visual `[SYSTEM]` berwarna *Amber/Warning*.
* Pada menu konteks klik kanan untuk item berflag `[SYSTEM]`, menu **Delete / Move to Recycle Bin** secara *default* dinonaktifkan (*disabled*) dengan keterangan *"Protected Windows System Component"* agar pengguna tidak merusak sistem operasi secara tidak sengaja.

---

## 3. Playbook Eksekusi untuk AI Developer Agent

Bagian ini adalah instruksi operasional langsung bagi *AI Coding Agent* yang mengimplementasikan basis kode VeloSpace.

### 3.1. Delapan Aturan Besi (Hard Invariants & Anti-Patterns)

1. **DILARANG Mengalokasikan Heap Per-File:** Di dalam jalur panas pemindaian (`engine_mft` dan `engine_dir`), dilarang keras membuat `String`, `PathBuf`, `Box`, atau `Vec` per file. Semua nama file ditulis langsung ke `StringArena` (buffer kontigu) dan semua metadata ditulis langsung ke slot `FileNode` ($64\text{ byte}$).
2. **DILARANG Menyimpan Pointer Absolut di `.vsp`:** Semua relasi antar *node* dan teks di `NodeArena` maupun `PendingWorkQueue` **wajib** berupa offset/indeks `u32`, karena alamat dasar `MapViewOfFile` pasti berbeda ketika aplikasi ditutup lalu dijalankan kembali (*Close-Run Resume*).
3. **DILARANG Menelusuri Reparse Points / Junctions:** Selalu periksa `FILE_ATTRIBUTE_REPARSE_POINT` (kecuali direktori lokal OneDrive yang bukan *junction/symlink* siklik). Menelusuri `C:\Documents and Settings` atau *symlink* siklik akan merusak akurasi ukuran disk dan memicu *infinite loop*.
4. **DILARANG Membuka File Sistem Terkunci untuk Sekadar Mengecek Ukuran:** Jangan pernah memanggil `CreateFileW` pada `pagefile.sys`, `hiberfil.sys`, `swapfile.sys`, atau file di dalam `System Volume Information`. Ambil ukurannya langsung dari rekaman `$MFT` (Engine A) atau dari struktur `FILE_ID_EXTD_DIR_INFO` saat mengenumerasi direktori induknya (Engine B).
5. **DILARANG Memakai Opcode Fiktif pada `IoRing`:** Gunakan `IoRing` (`IORING_OP_READ` + *registered buffers*) untuk pembacaan blok volume/file asinkron pada Engine A, dan gunakan `NtQueryDirectoryFileEx` langsung dari *worker pool* pada Engine B.
6. **JAGA Invarian Matematika Pohon Setiap Saat:** Pada kondisi pemindaian tenang (*paused* atau *completed*), persamaan invarian berikut **wajib** bernilai benar:
   $$\text{Node}[\text{Root}].\text{allocated\_size} + \text{Header}.\text{excluded\_total\_bytes} = \sum_{i \in \text{ScannedActiveAndExcludedLeaves}} \text{Leaf}[i].\text{allocated\_size}$$
7. **ISOLASI Blok `unsafe`:** Setiap pemanggilan FFI Win32/NTAPI di Rust wajib dibungkus dalam modul tipis dengan komentar `// SAFETY:` yang menjelaskan validitas masa hidup (*lifetime*), penyelarasan memori (*alignment*), dan pemeriksaan nilai balik `NTSTATUS` / `HRESULT`.
8. **JANGAN Memblokir Thread UI WinUI 3:** Fungsi FFI yang dipanggil dari *UI Thread* C# (`vs_scan_pause`, `vs_exclude_node_live`, `vs_tree_fetch_viewport`, `vs_get_telemetry`) harus bersifat non-blocking dan kembali dalam $< 5\text{ ms}$ (operasi *flush* file `.vsp` saat *Close* boleh menunggu sinyal komit maksimal $150\text{ ms}$ dengan indikator penutupan halus).

---

### 3.2. Urutan Milestone Implementasi & Gerbang Verifikasi (Definition of Done)

Agen pengembang harus mengerjakan proyek secara berurutan dari **Milestone 1 hingga Milestone 7**, dan **dilarang melangkah ke milestone berikutnya** sebelum seluruh tes otomatis pada milestone aktif lulus (`cargo test --workspace` & `dotnet build`).

#### Milestone 1: Memory-Mapped Chunked Arena & Crash-Safe `.vsp` Header
* **Tugas:** Implementasikan `crates/velospace-core/src/arena/` (`VspHeader` *double-buffered*, `FileNode` $64\text{ B}$, `ChunkedNodeArena`, `StringPool`, `PendingWorkQueue`, dan *checksum* `XXH3-64`).
* **Gerbang Verifikasi (`cargo test -p velospace-core arena`):**
  * Tes statis ukuran `size_of::<FileNode>() == 64` dan `size_of::<VspHeader>() == 4096`.
  * Tes alokasi $2.000.000$ *node* melintasi batas *chunk* tanpa menggeser referensi *chunk* pertama.
  * Tes simulasi *corrupt power-loss*: rusak byte acak pada *Header Slot B* dengan `commit_seq = 5`, pastikan pemuat sesi otomatis pulih menggunakan *Header Slot A* (`commit_seq = 4`) dalam $< 20\text{ ms}$.

#### Milestone 2: Privilege Manager & Engine B (`NtQueryDirectoryFileEx` + Pause/Close-Resume)
* **Tugas:** Implementasikan `privileges.rs` (`SeBackupPrivilege`), `engine_dir/` (`NtQueryDirectoryFileEx` dengan `FileIdExtdDirectoryInfo`, deteksi *Cloud Files* & *Reparse Point*, *Work-Stealing Deque*), serta siklus penuh `Start -> Pause -> Close (.vsp) -> Reopen -> Resume`.
* **Gerbang Verifikasi:**
  * Buat pohon direktori uji berisi $50.000$ file, satu *directory junction* siklik, dan satu *hardlink*. Pastikan pemindaian selesai tanpa *infinite loop* dan *hardlink* tidak dihitung dua kali.
  * Uji jeda paksa di tengah pemindaian ($\approx 40\%$), jatuhkan (*drop*) seluruh objek memori `Session`, buka kembali file `.vsp` dari disk, lanjutkan hingga $100\%$, dan buktikan *hash* pohon serta total byte **identik $100\%$** dengan pemindaian penuh tanpa jeda!

#### Milestone 3: Engine A (Raw NTFS `$MFT` + Win11 `IoRing`) & Automatic Fallback
* **Tugas:** Implementasikan `engine_mft/` (ekstraksi `FSCTL_GET_RETRIEVAL_POINTERS`, pembacaan berurutan $4\text{ MB}$ via Windows 11 `IoRing` dengan *registered buffers*, penguraian USA fixup, `$STANDARD_INFORMATION`, `$FILE_NAME`, `$DATA` resident/non-resident/compressed, dan `$ATTRIBUTE_LIST`) serta logika pemilihan otomatis Engine A vs Engine B.
* **Gerbang Verifikasi:**
  * Dalam sesi Administrator pada volume NTFS `C:\`, pastikan `C:\System Volume Information` dan `C:\Windows\WinSxS` terpetakan tanpa satu pun kegagalan akses, serta selisih total `allocated_size` terhadap kapasitas terpakai volume (`Total - Free`) berada dalam toleransi target PRD.
  * Uji *mock failure* pembukaan `\\.\C:` dan pastikan mesin otomatis beralih ke Engine B tanpa *error* ke pengguna.

#### Milestone 4: Lock-Free RCU On-the-Fly Exclusion & USN Journal Delta Sync
* **Tugas:** Implementasikan `exclusion.rs` (`ArcSwap<ExclusionSnapshot>`, pemangkasan antrean *live*, pengurangan ukuran leluhur $O(D)$, dan *Un-exclude*) serta `usn_sync.rs` (`FSCTL_READ_USN_JOURNAL` saat *Resume*).
* **Gerbang Verifikasi:**
  * Jalankan tes konkurensi: saat Engine B memindai direktori aktif, suntikkan aturan *on-the-fly exclude* pada $3$ cabang folder berbeda, verifikasi persamaan invarian matematika pohon tetap terpenuhi hingga byte terakhir, lalu lakukan *un-exclude* dan pastikan ukuran kembali utuh.
  * Uji *USN Sync*: pindai folder uji hingga $50\%$, jeda & tutup sesi, tambah file $10\text{ MB}$ di sub-folder yang *sudah* dipindai dan hapus file $4\text{ MB}$, buka kembali sesi & jalankan *Resume + USN Sync*, pastikan total akhir bertambah bersih $+6\text{ MB}$ secara akurat!

#### Milestone 5: Direct2D GPU Renderer & C-ABI FFI (`csbindgen`)
* **Tugas:** Implementasikan `velospace-render-d2d` (*Squarified Cushion Treemap*, *hit-testing*, dan pengikatan `ISwapChainPanelNative`) serta `velospace-ffi` yang mengekspor kontrak C-ABI dan menghasilkan `NativeMethods.g.cs`.
* **Gerbang Verifikasi:**
  * Jalankan `cargo build --release` pada `x86_64` (dan periksa kompilasi target `aarch64-pc-windows-msvc`), pastikan `velospace_ffi.dll` dan `NativeMethods.g.cs` terbentuk bersih tanpa peringatan FFI.

#### Milestone 6: Aplikasi GUI WinUI 3 Unpackaged
* **Tugas:** Bangun `gui/VeloSpace.App` dengan tema *Fluent Mica Alt*, *Session Recovery Banner*, *CommandBar* (`Start / Pause / Resume`, `Elevate`, `Exclusions Flyout`), `VirtualTreeGrid` berbasis `ItemsRepeater`, `Direct2DTreemapHost` (`SwapChainPanel`), menu konteks klik kanan *On-the-Fly Exclude*, serta proteksi folder `[SYSTEM]`.
* **Gerbang Verifikasi:**
  * Verifikasi penggunaan memori total proses `velospace.exe` di Task Manager / Windows Performance Analyzer tetap efisien saat memuat $1.000.000$ entri, *frame rate* Treemap stabil pada $60\text{--}120\text{ FPS}$ saat di-*hover*, dan penutupan jendela aplikasi saat memindai selesai menyimpan sesi `.vsp` dalam $< 150\text{ ms}$.

#### Milestone 7: Ekstensi Shell `IExplorerCommand` Windows 11 & Pengemasan Rilis
* **Tugas:** Implementasikan `crates/velospace-shellext` (COM DLL murni Rust untuk menu klik kanan *"Scan with VeloSpace"* di File Explorer Windows 11) beserta skrip pendaftaran Sparse MSIX dan paket instalasi akhir.