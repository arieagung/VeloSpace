# Dokumen Tech Stack & Arsitektur Sistem (TDD & ADR)
**Proyek:** VeloSpace — High-Performance Windows 11 Disk Space Mapper  
**Target Pembaca:** AI Developer Agents & Systems/UI Engineers  
**Status:** Approved Baseline Architecture  

---

## 1. Matriks Pemilihan Tech Stack Optimal

Untuk memenuhi target ekstrem pada PRD (pemindaian $\le 2,5\text{ detik}$ per $10^6$ file pada NTFS, pemakaian RAM $\le 140\text{ MB}$ per $10^6$ file, *Pause/Close-Resume* $< 150\text{ ms}$, serta GUI *native* Windows 11 berkecepatan $120\text{ FPS}$), VeloSpace menggunakan arsitektur **Hybrid Native Dual-Layer**: **Rust** pada seluruh *Core Engine & Direct2D GPU Renderer*, dipadukan dengan **C# (.NET) Unpackaged WinUI 3** tipis sebagai *Fluent Shell* melalui jembatan **Zero-Copy C-ABI FFI**.

| Lapisan Sistem | Teknologi Utama | Versi / Target | Peran Spesifik |
| :--- | :--- | :--- | :--- |
| **Core Scanner & Persistence** | **Rust** (Stable, Edition 2024) | `1.85+` (`msvc` ABI) | Mesin `$MFT`, `NtQueryDirectoryFileEx`, `IoRing`, *Memory-Mapped `.vsp` Arena*, `$UsnJrnl`, & *RCU Exclusion Trie*. |
| **GPU Visualization Renderer** | **Direct2D 1.3 + DirectWrite + DXGI** (ditulis di **Rust**) | Win11 SDK `10.0.26100+` | Merender *Squarified Cushion Treemap* $120\text{ FPS}$ langsung dari `NodeArena` Rust ke `IDXGISwapChain1` tanpa menyalin data ke C#. |
| **Native GUI Shell** | **WinUI 3 (Windows App SDK)** + **C#** | WinAppSDK `1.6+` / `.NET 9+` | Jendela Fluent Design (*Mica Alt*), *CommandBar*, *Flyout*, dialog konfirmasi, dan `ItemsRepeater` tervirtualisasi. |
| **FFI Bridge & Codegen** | **C-ABI (`extern "C"`) + `csbindgen`** | `csbindgen 1.9+` | Menghasilkan *binding* C# `LibraryImport` (P/Invoke *zero-marshaling* berbasis `Span<T>`) secara otomatis saat kompilasi Rust. |
| **Win11 Context Menu** | **Native Rust COM DLL (`IExplorerCommand`)** | Win11 Shell API | Ekstensi klik kanan utama File Explorer Windows 11 tanpa membebani `explorer.exe` dengan *runtime* .NET. |
| **Packaging & Installer** | **Unpackaged Exe + Sparse MSIX + Inno Setup / WiX v5** | `x64` & `ARM64` | Aplikasi utama berjalan *unpackaged* (bebas hambatan `SeBackupPrivilege`), sedangkan Sparse MSIX mendaftarkan identitas menu konteks Win11. |

---

## 2. Architectural Decision Records (ADR)

Bagian ini menjelaskan **mengapa** kombinasi teknologi di atas dipilih dibandingkan alternatif lain, sehingga agen pengembang tidak mengganti komponen inti dengan pendekatan suboptimal.

### ADR-01: Mengapa Rust untuk Core Engine & Direct2D Renderer (Bukan C++ Murni atau C# Murni)?
* **Keunggulan bagi AI Developer Agent:** Pada kode konkurensi tinggi (*lock-free work-stealing* dan *memory-mapped pointer arithmetic*), *compiler* Rust menangkap *data race*, *use-after-free*, dan ketidakselarasan memori pada saat kompilasi (`cargo check`), sedangkan C++ membiarkan *undefined behavior* lolos hingga memicu *crash* acak saat *runtime*.
* **Bebas Pause Garbage Collector (Zero-GC):** Mengelola $10^7$ *node* file di *managed heap* C# akan menimbulkan pembengkakan objek (*object header overhead* $16\text{--}24\text{ byte}$ per objek) dan jeda *GC Stop-the-World*. Di Rust, seluruh pohon disimpan dalam blok memori datar kontigu (`#[repr(C, align(64))]`) berukuran tepat $64\text{ byte}$ per *node*.

### ADR-02: Mengapa WinUI 3 + Direct2D `SwapChainPanel` (Bukan Tauri/WebView2/Electron atau Pure-Rust Immediate GUI)?
* **Mengapa Bukan Tauri / WebView2 / Electron:** Proses `msedgewebview2.exe` sendiri mengonsumsi $\approx 130\text{--}220\text{ MB}$ RAM dasar sebelum satu pun file dipindai (melanggar KPI $\le 140\text{ MB}$) dan memerlukan serialisasi IPC untuk mengirim struktur pohon raksasa ke DOM/Canvas JavaScript.
* **Mengapa Bukan Pure-Rust GUI (`egui` / `iced`):** Ekosistem GUI murni Rust belum memiliki dukungan *native* sempurna untuk aksesibilitas Windows 11 (UI Automation/Narrator), material *Mica Alt* terintegrasi, animasi kontrol *Fluent Design*, dan penanganan *High-DPI multi-monitor* sekelas WinUI 3, serta API *crate* GUI Rust sering berubah drastis sehingga rawan memicu halusinasi API pada agen pengembang.
* **Solusi Terbaik (Thin WinUI 3 + Rust Direct2D):** C# WinUI 3 **tidak pernah** menyimpan pohon file di memori C#. C# hanya meminta potongan (*slice*) $\approx 50$ baris yang sedang tampak di layar monitor (`VisibleViewportRows`) dari Rust setiap frame, sementara kanvas *Treemap* menggunakan `SwapChainPanel` WinUI 3 yang *backbuffer* DXGI-nya digambar langsung oleh Rust menggunakan Direct2D! Hasilnya: **tampilan $100\%$ asli Windows 11, memori C# tetap $< 35\text{ MB}$, dan *rendering* GPU $120\text{ FPS}$ tanpa *copying***.

### ADR-03: Mengapa Mode Eksekusi *Unpackaged* + *Sparse MSIX* (Bukan Full MSIX AppContainer)?
* Aplikasi MSIX standar berjalan di dalam kontainer tervirtualisasi (*Registry & Filesystem Redirection* pada `AppData` dan `System32`) yang sering mengganggu pembacaan ukuran asli folder sistem serta menghambat relaunch elevasi UAC (`ShellExecuteExW` dengan kata kerja `runas`).
* Oleh karena itu, `velospace.exe` dikonfigurasi dengan `<WindowsPackageType>None</WindowsPackageType>` (*Unpackaged*), dilengkapi sebuah **Sparse MSIX Package** ringan hanya untuk memberikan *Package Identity* agar komponen COM `IExplorerCommand` muncul pada menu konteks utama Windows 11.

### ADR-04: Penggunaan Presisi Windows 11 `IoRing` vs `NtQueryDirectoryFileEx`
* **Catatan Kritis Kernel Windows 11 untuk Agen Pengembang:** API Windows 11 `IoRing` (`ioringapi.h`) mendukung opcode `IORING_OP_READ`, `IORING_OP_WRITE`, `IORING_OP_FLUSH`, `IORING_OP_READ_SCATTER`, serta registrasi *buffer*/file (`IORING_OP_REGISTER_BUFFERS`, `IORING_OP_REGISTER_FILES`), namun **belum memiliki opcode kernel untuk enumerasi direktori (`NtQueryDirectoryFileEx`)**.
* Oleh sebab itu, pemanfaatan fitur Windows 11 dibagi secara presisi sesuai kapabilitas kernel asli:
  1. **`IoRing` (`IORING_OP_READ` + Pre-registered Page-Aligned Buffers):** Digunakan pada **Engine A** untuk menyedot puluhan *extent* fragmen `$MFT` secara *batched asynchronous zero-copy* dalam sekali *ring submission*, serta membaca blok metadata/stream besar secara paralel.
  2. **`NtQueryDirectoryFileEx` (`FileIdExtdDirectoryInfo`) + Win32 ThreadPool IOCP & Work-Stealing Deque:** Digunakan pada **Engine B** (ReFS/*Dev Drive*, ExFAT, SMB, sub-folder) dengan *buffer* $64\text{ KB}$ selaras halaman memori, memangkas jumlah *syscall* hingga $> 15\times$ dibanding `FindFirstFileExW`.

---

## 3. Daftar Pustaka & Dependensi Standar

### 3.1. Rust Workspace Dependencies (`Cargo.toml`)
Agen pengembang **wajib** membatasi dependensi hanya pada *crate* berkinerja tinggi berikut (hindari *async runtime* berat seperti `tokio` di jalur panas pemindaian disk; gunakan *native OS threads* + `IoRing`/IOCP):

* **`windows` & `windows-sys` (`v0.59+`):** Binding resmi Microsoft untuk Win32, NTAPI (`Wdk_Storage_FileSystem`), `Storage_FileSystem`, `Storage_CloudFilters`, `System_IO` (`IoRing`), `Security`, `Graphics_Direct2D`, `Graphics_DirectWrite`, `Graphics_Dxgi`, dan `UI_Shell`.
* **`bytemuck` (`v1.21+`, fitur `derive`):** Menjamin validasi waktu kompilasi (`Pod`, `Zeroable`) agar `FileNode` dan `VspHeader` aman dipetakan langsung ke file `.vsp` tanpa serialisasi.
* **`memmap2` (`v0.9+`) atau Raw Win32 `CreateFileMappingW` / `MapViewOfFile`:** Untuk arena memori dinamis yang dapat diperbesar (*resizable sparse/chunked memory-mapped views*). Direkomendasikan membungkus `CreateFileMappingW` langsung di modul `mmap_arena.rs` agar mendukung pemetaan bertahap (*chunked view mapping* per $64\text{ MB}$) tanpa memindahkan alamat memori yang sedang dibaca UI!
* **`crossbeam-deque` (`v0.8+`) & `crossbeam-utils` (`v0.8+`):** Implementasi *work-stealing deque* bebas kunci (*lock-free*) untuk **Engine B** dan `CachePadded<T>` guna mencegah *false sharing* antar inti CPU.
* **`arc-swap` (`v1.7+`):** Primitif pembacaan bebas kunci berbasis *Read-Copy-Update* (RCU) untuk struktur *Prefix Radix Trie* pada fitur **On-the-Fly Folder Exclusion**.
* **`xxhash-rust` (`v0.8+`, fitur `xxh3`):** Algoritma *hashing* kecepatan RAM ($> 30\text{ GB/s}$) dengan akselerasi SIMD AVX2/NEON untuk memverifikasi integritas *header* file sesi `.vsp`.
* **`parking_lot` (`v0.12+`):** Sinkronisasi ringan hanya untuk koordinasi *lifecycle* sesi (bukan di jalur panas I/O).
* **`csbindgen` (`v1.9+`, sebagai `[build-dependencies]`):** Otomatisasi pembuatan file `NativeMethods.g.cs` untuk proyek WinUI 3.

### 3.2. C# WinUI 3 Dependencies (`VeloSpace.App.csproj`)
* **Target Framework:** `net9.0-windows10.0.26100.0` (atau SDK Win11 terbaru yang terpasang, minimal `10.0.22621.0`), `AllowUnsafeBlocks=true`, `Platforms=x64;ARM64`.
* **`Microsoft.WindowsAppSDK` (`1.6+`):** Komponen inti WinUI 3, `MicaBackdrop`, `ItemsRepeater`, dan `SwapChainPanel`.
* **`CommunityToolkit.Mvvm` (`8.4+`):** *Source-generated* `ObservableObject` dan `RelayCommand` tanpa *reflection*.

---

## 4. Arsitektur Threading, Penjadwalan Hybrid CPU & Memori

```
+===================================================================================+
|                              PROSES: velospace.exe                                |
|                                                                                   |
|  [ RUANG C# / .NET WINUI 3 (~30 MB Managed Heap) ]                                |
|   * UI Main Thread: Fluent Window, CommandBar, Virtualized ItemsRepeater (~60 row)|
|   * SwapChainPanel: Hanya memegang handle COM IDXGISwapChain1 milik Rust          |
|          |                                                    ^                   |
|          | P/Invoke C-ABI (0-copy Span<UiRowDto>)             | DXGI Flip Present |
|  ========v====================================================|===================|
|  [ RUANG NATIVE RUST (velospace_core.dll) ]                   |                   |
|                                                               |                   |
|   +-----------------------------------------------------------+---------------+   |
|   | Direct2D / DirectWrite Render Thread (P-Core, High QoS, 120 FPS VSync)    |   |
|   +-----------------------------------------------------------^---------------+   |
|                                                               | Baca Lock-Free    |
|   +-----------------------------------------------------------+---------------+   |
|   |               CHUNKED MEMORY-MAPPED ARENA (session_<vol>.vsp)             |   |
|   |  [Header A/B 8KB] [Chunk 0..K: FileNode 64B] [StringArena] [PendingQueue] |   |
|   +-----------------------------------------------------------^---------------+   |
|                                                               | Tulis Atomik      |
|   +-----------------------------------+  +--------------------+---------------+   |
|   | Scanner Worker Pool (P-Cores)     |  | Background Maintenance (E-Cores)   |   |
|   | - Engine A: IoRing $MFT Parsers   |  | - EcoQoS Periodic 5s Flush & XXH3  |   |
|   | - Engine B: Work-Stealing Workers |  | - USN Journal Watcher              |   |
|   +-----------------------------------+  +------------------------------------+   |
+===================================================================================+
```

### 4.1. Mengapa Harus *Chunked Memory-Mapped Arena* (Penting!)
Apabila sebuah *array* tunggal di-*remap* ke ukuran lebih besar saat pemindaian berjalan, alamat dasar memori (`base pointer`) dapat berpindah sehingga membahayakan *thread* UI atau Direct2D yang sedang membaca *node* lama secara paralel.
* **Solusi Arsitektural:** Arena `.vsp` dibagi menjadi **segmen berukuran tetap (`CHUNK_SIZE = 1_048_576` node $= 64\text{ MB}$ per *chunk*)**.
* Setiap `NodeIndex` ($32\text{-bit}$, mendukung hingga $4,29\text{ miliar}$ file!) diterjemahkan dalam $O(1)$ melalui operasi bit:
  $$\text{chunk\_id} = \text{node\_idx} \gg 20, \quad \text{slot\_offset} = \text{node\_idx} \ \& \ \text{0xFFFFF}$$
* Saat kapasitas penuh, Rust cukup memetakan *view* baru (`MapViewOfFile`) untuk `chunk_id + 1` tanpa pernah menyentuh atau menggeser alamat memori `chunk_id` sebelumnya! Pembacaan lintas *thread* menjadi $100\%$ aman (*wait-free*) selama pemindaian berlangsung.

### 4.2. Konfigurasi Windows 11 Hybrid Core QoS (P-Core vs E-Core)
Pada CPU modern (Intel Core Hybrid Gen 12+ & Snapdragon X ARM64):
* **Worker Pemindai & Thread Render Direct2D:** Dipasang pada prioritas normal/tinggi tanpa *power throttling* agar dijadwalkan oleh Windows 11 Thread Director ke **P-Cores**.
* **Thread Checkpoint Periodik (5 detik) & Pemantau USN Idle:** Mengaktifkan **EcoQoS** melalui `SetThreadInformation(handle, ThreadPowerThrottling, &state, size)` dengan `ControlMask = THREAD_POWER_THROTTLING_EXECUTION_SPEED` dan `StateMask = THREAD_POWER_THROTTLING_EXECUTION_SPEED`, sehingga Windows 11 mengalihkannya ke **E-Cores** yang hemat daya.

---

## 5. Arsitektur Keamanan, Privilege & Elevasi UAC

1. **Manifest Aplikasi (`app.manifest`):**
   * Secara *default* menggunakan `<requestedExecutionLevel level="asInvoker" uiAccess="false" />` agar aplikasi dapat dibuka seketika tanpa gangguan prompt UAC jika pengguna hanya ingin memindai folder dokumen pribadi atau melihat sesi lama.
   * Menyertakan `<longPathAware>true</longPathAware>` dan `<dpiAwareness>PerMonitorV2</dpiAwareness>`.
2. **Akuisisi Hak Akses Folder Sistem:**
   * Saat dijalankan sebagai Administrator, fungsi inisialisasi Rust `vs_security_enable_privileges()` langsung memanggil `OpenProcessToken` dan `AdjustTokenPrivileges` untuk mengaktifkan:
     * `SeBackupPrivilege` (`SE_BACKUP_NAME`) — melewati pemeriksaan ACL baca pada `System Volume Information`, `WindowsApps`, `CSC`, dll.
     * `SeSecurityPrivilege` (`SE_SECURITY_NAME`) — membaca metadata keamanan/SACL bila diperlukan.
     * `SeManageVolumePrivilege` (`SE_MANAGE_VOLUME_NAME`) — mempercepat operasi kueri level volume tertentu.
3. **Alur *One-Click Smart UAC Elevation*:**
   * Jika aplikasi berjalan non-admin (`IsUserAnAdmin() == false`) dan pengguna memilih volume sistem (`C:\`) atau menekan **Elevate & Map System Folders**, aplikasi menyimpan argumen target/sesi saat ini ke baris perintah (`--elevated-resume <session_path>`) lalu memanggil `ShellExecuteExW` dengan `lpVerb = L"runas"`, dan menutup instans non-admin secara mulus setelah instans baru aktif.