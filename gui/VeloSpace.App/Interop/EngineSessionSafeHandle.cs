using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;
using System.Text.Json.Serialization;
using Microsoft.Win32.SafeHandles;

namespace VeloSpace.App.Interop;

internal static class EngineConstants
{
    public const uint NoNode = uint.MaxValue;

    public const uint SessionStateIdle = 0;
    public const uint SessionStateScanning = 1;
    public const uint SessionStatePausedClean = 2;
    public const uint SessionStateCompleted = 3;
    public const uint SessionStateError = 4;

    public const uint ActiveEngineRawMft = 1;
    public const uint ActiveEngineDirTraversal = 2;

    public const uint NodeFlagIsDir = 1u << 0;
    public const uint NodeFlagIsSystemProtected = 1u << 1;
    public const uint NodeFlagIsExcluded = 1u << 2;
    public const uint NodeFlagAncestorExcluded = 1u << 3;
    public const uint NodeFlagIsCloudOnline = 1u << 4;
    public const uint NodeFlagIsReparsePoint = 1u << 5;
    public const uint NodeFlagIsHardlinkExtra = 1u << 6;
    public const uint NodeFlagDirScanned = 1u << 7;
    public const uint NodeFlagPlaceholder = 1u << 8;
    public const uint RowFlagScanQueued = 1u << 9;
    public const uint RowFlagScanRunning = 1u << 10;
    public const uint RowFlagScanDone = 1u << 11;

    public const uint ExclusionKindExactNode = 1;
    public const uint ExclusionKindFolderName = 2;
    public const uint ExclusionKindPathPrefix = 3;
    public const uint ExclusionKindGlob = 4;

    public const uint SortColumnAllocated = 0;
    public const uint SortColumnLogical = 1;
    public const uint SortColumnName = 2;
    public const uint SortColumnFiles = 3;
    public const uint SortColumnSubfolders = 4;
    public const uint SortColumnModified = 5;

    public const int WarnOk = 0;
    public const int WarnUsnWrapped = 1;
    public const int WarnEngineAFallback = 2;
    public const int WarnVolumeOffline = 3;
}

internal sealed class VolumeInfoDto
{
    [JsonPropertyName("root_path")]
    public string RootPath { get; set; } = string.Empty;

    [JsonPropertyName("volume_label")]
    public string VolumeLabel { get; set; } = string.Empty;

    [JsonPropertyName("filesystem_name")]
    public string FilesystemName { get; set; } = string.Empty;

    [JsonPropertyName("volume_serial_number")]
    public ulong VolumeSerialNumber { get; set; }

    [JsonPropertyName("total_bytes")]
    public ulong TotalBytes { get; set; }

    [JsonPropertyName("free_bytes")]
    public ulong FreeBytes { get; set; }

    [JsonPropertyName("cluster_size_bytes")]
    public uint ClusterSizeBytes { get; set; }

    [JsonPropertyName("drive_type")]
    public uint DriveType { get; set; }

    [JsonPropertyName("is_ntfs")]
    public bool IsNtfs { get; set; }

    [JsonPropertyName("is_os_volume")]
    public bool IsOsVolume { get; set; }
}

internal sealed class SavedSessionInfoDto
{
    [JsonPropertyName("vsp_path")]
    public string VspPath { get; set; } = string.Empty;

    [JsonPropertyName("root_path")]
    public string RootPath { get; set; } = string.Empty;

    [JsonPropertyName("volume_serial_number")]
    public ulong VolumeSerialNumber { get; set; }

    [JsonPropertyName("session_state")]
    public uint SessionState { get; set; }

    [JsonPropertyName("active_engine")]
    public uint ActiveEngine { get; set; }

    [JsonPropertyName("scanned_files")]
    public ulong ScannedFiles { get; set; }

    [JsonPropertyName("scanned_dirs")]
    public ulong ScannedDirs { get; set; }

    [JsonPropertyName("total_allocated_bytes")]
    public ulong TotalAllocatedBytes { get; set; }

    [JsonPropertyName("total_logical_bytes")]
    public ulong TotalLogicalBytes { get; set; }

    [JsonPropertyName("excluded_bytes")]
    public ulong ExcludedBytes { get; set; }

    [JsonPropertyName("last_saved_unix_ms")]
    public long LastSavedUnixMs { get; set; }

    [JsonPropertyName("progress_permille")]
    public ushort ProgressPermille { get; set; }
}

internal sealed class ExclusionRuleDto
{
    [JsonPropertyName("rule_id")]
    public uint RuleId { get; set; }

    [JsonPropertyName("rule_kind")]
    public uint RuleKind { get; set; }

    [JsonPropertyName("pattern")]
    public string Pattern { get; set; } = string.Empty;

    [JsonPropertyName("target_node_idx")]
    public uint TargetNodeIdx { get; set; }

    [JsonPropertyName("excluded_bytes")]
    public ulong ExcludedBytes { get; set; }
}

internal readonly struct TreeRowData
{
    public uint NodeIdx { get; init; }
    public ushort Depth { get; init; }
    public bool IsExpanded { get; init; }
    public bool HasChildren { get; init; }
    public uint Flags { get; init; }
    public ulong AllocatedSize { get; init; }
    public ulong LogicalSize { get; init; }
    public ushort ParentSharePermille { get; init; }
    public uint ExtColorRgba { get; init; }
    public uint DescendantFiles { get; init; }
    public uint DescendantDirs { get; init; }
    public long MtimeUnixSec { get; init; }
    public string Name { get; init; }

    public bool IsDir => (Flags & EngineConstants.NodeFlagIsDir) != 0;
    public bool IsSystemProtected => (Flags & EngineConstants.NodeFlagIsSystemProtected) != 0;
    public bool IsCloudOnline => (Flags & EngineConstants.NodeFlagIsCloudOnline) != 0;
    public bool IsReparsePoint => (Flags & EngineConstants.NodeFlagIsReparsePoint) != 0;
    public bool IsHardlinkExtra => (Flags & EngineConstants.NodeFlagIsHardlinkExtra) != 0;
    public bool IsScanQueued => (Flags & EngineConstants.RowFlagScanQueued) != 0;
    public bool IsScanRunning => (Flags & EngineConstants.RowFlagScanRunning) != 0;
    public bool IsScanDone => (Flags & EngineConstants.RowFlagScanDone) != 0;
}

internal readonly struct ExtensionStatDto
{
    public ushort ExtId { get; init; }
    public uint ColorRgba { get; init; }
    public ulong TotalAllocatedBytes { get; init; }
    public ulong TotalLogicalBytes { get; init; }
    public ulong FileCount { get; init; }
    public string ExtName { get; init; }
}

internal sealed class ExtFileEntryDto
{
    [JsonPropertyName("node_idx")]
    public uint NodeIdx { get; set; }

    [JsonPropertyName("allocated_size")]
    public ulong AllocatedSize { get; set; }

    [JsonPropertyName("logical_size")]
    public ulong LogicalSize { get; set; }

    [JsonPropertyName("mtime_unix_sec")]
    public long MtimeUnixSec { get; set; }

    [JsonPropertyName("flags")]
    public uint Flags { get; set; }

    [JsonPropertyName("name")]
    public string Name { get; set; } = string.Empty;

    [JsonPropertyName("full_path")]
    public string FullPath { get; set; } = string.Empty;
}

internal sealed class ExtFilesResponseDto
{
    [JsonPropertyName("ext_id")]
    public ushort ExtId { get; set; }

    [JsonPropertyName("ext_name")]
    public string ExtName { get; set; } = string.Empty;

    [JsonPropertyName("total_count")]
    public ulong TotalCount { get; set; }

    [JsonPropertyName("files")]
    public List<ExtFileEntryDto> Files { get; set; } = new();
}

internal sealed unsafe class EngineSessionSafeHandle : SafeHandleZeroOrMinusOneIsInvalid
{
    private EngineSessionSafeHandle() : base(ownsHandle: true)
    {
    }

    public EngineSessionSafeHandle(nuint sessionHandle) : base(ownsHandle: true)
    {
        SetHandle(unchecked((nint)sessionHandle));
    }

    internal nuint RawHandle => unchecked((nuint)(nint)handle);

    protected override bool ReleaseHandle()
    {
        nuint raw = RawHandle;
        if (raw != 0)
        {
            try
            {
                _ = NativeMethods.vs_session_hibernate_and_close(raw);
            }
            catch
            {
                // Swallow during finalizer / process teardown.
            }
            SetHandle(nint.Zero);
        }
        return true;
    }

    public static int InitRuntime()
    {
        return NativeMethods.vs_init_runtime();
    }

    public static bool IsAdminWithBackupPrivilege()
    {
        return NativeMethods.vs_is_admin_with_backup_priv() != 0;
    }

    public static IReadOnlyList<VolumeInfoDto> ListVolumes()
    {
        string? json = ReadUtf8Buffer((buf, cap) => NativeMethods.vs_list_volumes(buf, cap));
        if (string.IsNullOrWhiteSpace(json))
        {
            return Array.Empty<VolumeInfoDto>();
        }
        return JsonSerializer.Deserialize<List<VolumeInfoDto>>(json) ?? new List<VolumeInfoDto>();
    }

    public static IReadOnlyList<SavedSessionInfoDto> ListSavedSessions()
    {
        string? json = ReadUtf8Buffer((buf, cap) => NativeMethods.vs_list_saved_sessions(buf, cap));
        if (string.IsNullOrWhiteSpace(json))
        {
            return Array.Empty<SavedSessionInfoDto>();
        }
        return JsonSerializer.Deserialize<List<SavedSessionInfoDto>>(json) ?? new List<SavedSessionInfoDto>();
    }

    public static EngineSessionSafeHandle? StartScan(string rootPath, bool ioLowPriority)
    {
        nuint session = 0;
        fixed (char* ptr = rootPath)
        {
            int rc = NativeMethods.vs_scan_start((ushort*)ptr, ioLowPriority ? (byte)1 : (byte)0, &session);
            if (rc != 0 || session == 0)
            {
                return null;
            }
        }
        return new EngineSessionSafeHandle(session);
    }

    public static EngineSessionSafeHandle? OpenAndResume(string vspPath, bool applyUsnSync)
    {
        nuint session = 0;
        fixed (char* ptr = vspPath)
        {
            int rc = NativeMethods.vs_session_open_and_resume((ushort*)ptr, applyUsnSync ? (byte)1 : (byte)0, &session);
            if (rc != 0 || session == 0)
            {
                return null;
            }
        }
        return new EngineSessionSafeHandle(session);
    }

    public static EngineSessionSafeHandle? OpenInspect(string vspPath)
    {
        nuint session = 0;
        fixed (char* ptr = vspPath)
        {
            int rc = NativeMethods.vs_session_open_inspect((ushort*)ptr, &session);
            if (rc != 0 || session == 0)
            {
                return null;
            }
        }
        return new EngineSessionSafeHandle(session);
    }

    public static bool DiscardSession(string vspPath)
    {
        fixed (char* ptr = vspPath)
        {
            return NativeMethods.vs_session_discard((ushort*)ptr) == 0;
        }
    }

    public bool TryGetTelemetry(out VsTelemetrySnapshot snapshot)
    {
        snapshot = default;
        if (!TryAcquire(out bool addedRef))
        {
            return false;
        }
        try
        {
            fixed (VsTelemetrySnapshot* p = &snapshot)
            {
                return NativeMethods.vs_get_telemetry(RawHandle, p) == 0;
            }
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public int GetLastWarningCode()
    {
        if (!TryAcquire(out bool addedRef))
        {
            return 0;
        }
        try
        {
            return NativeMethods.vs_get_last_warning_code(RawHandle);
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public bool Pause()
    {
        if (!TryAcquire(out bool addedRef))
        {
            return false;
        }
        try
        {
            return NativeMethods.vs_scan_pause(RawHandle) == 0;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public bool ResumeInMemory()
    {
        if (!TryAcquire(out bool addedRef))
        {
            return false;
        }
        try
        {
            return NativeMethods.vs_scan_resume_in_memory(RawHandle) == 0;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public bool Stop()
    {
        if (!TryAcquire(out bool addedRef))
        {
            return false;
        }
        try
        {
            return NativeMethods.vs_scan_stop(RawHandle) == 0;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public int RefreshDelta()
    {
        if (!TryAcquire(out bool addedRef))
        {
            return -1;
        }
        try
        {
            return NativeMethods.vs_scan_refresh_delta(RawHandle);
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public bool SetIoPriority(bool lowPriority)
    {
        if (!TryAcquire(out bool addedRef))
        {
            return false;
        }
        try
        {
            return NativeMethods.vs_set_io_priority(RawHandle, lowPriority ? (byte)1 : (byte)0) == 0;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public string? GetVspPath()
    {
        if (!TryAcquire(out bool addedRef))
        {
            return null;
        }
        try
        {
            return ReadUtf16Buffer((buf, cap) => NativeMethods.vs_session_get_vsp_path(RawHandle, buf, cap));
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public int ExcludeNodeLive(uint nodeIdx)
    {
        if (!TryAcquire(out bool addedRef))
        {
            return -1;
        }
        try
        {
            return NativeMethods.vs_exclude_node_live(RawHandle, nodeIdx);
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public int ExcludePatternLive(string pattern, uint ruleKind)
    {
        if (string.IsNullOrWhiteSpace(pattern) || !TryAcquire(out bool addedRef))
        {
            return -1;
        }
        try
        {
            byte[] utf8 = Encoding.UTF8.GetBytes(pattern);
            fixed (byte* ptr = utf8)
            {
                return NativeMethods.vs_exclude_pattern_live(RawHandle, ptr, (uint)utf8.Length, ruleKind);
            }
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public bool UnexcludeRuleLive(uint ruleId)
    {
        if (!TryAcquire(out bool addedRef))
        {
            return false;
        }
        try
        {
            return NativeMethods.vs_unexclude_rule_live(RawHandle, ruleId) == 0;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public IReadOnlyList<ExclusionRuleDto> ListExclusions()
    {
        if (!TryAcquire(out bool addedRef))
        {
            return Array.Empty<ExclusionRuleDto>();
        }
        try
        {
            string? json = ReadUtf8Buffer((buf, cap) => NativeMethods.vs_list_exclusions(RawHandle, buf, cap));
            if (string.IsNullOrWhiteSpace(json))
            {
                return Array.Empty<ExclusionRuleDto>();
            }
            return JsonSerializer.Deserialize<List<ExclusionRuleDto>>(json) ?? new List<ExclusionRuleDto>();
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public uint TreeSetSort(uint column, bool descending)
    {
        if (!TryAcquire(out bool addedRef))
        {
            return 0;
        }
        try
        {
            return NativeMethods.vs_tree_set_sort(RawHandle, column, descending ? (byte)1 : (byte)0);
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public uint TreeToggleExpand(uint nodeIdx)
    {
        if (!TryAcquire(out bool addedRef))
        {
            return 0;
        }
        try
        {
            return NativeMethods.vs_tree_toggle_expand(RawHandle, nodeIdx);
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public uint TreeExpandToNode(uint nodeIdx)
    {
        if (!TryAcquire(out bool addedRef))
        {
            return 0;
        }
        try
        {
            return NativeMethods.vs_tree_expand_to_node(RawHandle, nodeIdx);
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public int TreeGetFlatRow(uint nodeIdx)
    {
        if (nodeIdx == EngineConstants.NoNode || !TryAcquire(out bool addedRef))
        {
            return -1;
        }
        try
        {
            return NativeMethods.vs_tree_get_flat_row(RawHandle, nodeIdx);
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public int TreeFetchViewport(uint startFlatRow, VsUiRowDto[] buffer, int maxCount, TreeRowData[] output)
    {
        if (maxCount <= 0 || buffer.Length < maxCount || output.Length < maxCount || !TryAcquire(out bool addedRef))
        {
            return 0;
        }
        try
        {
            uint fetched;
            fixed (VsUiRowDto* ptr = buffer)
            {
                fetched = NativeMethods.vs_tree_fetch_viewport(RawHandle, startFlatRow, (uint)maxCount, ptr);
            }
            int count = (int)Math.Min(fetched, (uint)maxCount);
            for (int i = 0; i < count; i++)
            {
                output[i] = ConvertRow(in buffer[i]);
            }
            return count;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public string? GetNodeFullPath(uint nodeIdx)
    {
        if (nodeIdx == EngineConstants.NoNode || !TryAcquire(out bool addedRef))
        {
            return null;
        }
        try
        {
            return ReadUtf16Buffer((buf, cap) => NativeMethods.vs_node_get_full_path(RawHandle, nodeIdx, buf, cap));
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public bool TryGetNodeDetails(uint nodeIdx, out TreeRowData details)
    {
        details = default;
        if (nodeIdx == EngineConstants.NoNode || !TryAcquire(out bool addedRef))
        {
            return false;
        }
        try
        {
            VsUiRowDto dto = default;
            if (NativeMethods.vs_node_get_details(RawHandle, nodeIdx, &dto) != 0)
            {
                return false;
            }
            details = ConvertRow(in dto);
            return true;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public bool MarkNodeDeleted(uint nodeIdx)
    {
        if (nodeIdx == EngineConstants.NoNode || !TryAcquire(out bool addedRef))
        {
            return false;
        }
        try
        {
            return NativeMethods.vs_node_mark_deleted(RawHandle, nodeIdx) == 0;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public bool AttachTreemapPanel(nint swapchainPanelUnk, float widthDip, float heightDip, float dpiScale)
    {
        if (swapchainPanelUnk == 0 || !TryAcquire(out bool addedRef))
        {
            return false;
        }
        try
        {
            return NativeMethods.vs_treemap_attach_panel(RawHandle, (void*)swapchainPanelUnk, widthDip, heightDip, dpiScale) == 0;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public bool ResizeTreemap(float widthDip, float heightDip, float dpiScale)
    {
        if (!TryAcquire(out bool addedRef))
        {
            return false;
        }
        try
        {
            return NativeMethods.vs_treemap_resize(RawHandle, widthDip, heightDip, dpiScale) == 0;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public bool SetTreemapZoomRoot(uint nodeIdx)
    {
        if (!TryAcquire(out bool addedRef))
        {
            return false;
        }
        try
        {
            return NativeMethods.vs_treemap_set_zoom_root(RawHandle, nodeIdx) == 0;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public uint HitTestTreemap(float xDip, float yDip)
    {
        if (!TryAcquire(out bool addedRef))
        {
            return EngineConstants.NoNode;
        }
        try
        {
            uint hit = EngineConstants.NoNode;
            int rc = NativeMethods.vs_treemap_hit_test(RawHandle, xDip, yDip, &hit);
            return rc > 0 ? hit : EngineConstants.NoNode;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public bool RenderTreemapFrame(uint hoveredNodeIdx, uint selectedNodeIdx)
    {
        if (!TryAcquire(out bool addedRef))
        {
            return false;
        }
        try
        {
            return NativeMethods.vs_treemap_render_frame(RawHandle, hoveredNodeIdx, selectedNodeIdx) == 0;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public uint[] GetTreemapBreadcrumbs()
    {
        if (!TryAcquire(out bool addedRef))
        {
            return Array.Empty<uint>();
        }
        try
        {
            uint cap = 64;
            for (int attempt = 0; attempt < 3; attempt++)
            {
                uint[] buf = new uint[cap];
                fixed (uint* ptr = buf)
                {
                    int rc = NativeMethods.vs_treemap_get_zoom_breadcrumbs(RawHandle, ptr, cap);
                    if (rc >= 0)
                    {
                        return rc == 0 ? Array.Empty<uint>() : buf[..rc];
                    }
                    if (rc == -1)
                    {
                        return Array.Empty<uint>();
                    }
                    cap = (uint)(-rc);
                }
            }
            return Array.Empty<uint>();
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public List<ExtensionStatDto> GetExtensionStats(int maxCount = 24)
    {
        var result = new List<ExtensionStatDto>();
        if (maxCount <= 0 || !TryAcquire(out bool addedRef))
        {
            return result;
        }
        try
        {
            VsExtStatDto[] buf = new VsExtStatDto[maxCount];
            uint count;
            fixed (VsExtStatDto* ptr = buf)
            {
                count = NativeMethods.vs_get_extension_stats(RawHandle, ptr, (uint)maxCount);
            }
            int len = (int)Math.Min(count, (uint)maxCount);
            for (int i = 0; i < len; i++)
            {
                ref readonly VsExtStatDto s = ref buf[i];
                int nameLen = Math.Min((int)s.ext_name_len, 16);
                string extName;
                fixed (byte* namePtr = s.ext_name_utf8)
                {
                    extName = nameLen > 0 ? Encoding.UTF8.GetString(namePtr, nameLen) : "(no ext)";
                }
                result.Add(new ExtensionStatDto
                {
                    ExtId = s.ext_id,
                    ColorRgba = s.color_rgba,
                    TotalAllocatedBytes = s.total_allocated_bytes,
                    TotalLogicalBytes = s.total_logical_bytes,
                    FileCount = s.file_count,
                    ExtName = extName
                });
            }
            return result;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    public ExtFilesResponseDto GetFilesByExtension(ushort extId, int maxCount = 500)
    {
        var empty = new ExtFilesResponseDto { ExtId = extId };
        if (extId == 0 || maxCount <= 0 || !TryAcquire(out bool addedRef))
        {
            return empty;
        }
        try
        {
            string? json = ReadUtf8Buffer((buf, cap) =>
                NativeMethods.vs_get_files_by_extension(RawHandle, extId, (uint)maxCount, buf, cap));
            if (string.IsNullOrWhiteSpace(json))
            {
                return empty;
            }
            return JsonSerializer.Deserialize<ExtFilesResponseDto>(json) ?? empty;
        }
        catch
        {
            return empty;
        }
        finally
        {
            ReleaseIfAdded(addedRef);
        }
    }

    private bool TryAcquire(out bool addedRef)
    {
        addedRef = false;
        if (IsClosed || IsInvalid)
        {
            return false;
        }
        try
        {
            DangerousAddRef(ref addedRef);
            if (!IsClosed && !IsInvalid)
            {
                return true;
            }
            if (addedRef)
            {
                DangerousRelease();
                addedRef = false;
            }
            return false;
        }
        catch
        {
            if (addedRef)
            {
                DangerousRelease();
                addedRef = false;
            }
            return false;
        }
    }

    private void ReleaseIfAdded(bool addedRef)
    {
        if (addedRef)
        {
            DangerousRelease();
        }
    }

    private static TreeRowData ConvertRow(in VsUiRowDto dto)
    {
        string name = string.Empty;
        if (dto.name_utf8_ptr != null && dto.name_utf8_len > 0)
        {
            name = Encoding.UTF8.GetString(dto.name_utf8_ptr, dto.name_utf8_len);
        }
        return new TreeRowData
        {
            NodeIdx = dto.node_idx,
            Depth = dto.depth,
            IsExpanded = dto.is_expanded != 0,
            HasChildren = dto.has_children != 0,
            Flags = dto.flags,
            AllocatedSize = dto.allocated_size,
            LogicalSize = dto.logical_size,
            ParentSharePermille = dto.parent_share_permille,
            ExtColorRgba = dto.ext_color_rgba,
            DescendantFiles = dto.descendant_files,
            DescendantDirs = dto.descendant_dirs,
            MtimeUnixSec = dto.mtime_unix_sec,
            Name = name
        };
    }

    private delegate int Utf8FillDelegate(byte* buf, uint cap);
    private delegate int Utf16FillDelegate(ushort* buf, uint cap);

    private static string? ReadUtf8Buffer(Utf8FillDelegate getter)
    {
        uint cap = 4096;
        for (int attempt = 0; attempt < 4; attempt++)
        {
            byte[] buf = new byte[cap];
            fixed (byte* ptr = buf)
            {
                int rc = getter(ptr, cap);
                if (rc >= 0)
                {
                    return Encoding.UTF8.GetString(buf, 0, rc);
                }
                if (rc == -1)
                {
                    return null;
                }
                cap = (uint)(-rc);
            }
        }
        return null;
    }

    private static string? ReadUtf16Buffer(Utf16FillDelegate getter)
    {
        uint cap = 512;
        for (int attempt = 0; attempt < 4; attempt++)
        {
            char[] buf = new char[cap];
            fixed (char* ptr = buf)
            {
                int rc = getter((ushort*)ptr, cap);
                if (rc >= 0)
                {
                    return new string(buf, 0, rc);
                }
                if (rc == -1)
                {
                    return null;
                }
                cap = (uint)(-rc);
            }
        }
        return null;
    }
}
