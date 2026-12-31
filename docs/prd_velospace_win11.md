# Product Requirements Document (PRD)
**Nama Produk:** VeloSpace (Kode Proyek: `Project Chronos-Disk`)  
**Platform Target:** Windows 11 (22H2, 23H2, 24H2+, arsitektur x64 & ARM64)  
**Versi Dokumen:** 1.0  
**Status:** Draft Final untuk Engineering & Architecture Review  

---

## 1. Ringkasan Eksekutif (Executive Summary)

**VeloSpace** adalah aplikasi desktop *native* Windows 11 generasi terbaru untuk memetakan, menganalisis, dan memvisualisasikan penggunaan ruang media penyimpanan (*disk space usage*) secara akurat dan instan. 

Aplikasi pemetaan ruang penyimpanan tradisional sering kali menghadapi empat kendala utama:
1. Gagal membaca ukuran asli pada folder sistem Windows yang terproteksi (sehingga terdapat selisih kapasitas "gaib" antara total kapasitas terpakai dengan hasil pemindaian).
2. Kehilangan seluruh progres pemindaian apabila aplikasi ditutup sebelum selesai pada media berkapasitas masif (HDD multi-terabyte, NAS/SMB, atau *storage pool*).
3. Tidak dapat mengecualikan (*exclude*) direktori secara dinamis saat pemindaian sedang berjalan (*on-the-fly*), memaksa pengguna mengulang konfigurasi dari awal.
4. Belum memanfaatkan API kernel modern Windows 11 (seperti `IoRing`, optimasi *Dev Drive* ReFS, *Memory-Mapped Zero-Copy Arena*, dan *Hybrid Core Scheduling*).

VeloSpace dirancang untuk menjawab keempat masalah tersebut melalui arsitektur **Hybrid Dual-Engine Scanner** dan **Zero-Copy Memory-Mapped Checkpointing**.

---

## 2. Tujuan Produk & Metrik Keberhasilan (KPIs)

| Kategori | Indikator Kinerja Utama (KPI) | Target Metrik |
| :--- | :--- | :--- |
| **Kecepatan (NTFS SSD)** | Waktu pemindaian penuh via *Raw MFT Engine* | $\le 2,5\text{ detik}$ per $1.000.000$ file pada NVMe SSD |
| **Kecepatan (ReFS / Non-NTFS)** | *Throughput* direktori via *Win11 IoRing Engine* | $\ge 150.000\text{ file/detik}$ pada NVMe (*Dev Drive* / ExFAT) |
| **Akurasi Kapasitas** | Rasio kecocokan total terpakai vs *Volume Properties* (termasuk *System Folders*) | $\ge 99,8\%$ dari total *Allocated Clusters* |
| **Responsivitas Pause & Close** | Latensi penyimpanan *state* ke disk saat tombol *Pause* atau *Close* ditekan | $< 150\text{ ms}$ (*Zero-Copy Flush*) |
| **Kecepatan Resume** | Waktu pemulihan *state* dari *cold start* hingga pemindaian berlanjut | $< 400\text{ ms}$ |
| **Latensi On-the-Fly Exclude** | Waktu pemangkasan *queue* I/O dan rekalkulasi tampilan pohon | $< 50\text{ ms}$ setelah aksi pengguna |
| **Efisiensi Memori** | Jejak penggunaan RAM (*Memory Footprint*) per $1.000.000$ entri file | $\le 140\text{ MB}$ RAM aktif |

---

## 3. Persona Pengguna & Skenario Penggunaan

1. **System Administrator & Power User:** Membutuhkan visibilitas menyeluruh ke dalam `C:\System Volume Information`, `C:\Windows\WinSxS`, `C:\Windows\Installer`, dan `C:\Program Files\WindowsApps` untuk mengaudit pembengkakan *Shadow Copies* atau *system cache*.
2. **Software Developer (Pengguna Win11 Dev Drive):** Memiliki ratusan ribu file kecil di dalam `node_modules`, `.git`, `target`, atau kontainer WSL2/Docker pada partisi NTFS maupun ReFS (*Dev Drive*), serta ingin mengecualikan folder *build cache* secara *on-the-fly* saat memindai.
3. **Kreator Konten & Pengelola Storage Masif:** Memindai media eksternal, RAID, atau penyimpanan jaringan ($10\text{ TB}$ - $100\text{ TB}$) yang memakan waktu lama, sehingga membutuhkan kemampuan menjeda (*pause*), mematikan aplikasi/PC, dan melanjutkan pemindaian (*resume*) di lain waktu tanpa mengulang dari $0\%$.

---

## 4. Kebutuhan Fungsional (Functional Requirements)

### FR-01: Pemetaan Media Penyimpanan & Akurasi Ukuran File
* **FR-01.1:** Mendukung pemindaian drive internal/eksternal (NVMe, SATA SSD, HDD, USB Drive), *Windows 11 Dev Drive* (ReFS), *Storage Spaces*, serta *Mounted Network Drives* (SMB/CIFS) dan *WSL2 Virtual Disks* (`ext4.vhdx` sebagai file maupun via jalur `\\wsl.localhost\`).
* **FR-01.2:** Menampilkan dan membedakan tiga metrik ukuran secara berdampingan:
  1. **Logical Size:** Ukuran data nominal file.
  2. **Allocated Size (Size on Disk):** Ukuran aktual berdasarkan alokasi *cluster* (memperhitungkan kompresi NTFS/CompactOS LZX dan *sparse files*).
  3. **Cloud/Local Hydration Status:** Memanfaatkan Windows *Cloud Files API* (`cfapi.h`) untuk tidak menghitung file *OneDrive/Dropbox Files On-Demand* yang berstatus *online-only* (`FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`) sebagai pemakaian disk lokal.
* **FR-01.3:** Mendeteksi *Hard Links* (melalui *File ID* $128\text{-bit}$ / *MFT Reference Number*) agar ukuran fisik file yang memiliki banyak tautan tidak dihitung ganda, serta mendeteksi *NTFS Alternate Data Streams* (ADS).

### FR-02: Pemetaan System Folders & Direktori Terproteksi
* **FR-02.1:** Mampu menembus dan memetakan seluruh folder sistem Windows 11 tanpa error `Access Denied`, meliputi namun tidak terbatas pada:
  * `C:\System Volume Information` (titik pemulihan sistem / VSS *Shadow Copies*)
  * `C:\Program Files\WindowsApps`
  * `C:\Windows\CSC` (*Client-Side Caching*), `C:\Windows\Temp`, `C:\Windows\ServiceProfiles`
  * `C:\$Recycle.Bin` (seluruh SID pengguna), `C:\Config.Msi`, dan file sistem *root* (`pagefile.sys`, `hiberfil.sys`, `swapfile.sys`, `$MFT`, `$UsnJrnl`).
* **FR-02.2:** Mengakuisisi hak akses `SeBackupPrivilege`, `SeRestorePrivilege`, dan `SeSecurityPrivilege` secara otomatis saat aplikasi berjalan dalam mode Administrator, serta membuka *handle* direktori menggunakan bendera `FILE_FLAG_BACKUP_SEMANTICS`.
* **FR-02.3:** Menangani *Reparse Points*, *Directory Junctions* (misalnya `C:\Documents and Settings` atau `AppData\Local\Application Data`), dan *Symbolic Links* secara cerdas dengan hanya mencatat ukuran *link metadata* tanpa menelusuri targetnya secara rekursif (mencegah *infinite loop* dan penghitungan ganda).
* **FR-02.4:** Menyediakan mode *Smart UAC Elevation*: Jika dijalankan tanpa hak Administrator, aplikasi menampilkan indikator peringatan jelas pada baris "Unscanned System Space" dengan tombol **Elevate & Map System Folders** satu klik tanpa kehilangan konfigurasi saat ini.

### FR-03: Pause & Persistent Resume (Lintas Sesi Close-Run)
* **FR-03.1 (In-Session Pause/Resume):** Pengguna dapat menekan tombol **Pause** kapan saja. Seluruh *worker thread* menyelesaikan operasi I/O mikro saat ini dalam $< 100\text{ ms}$ dan menghentikan konsumsi CPU serta I/O disk hingga $0\%$.
* **FR-03.2 (Persistent State Across App Restart):** Apabila pengguna menutup aplikasi (atau terjadi *shutdown*/restart Windows) saat pemindaian berstatus **Paused** atau **Scanning**, aplikasi menyimpan *checkpoint* pemindaian secara utuh ke media penyimpanan lokal (`%LOCALAPPDATA%\VeloSpace\Sessions\`).
* **FR-03.3 (Session Recovery & Resume):** Saat aplikasi dijalankan kembali:
  * Aplikasi mendeteksi sesi yang belum selesai dan menampilkan *banner* / daftar sesi tersimpan (lengkap dengan nama volume, persentase progres, waktu terakhir dipindai, dan jumlah file terpetakan).
  * Pengguna dapat memilih **Resume Scan**, **View Partial Results**, atau **Discard & Rescan**.
* **FR-03.4 (Delta Reconciliation via USN Journal):** Pada volume NTFS/ReFS, ketika sesi dilanjutkan (*resumed*) setelah aplikasi sempat ditutup, sistem membaca **USN Change Journal** (`$UsnJrnl`) dari `LastRecordedUsn` hingga saat ini untuk memperbarui bagian direktori yang sudah dipindai sebelumnya namun mengalami penambahan/penghapusan file selama aplikasi ditutup.
* **FR-03.5 (Validasi Integritas Volume):** Sebelum melanjutkan sesi, sistem memverifikasi `VolumeSerialNumber` dan ketersediaan *path*. Jika drive eksternal belum terpasang, aplikasi meminta pengguna menghubungkan drive terkait.

### FR-04: Exclude Folder (Pre-Scan & On-the-Fly)
* **FR-04.1 (Pre-Scan Exclusion Rules):** Pengguna dapat mengatur daftar pengecualian berbasis *absolute path* (misal: `D:\Backups`), *relative folder name* (misal: `node_modules`, `.git`), maupun *wildcard/glob* sebelum pemindaian dimulai.
* **FR-04.2 (On-the-Fly Exclusion Saat Scanning):** Saat pemindaian sedang aktif berjalan maupun saat *Paused*, pengguna dapat:
  * Klik kanan pada folder mana pun yang sudah muncul di *TreeView* atau *Treemap* lalu memilih **Exclude Folder Now**.
  * Menambahkan aturan path/nama folder baru melalui panel *Quick Exclude* tanpa menghentikan pemindaian.
* **FR-04.3 (Efek Instan On-the-Fly Exclusion):**
  1. **I/O Queue Pruning:** Semua sub-direktori dari folder yang dikecualikan yang masih mengantre di *work queue* langsung dibuang sehingga disk tidak membuang waktu memindai isinya.
  2. **Dynamic Tree Subtraction:** Kapasitas byte dan jumlah file dari folder yang dikecualikan (yang telanjur terpindai sebagian/seluruhnya) langsung dikurangi dari agregasi ukuran *parent folder* secara *real-time* di antarmuka pengguna.
  3. **Exclusion Ledger:** Menampilkan total ukuran yang sengaja dikecualikan pada bar status khusus ("Excluded Space") agar pengguna tetap mengetahui selisih terhadap kapasitas total partisi.
* **FR-04.4 (Persistensi Aturan Exclude):** Setiap aturan *on-the-fly exclusion* ikut tersimpan ke dalam *session state* (sehingga tetap berlaku setelah aplikasi di-*close* dan di-*resume*), dengan opsi menyimpannya menjadi profil global permanen.

### FR-05: Visualisasi & Integrasi Ekosistem Windows 11
* **FR-05.1:** Menampilkan hasil pemetaan secara *live-streaming* selama pemindaian berlangsung dalam tiga tampilan tersinkronisasi:
  1. **Hierarchical TreeGrid:** Tabel pohon berkinerja tinggi (*virtualized scrolling*) dengan bar persentase, ukuran, jumlah file/folder, dan tanggal modifikasi terakhir.
  2. **Hardware-Accelerated Treemap / Sunburst:** Peta visual interaktif berbasis Direct2D ($60\text{--}120\text{ FPS}$) dengan pewarnaan berdasarkan tipe ekstensi atau usia file.
  3. **Extension & File-Type Breakdown:** Panel statistik pengelompokan ekstensi (`.vhdx`, `.mp4`, `.sys`, `.dll`, dll.).
* **FR-05.2:** Integrasi *native* ke menu konteks klik kanan utama File Explorer Windows 11 melalui antarmuka COM `IExplorerCommand` ("Scan with VeloSpace") tanpa perlu menekan *Show more options*.

---

## 5. Arsitektur Teknis & Optimasi Algoritma Windows 11

Untuk mencapai kecepatan maksimal sekaligus mendukung *pause/resume* lintas sesi dan *on-the-fly exclusion*, VeloSpace mengimplementasikan arsitektur sistem bertingkat menggunakan bahasa sistem *zero-GC* (**Rust** atau **Modern C++23**) yang dikompilasi secara *native* untuk `x86_64` dan `ARM64`.

```
+-----------------------------------------------------------------------------------+
|                        PRESENTATION LAYER (WinUI 3 + Direct2D)                    |
|  [Virtualized TreeGrid]   [Direct2D GPU Treemap]   [Live Exclusion & Session UI]  |
+-----------------------------------------+-----------------------------------------+
                                          | (Shared Memory View / Lock-Free Ring)
+-----------------------------------------v-----------------------------------------+
|                           CORE ORCHESTRATION ENGINE                               |
|  +-----------------------+  +-------------------------+  +---------------------+  |
|  | RCU Exclusion Engine  |  | Session & State Manager |  | USN Delta Sync      |  |
|  | (Lock-Free Radix Trie)|  | (Pause / Resume / CRC)  |  | ($UsnJrnl Reader)   |  |
|  +-----------------------+  +-------------------------+  +---------------------+  |
+-------------------+---------------------------------------------+-----------------+
                    |                                             |
+-------------------v--------------------+   +--------------------v-----------------+
|   ENGINE A: RAW NTFS MFT STREAMER      |   |  ENGINE B: WIN11 IoRing TRAVERSER    |
| - Direct Volume Handle (\\.\X:)        |   | - Win11 IoRing API + NtQueryDirEx    |
| - Sequential 4MB Async Unbuffered Read |   | - Lock-Free Work-Stealing Deque      |
| - VSS / System Metadata Parser         |   | - ReFS (Dev Drive), ExFAT, SMB, USB  |
| - Hybrid P-Core / E-Core Parsing       |   | - SeBackupPrivilege + BackupSemantics|
+----------------------------------------+   +--------------------------------------+
                                          |
+-----------------------------------------v-----------------------------------------+
|                  ZERO-COPY PERSISTENCE LAYER (Memory-Mapped Arena)                |
|  File: session_<vol_id>.vsp  -->  CreateFileMappingW / MapViewOfFile              |
|  [Header & Cursor Checkpoint] [Contiguous Flat NodeArena] [Pending Work Queue]    |
+-----------------------------------------------------------------------------------+
```

### 5.1. Hybrid Dual-Engine Scanning Algorithm

Sistem memilih mesin pemindai secara otomatis berdasarkan tipe *filesystem* (`GetVolumeInformationByHandleW`) dan cakupan target:

#### A. Engine A: Direct NTFS `$MFT` Streamer (Untuk Volume Penuh NTFS Lokal)
Alih-alih memanggil `FindFirstFile` / `FindNextFile` secara rekursif yang memicu ratusan ribu *directory seek* acak, Engine A membaca tabel **Master File Table (`$MFT`)** secara langsung:
1. Membuka *volume handle* mentah (`\\.\C:`) dengan akses baca serta mengekstrak peta lokasi fisik `$MFT` melalui `FSCTL_GET_RETRIEVAL_POINTERS`.
2. Membaca blok rekaman MFT ($1.024\text{ byte}$ per rekaman) secara berurutan (*sequential streaming*) dalam *buffer* $4\text{ MB}$ asinkron (*Overlapped Unbuffered I/O*) untuk memaksimalkan *bandwidth* penuh PCIe Gen4/Gen5 NVMe maupun menghindari pergerakan *head* acak pada HDD.
3. Mengurai atribut `$STANDARD_INFORMATION`, `$FILE_NAME`, dan `$DATA` (termasuk *non-resident cluster runs* untuk ukuran *allocated* yang presisi) secara paralel di beberapa *worker thread*.
4. Menyusun struktur pohon direktori di memori hanya dengan menghubungkan indeks `FileReferenceNumber` (FRN) anak ke `ParentDirectory` FRN dalam kompleksitas waktu $O(N)$ di mana $N$ adalah total rekaman MFT.
5. **Suplemen VSS (`System Volume Information`):** Karena file *shadow copy* tertentu dikelola pada level blok volume, Engine A memanggil API `IVssBackupComponents` / `vssapi` ringan atau kueri `FSCTL_GET_NTFS_VOLUME_DATA` untuk mencocokkan alokasi *Diff Area* VSS secara eksak.

#### B. Engine B: Windows 11 `IoRing` + `NtQueryDirectoryFileEx` (Untuk ReFS/Dev Drive, Sub-folder Spesifik, ExFAT, & Network Drive)
Ketika memindai *Dev Drive* (ReFS pada Windows 11), media eksternal non-NTFS, *network share*, atau sub-direktori tunggal:
1. Memanfaatkan **Windows 11 I/O Rings (`ioringapi.h`)** dan pemanggilan sistem level rendah `NtQueryDirectoryFileEx` (menggunakan kelas informasi `FileIdExtdDirectoryInfo`) dengan *buffer* selaras halaman memori ($64\text{ KB}$ per operasi). Pendekatan ini memangkas *overhead* transisi *user-to-kernel mode* secara drastis dibandingkan Win32 API standar.
2. Menggunakan algoritma **Multi-Threaded Work-Stealing Deque** (antrean ganda bebas kunci per *thread*). Setiap *worker* mengambil direktori, memindai seluruh entri anak dalam satu sapuan *buffer*, lalu mendorong sub-direktori baru ke antrean lokalnya untuk "dicuri" oleh *worker thread* lain yang menganggur.

#### C. Optimasi Penjadwalan Hybrid CPU Windows 11 (Intel Thread Director / ARM big.LITTLE)
* Thread pengurai MFT utama, pengelola `IoRing`, dan *renderer* UI Direct2D ditandai dengan *High QoS* agar dijadwalkan oleh kernel Windows 11 pada **Performance Cores (P-Cores)**.
* Thread pemeliharaan latar belakang (kompresi log sesi, penghitungan *checksum* integritas file sesi, pemantauan *USN Journal* saat aplikasi diminimalkan) diberi atribut `THREAD_POWER_THROTTLING_CURRENT_VERSION` (**EcoQoS**) agar dieksekusi secara hemat daya di **Efficiency Cores (E-Cores)**.

---

### 5.2. Desain Arsitektur Pause & Persistent Resume (Zero-Copy Arena)

Tantangan terbesar fitur *resume setelah close-run* pada pemindai jutaan file adalah waktu serialisasi: menulis ulang pohon objek berjumlah $2.000.000$ *node* ke format JSON atau SQLite konvensional saat aplikasi ditutup dapat memakan waktu $5\text{--}15\text{ detik}$ dan berisiko rusak (*corrupt*).

VeloSpace menyelesaikannya menggunakan **Memory-Mapped Contiguous Flat Arena (`CreateFileMappingW` + `MapViewOfFile`)**:

1. **Struktur Data Tanpa Pointer Absolut:** Seluruh pohon file disimpan dalam *array* kontigu berukuran tetap (`struct FileNode` berukuran kompak $64\text{ byte}$ yang selaras dengan *CPU Cache Line*), menggunakan indeks integer $32\text{-bit}$ (`NodeIndex`), bukan *memory pointer* mentah ($64\text{-bit}$). Dengan demikian, struktur data di RAM **identik byte-demi-byte** dengan representasi file `.vsp` di disk!
2. **Alur Kerja Saat Pause / Close App:**
   * Sinyal `AtomicBool::PAUSE_REQUESTED` dikirim ke semua *worker*.
   * Pada **Engine A (MFT)**: *Worker* menyelesaikan *chunk* $4\text{ MB}$ yang sedang dibaca, lalu mencatat indeks `LastCommittedMftRecord` dan `CurrentVolumeUsn` ke blok *Header* file `.vsp`.
   * Pada **Engine B (Traversal)**: *Worker* menghentikan pengambilan direktori baru; sisa antrean direktori yang belum dipindai (`PendingDirectoryNodeIds`) sudah berada di segmen `QueueRegion` di dalam *Memory-Mapped File* yang sama.
   * Sistem memanggil `FlushViewOfFile` dan menandai bendera status header menjadi `STATE_CLEAN_HIBERNATED` beserta nilai checksum `XXH3-64`. Waktu eksekusi total: **$< 150\text{ ms}$**.
3. **Alur Kerja Saat Re-open & Resume:**
   * Aplikasi memetakan kembali file `.vsp` ke ruang alamat virtual (`MapViewOfFile`). Seluruh jutaan *node* langsung tersedia secara instan tanpa proses *parsing* atau deserialisasi ($O(1)$ *load time*).
   * Jika volume mendukung *USN Journal*, modul **USN Delta Sync** membaca perubahan file sejak `CurrentVolumeUsn` terakhir dan menambal (`patch`) *node* yang berubah dalam hitungan milidetik.
   * **Engine A** melompat langsung ke offset `LastCommittedMftRecord + 1`, sedangkan **Engine B** langsung mengisi ulang *work-stealing deque* dari `QueueRegion` dan melanjutkan pemindaian.

```
[Siklus Hidup Sesi Pemindaian]

  (Mulai Baru) ---> [SCANNING] ---(Klik Pause)---> [PAUSED_IN_MEMORY]
                        |                                  |
                 (Tutup Aplikasi)                   (Tutup Aplikasi)
                        v                                  v
              [FLUSH & CHECKPOINT] <-----------------------+
                        |
                        v
             [HIBERNATED_ON_DISK (.vsp)]
                        |
             (Buka Aplikasi & Klik Resume)
                        v
            [MMAP RESTORE + USN DELTA SYNC] ---> [SCANNING] ---> [COMPLETED]
```

---

### 5.3. Algoritma On-the-Fly Folder Exclusion

Agar pengecualian folder dapat diatur saat pemindaian berlangsung kencang tanpa menyebabkan *thread contention* (*lock bottleneck*):

1. **Lock-Free RCU Prefix Trie:** Aturan pengecualian disimpan dalam struktur data **Radix Trie** (untuk pencocokan prefiks path dan `NodeIndex`) serta tabel hash (untuk nama folder global seperti `node_modules`). Pembacaan oleh *worker thread* dilakukan tanpa *mutex* menggunakan pola **Read-Copy-Update (RCU)** melalui *atomic pointer swap* dalam waktu $O(L)$ dengan $L$ adalah kedalaman segmen path.
2. **Eksekusi Saat Pengguna Mengecualikan Folder `X` Secara On-the-Fly:**
   * **Langkah 1 (Atomic Rule Publish):** `NodeIndex` dan prefiks path folder `X` disisipkan ke salinan baru Radix Trie, lalu dipublikasikan secara atomik.
   * **Langkah 2 (Lazy & Active Queue Pruning):** Pada Engine B, setiap *worker* yang mengambil tugas sub-direktori dari antrean memeriksa apakah leluhurnya memiliki bit `FLAG_EXCLUDED`. Jika ya, tugas langsung diabaikan tanpa operasi I/O disk ($0$ *syscall*). Pada Engine A, rekaman MFT yang memiliki leluhur `FLAG_EXCLUDED` dilewati dari proses agregasi mendalam.
   * **Langkah 3 (Subtree Masking & Upward Delta Propagation):** Untuk file di bawah folder `X` yang sudah telanjur terpindai sebelum pengguna menekan *Exclude*, *thread* orkestrator menandai `Node[X].flags |= FLAG_EXCLUDED` dan mengurangi `Node[X].allocated_size` serta `Node[X].file_count` ke atas sepanjang rantai induk (`parent_idx`) hingga ke *root* dalam kompleksitas $O(D)$ di mana $D$ adalah kedalaman direktori (umumnya $D < 30$, selesai dalam hitungan mikrodetik!).
   * **Keuntungan Tambahan:** Apabila pengguna berubah pikiran dan membatalkan pengecualian (*Un-exclude*), data yang sudah terpindai dapat langsung dipulihkan atau dijadwalkan masuk kembali ke antrean pemindaian parsial Engine B hanya untuk cabang folder `X` tersebut!

---

## 6. Kebutuhan Non-Fungsional (Non-Functional Requirements)

1. **Keamanan & Privasi (Security & Privacy):**
   * Seluruh data pemetaan dan file *checkpoint* `.vsp` disimpan secara lokal dengan ACL ketat (hanya dapat diakses oleh SID pengguna pemilik sesi dan `SYSTEM`), mengingat file sesi memuat metadata struktur nama file dari folder sistem.
   * Aplikasi berjalan $100\%$ *offline* tanpa telemetri nama file atau pengiriman metadata direktori ke internet.
2. **Ketahanan Terhadap Kegagalan (Crash Resilience):**
   * Selain *flush* saat aplikasi ditutup normal, *Session Manager* melakukan *periodic background flush* asinkron setiap $5\text{ detik}$ menggunakan skema *double-buffered header* sehingga jika listrik padam mendadak (*hard power loss*), pengguna tetap dapat melakukan *resume* dari titik $5\text{ detik}$ terakhir.
3. **Kompatibilitas Perangkat Keras Windows 11:**
   * Mendukung penuh layar High-DPI (*Per-Monitor DPI Awareness v2*), *Dynamic Refresh Rate* ($120\text{ Hz+}$) pada Windows 11, serta berjalan secara *native* tanpa emulasi pada perangkat x64 (Intel/AMD) maupun perangkat Copilot+ PC berbasis **ARM64** (Snapdragon X Series).
4. **Dampak Performa Sistem Rendah:**
   * Menyediakan pengatur *I/O Priority Hint* (`IoPriorityNormal` vs `IoPriorityLow`) agar pengguna dapat memindai di latar belakang sambil tetap bekerja berat tanpa mengalami *system stutter*.

---

## 7. Pedoman Desain Antarmuka Pengguna (UI/UX - WinUI 3 Fluent Design)

Antarmuka mengadopsi bahasa desain **Fluent Design System** khas Windows 11 (material latar *Mica Alt*, sudut membulat `8px`/`4px`, tipografi *Segoe UI Variable*, serta tema *Dark/Light* adaptif):

1. **Top Command Bar:**
   * Pemilih Volume/Folder (*Dropdown* dengan indikator kapasitas bebas, tipe FS `NTFS` / `ReFS Dev Drive` / `ExFAT`, dan lencana status `Admin / System Access Ready`).
   * Tombol Kontrol Utama: **Start / Pause / Resume** (tombol berubah dinamis dengan animasi halus), **Stop**, dan **Refresh Delta**.
   * Tombol **Exclusions (`N` active)**: Membuka *flyout panel* aturan pengecualian yang dapat ditambah/dihapus kapan saja secara *live*.
2. **Session Recovery Banner (Muncul Otomatis Saat Startup Jika Ada Sesi Tertunda):**
   * *"Pemindaian tertunda ditemukan untuk Drive D:\ (68,4% selesai - 1,42 Juta file, dijeda 2 jam lalu)."* -> Tombol **[Resume Now]** | **[Inspect Partial Map]** | **[Discard]**.
3. **Split Workspace Utama:**
   * **Panel Kiri/Atas (TreeGrid):** Hirarki folder dengan bar visual proporsional, kolom *Allocated Size*, *Logical Size*, *% of Parent*, *Files*, *Subfolders*, serta lencana khusus `[SYSTEM]` untuk folder sistem terproteksi dan `[CLOUD]` untuk folder OneDrive.
   * **Menu Konteks Klik Kanan pada Item TreeGrid/Treemap:**
     * *Exclude This Folder (On-the-Fly)*
     * *Exclude All Folders Named "`<FolderName>`"*
     * *Open in File Explorer* / *Open in Windows Terminal*
     * *Move to Recycle Bin* / *Permanent Delete* (dilengkapi proteksi ekstra/peringatan keras jika menyentuh folder berlabel `[SYSTEM]`).
   * **Panel Bawah (Interactive Direct2D Treemap):** Klik untuk *zoom-in* ke sub-direktori, *hover* menampilkan *tooltip* instan dalam $< 16\text{ ms}$.
4. **Bottom Status Telemetry Bar:**
   * Menampilkan *Active Engine* (`NTFS Raw MFT` atau `Win11 IoRing`), kecepatan pemindaian *real-time* (`files/sec` & `MB/sec`), ruang terkecualikan (`Excluded: XX.X GB`), serta indikator status simpan sesi (`Session Saved`).

---

## 8. Risiko Teknis & Mitigasi

| Risiko Teknis | Dampak | Strategi Mitigasi |
| :--- | :--- | :--- |
| **Perubahan struktur file besar-besaran saat aplikasi ditutup lama sebelum *Resume*** | Hasil pemetaan tidak lagi sinkron dengan kondisi aktual disk; *USN Journal* mungkin sudah tergulung (*wrapped/overwritten*) jika selang waktu berminggu-minggu. | Saat *Resume*, sistem memeriksa `LowestValidUsn`. Jika `LastRecordedUsn < LowestValidUsn` (jurnal telah terhapus sebagian oleh OS), sistem otomatis memberi tahu pengguna dan menawarkan *Fast Incremental Verification* atau pemindaian ulang yang aman. |
| **Penghapusan tidak sengaja pada System Folder oleh pengguna** | Kerusakan instalasi Windows 11 (*boot failure* atau korupsi komponen OS). | Secara *default*, aksi *Delete* dinonaktifkan (*read-only inspection*) untuk path kritis OS (`C:\Windows`, `System Volume Information`, `$MFT`), kecuali pengguna membuka kunci *Advanced Maintenance Mode* dengan dialog konfirmasi ganda. |
| **Antivirus / EDR memblokir pembacaan mentah volume `\\.\C:` (`$MFT`)** | Pada PC korporat dengan kebijakan EDR ketat, akses *raw volume* mungkin ditolak meskipun sudah berstatus Administrator. | *Graceful Automatic Fallback*: Apabila pembukaan *raw volume handle* untuk `$MFT` ditolak oleh filter keamanan, mesin secara transparan beralih dalam $< 50\text{ ms}$ ke **Engine B (`IoRing` + `NtQueryDirectoryFileEx` + `SeBackupPrivilege`)** yang sepenuhnya legal bagi EDR korporat. |
| **Loop tak terbatas akibat *Symbolic Link* / *Junction* siklik** | Pemindaian tidak pernah berhenti dan ukuran disk membengkak secara semu. | Memeriksa atribut `FILE_ATTRIBUTE_REPARSE_POINT` pada level metadata direktori dan menyimpan himpunan `(VolumeSerialNumber, FileId_128bit)` yang telah dikunjungi sehingga siklus diputus secara deterministik. |

---

## 9. Peta Jalan Pengembangan (Release Roadmap)

* **Fase 1 - Core Engine & Prototype (Minggu 1 - 4):**
  * Implementasi `NodeArena` berbasis *Memory-Mapped File* dan struktur data bebas pointer.
  * Implementasi **Engine A** (*Raw NTFS MFT Parser*) + akuisisi `SeBackupPrivilege` untuk pemetaan penuh *System Folders*.
  * Implementasi **Engine B** (*Windows 11 IoRing* + `NtQueryDirectoryFileEx`) dan mekanisme *Pause / Close / Persistent Resume*.
* **Fase 2 - Dynamic Exclusion, USN Sync & WinUI 3 Shell (Minggu 5 - 8):**
  * Implementasi *RCU Prefix Trie* untuk *On-the-Fly Folder Exclusion* beserta propagasi pengurangan ukuran secara *real-time*.
  * Integrasi pembaca `$UsnJrnl` untuk rekonsiliasi delta pasca-*resume*.
  * Pembuatan antarmuka WinUI 3 (*Virtualized TreeGrid*, *Session Recovery Banner*, dan panel manajemen *Exclusion*).
* **Fase 3 - GPU Visualization & Win11 Deep Integration (Minggu 9 - 11):**
  * Implementasi visualisasi *Treemap* berbasis Direct2D dan diferensiasi atribut *OneDrive Cloud Files* (`cfapi.h`).
  * Integrasi menu konteks modern Windows 11 (`IExplorerCommand`) dan kompilasi ganda `x64` + `ARM64`.
* **Fase 4 - QA, Stress Testing & GA Release v1.0 (Minggu 12):**
  * Uji ketahanan *power-loss / force-kill* saat pemindaian pada media $> 20\text{ TB}$ dengan $> 10.000.000$ file, audit akurasi *System Volume Information*, dan penandatanganan sertifikat digital (*EV Code Signing*).