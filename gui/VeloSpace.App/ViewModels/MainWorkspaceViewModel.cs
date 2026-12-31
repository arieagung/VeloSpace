using System.Collections.ObjectModel;
using CommunityToolkit.Mvvm.ComponentModel;
using Microsoft.UI;
using Microsoft.UI.Xaml.Media;
using VeloSpace.App.Interop;
using Windows.UI;

namespace VeloSpace.App.ViewModels;

internal sealed class VolumeTargetItem
{
    public string TargetPath { get; init; } = string.Empty;
    public string DisplayLabel { get; init; } = string.Empty;
    public string CompactLabel { get; init; } = string.Empty;
    public string DriveTitle { get; init; } = string.Empty;
    public string FilesystemName { get; init; } = string.Empty;
    public string UsageSummary { get; init; } = string.Empty;
    public string FreeSpaceText { get; init; } = string.Empty;
    public double UsedPercent { get; init; }
    public bool HasCapacity { get; init; }
    public bool IsCustomFolder { get; init; }
    public string IconGlyph => IsCustomFolder ? "\uE8B7" : "\uEDA2";
    public Microsoft.UI.Xaml.Visibility CapacityVisibility => HasCapacity
        ? Microsoft.UI.Xaml.Visibility.Visible
        : Microsoft.UI.Xaml.Visibility.Collapsed;

    public override string ToString() => string.IsNullOrEmpty(CompactLabel) ? DisplayLabel : CompactLabel;
}

internal sealed class ExtensionStatViewItem : ObservableObject
{
    public ushort ExtId { get; init; }
    public string ExtName { get; init; } = string.Empty;
    public ulong TotalAllocatedBytes { get; set; }
    public ulong FileCount { get; set; }

    private string _sizeText = string.Empty;
    public string SizeText { get => _sizeText; set => SetProperty(ref _sizeText, value); }

    private string _percentText = string.Empty;
    public string PercentText { get => _percentText; set => SetProperty(ref _percentText, value); }

    private string _countText = string.Empty;
    public string CountText { get => _countText; set => SetProperty(ref _countText, value); }

    private double _percentValue;
    public double PercentValue
    {
        get => _percentValue;
        set
        {
            if (SetProperty(ref _percentValue, value))
            {
                OnPropertyChanged(nameof(BarWidth));
            }
        }
    }

    public double BarWidth => Math.Max(2.0, 136.0 * (Math.Clamp(PercentValue, 0.0, 100.0) / 100.0));

    private SolidColorBrush _swatchBrush = new(Colors.CornflowerBlue);
    public SolidColorBrush SwatchBrush { get => _swatchBrush; set => SetProperty(ref _swatchBrush, value); }
}

internal sealed class ExtensionFileViewItem
{
    public uint NodeIdx { get; init; }
    public string Name { get; init; } = string.Empty;
    public string FullPath { get; init; } = string.Empty;
    public string DirectoryPath { get; init; } = string.Empty;
    public string AllocatedText { get; init; } = string.Empty;
    public string LogicalText { get; init; } = string.Empty;
    public string ModifiedText { get; init; } = string.Empty;
    public uint Flags { get; init; }
}

internal sealed class BreadcrumbNodeItem
{
    public uint NodeIdx { get; init; }
    public string Label { get; init; } = string.Empty;
    public bool ShowSeparator { get; init; }
}

internal sealed partial class MainWorkspaceViewModel : ObservableObject, IDisposable
{
    private EngineSessionSafeHandle? _session;
    private readonly object _sessionGate = new();
    private ulong _lastUiGeneration;
    private ulong _lastExtPollTick;
    private uint _lastObservedState = EngineConstants.SessionStateIdle;
    private int _lastWarningSeen = EngineConstants.WarnOk;
    private bool _disposed;

    public SavedSessionBannerViewModel Banner { get; } = new();
    public ExclusionManagerViewModel Exclusions { get; } = new();

    public ObservableCollection<VolumeTargetItem> VolumeTargets { get; } = new();
    public ObservableCollection<ExtensionStatViewItem> ExtensionStats { get; } = new();
    public ObservableCollection<ExtensionFileViewItem> ActiveExtensionFiles { get; } = new();
    public ObservableCollection<BreadcrumbNodeItem> Breadcrumbs { get; } = new();

    public event Action? SessionReplaced;
    public event Action? TreeStateChanged;
    public event Action<uint>? SelectionChanged;
    public event Action<uint>? ScrollToNodeRequested;
    public event Action<uint>? ZoomRootChanged;

    private VolumeTargetItem? _selectedVolumeTarget;
    public VolumeTargetItem? SelectedVolumeTarget
    {
        get => _selectedVolumeTarget;
        set
        {
            if (SetProperty(ref _selectedVolumeTarget, value) && value is not null && !string.IsNullOrWhiteSpace(value.TargetPath))
            {
                CurrentTargetPath = value.TargetPath;
                UpdateScanActionState();
            }
        }
    }

    private string _currentTargetPath = string.Empty;
    public string CurrentTargetPath { get => _currentTargetPath; set => SetProperty(ref _currentTargetPath, value); }

    private string _activeSessionTargetPath = string.Empty;
    public string ActiveSessionTargetPath { get => _activeSessionTargetPath; set => SetProperty(ref _activeSessionTargetPath, value); }

    public bool IsSelectedTargetDifferentFromActiveSession =>
        HasActiveSession &&
        !string.IsNullOrWhiteSpace(CurrentTargetPath) &&
        !string.IsNullOrWhiteSpace(ActiveSessionTargetPath) &&
        !PathsEqual(CurrentTargetPath, ActiveSessionTargetPath);

    private bool _isElevatedAdmin;
    public bool IsElevatedAdmin { get => _isElevatedAdmin; set => SetProperty(ref _isElevatedAdmin, value); }

    private string _adminBadgeText = "Standard Mode";
    public string AdminBadgeText { get => _adminBadgeText; set => SetProperty(ref _adminBadgeText, value); }

    private bool _showElevateButton = true;
    public bool ShowElevateButton { get => _showElevateButton; set => SetProperty(ref _showElevateButton, value); }

    private bool _ioLowPriority;
    public bool IoLowPriority
    {
        get => _ioLowPriority;
        set
        {
            if (SetProperty(ref _ioLowPriority, value))
            {
                CurrentSession?.SetIoPriority(value);
            }
        }
    }

    private uint _currentSessionState = EngineConstants.SessionStateIdle;
    public uint CurrentSessionState { get => _currentSessionState; set => SetProperty(ref _currentSessionState, value); }

    private string _primaryScanActionText = "Scan";
    public string PrimaryScanActionText { get => _primaryScanActionText; set => SetProperty(ref _primaryScanActionText, value); }

    private bool _isPrimaryActionPause;
    public bool IsPrimaryActionPause { get => _isPrimaryActionPause; set => SetProperty(ref _isPrimaryActionPause, value); }

    private string _primaryScanToolTip = "Start scanning selected target";
    public string PrimaryScanToolTip { get => _primaryScanToolTip; set => SetProperty(ref _primaryScanToolTip, value); }

    private bool _canPauseOrResume;
    public bool CanPauseOrResume { get => _canPauseOrResume; set => SetProperty(ref _canPauseOrResume, value); }

    private bool _canStopScan;
    public bool CanStopScan { get => _canStopScan; set => SetProperty(ref _canStopScan, value); }

    private string _stopScanToolTip = "Stop scan and save current checkpoint";
    public string StopScanToolTip { get => _stopScanToolTip; set => SetProperty(ref _stopScanToolTip, value); }

    private bool _canRefreshDelta;
    public bool CanRefreshDelta { get => _canRefreshDelta; set => SetProperty(ref _canRefreshDelta, value); }

    private double _scanProgressPercent;
    public double ScanProgressPercent { get => _scanProgressPercent; set => SetProperty(ref _scanProgressPercent, value); }

    private bool _isScanProgressIndeterminate;
    public bool IsScanProgressIndeterminate { get => _isScanProgressIndeterminate; set => SetProperty(ref _isScanProgressIndeterminate, value); }

    private bool _isScanActive;
    public bool IsScanActive { get => _isScanActive; set => SetProperty(ref _isScanActive, value); }

    private string _engineStatusText = "Ready";
    public string EngineStatusText { get => _engineStatusText; set => SetProperty(ref _engineStatusText, value); }

    private string _throughputText = "0 files/s";
    public string ThroughputText { get => _throughputText; set => SetProperty(ref _throughputText, value); }

    private string _scannedCountText = "0 files • 0 folders";
    public string ScannedCountText { get => _scannedCountText; set => SetProperty(ref _scannedCountText, value); }

    private string _capacitySummaryText = "0 B on disk";
    public string CapacitySummaryText { get => _capacitySummaryText; set => SetProperty(ref _capacitySummaryText, value); }

    private string _excludedSummaryText = "Excluded: 0 B";
    public string ExcludedSummaryText { get => _excludedSummaryText; set => SetProperty(ref _excludedSummaryText, value); }

    private string _sessionSavedText = "Idle";
    public string SessionSavedText { get => _sessionSavedText; set => SetProperty(ref _sessionSavedText, value); }

    private uint _totalVisibleRows;
    public uint TotalVisibleRows { get => _totalVisibleRows; set => SetProperty(ref _totalVisibleRows, value); }

    private uint _sortColumn = EngineConstants.SortColumnAllocated;
    public uint SortColumn { get => _sortColumn; set => SetProperty(ref _sortColumn, value); }

    private bool _sortDescending = true;
    public bool SortDescending { get => _sortDescending; set => SetProperty(ref _sortDescending, value); }

    private uint _selectedNodeIdx = EngineConstants.NoNode;
    public uint SelectedNodeIdx { get => _selectedNodeIdx; set => SetProperty(ref _selectedNodeIdx, value); }

    private uint _hoveredNodeIdx = EngineConstants.NoNode;
    public uint HoveredNodeIdx { get => _hoveredNodeIdx; set => SetProperty(ref _hoveredNodeIdx, value); }

    private bool _hasActiveSession;
    public bool HasActiveSession { get => _hasActiveSession; set => SetProperty(ref _hasActiveSession, value); }

    private bool _hasExtensionStats;
    public bool HasExtensionStats { get => _hasExtensionStats; set => SetProperty(ref _hasExtensionStats, value); }

    private bool _isTreemapZoomed;
    public bool IsTreemapZoomed { get => _isTreemapZoomed; set => SetProperty(ref _isTreemapZoomed, value); }

    private bool _hasExcludedBytes;
    public bool HasExcludedBytes { get => _hasExcludedBytes; set => SetProperty(ref _hasExcludedBytes, value); }

    private string _selectedNodeSummaryText = string.Empty;
    public string SelectedNodeSummaryText { get => _selectedNodeSummaryText; set => SetProperty(ref _selectedNodeSummaryText, value); }

    private bool _isExtensionDrilldownOpen;
    public bool IsExtensionDrilldownOpen { get => _isExtensionDrilldownOpen; set => SetProperty(ref _isExtensionDrilldownOpen, value); }

    private ushort _activeExtensionId;
    public ushort ActiveExtensionId { get => _activeExtensionId; set => SetProperty(ref _activeExtensionId, value); }

    private string _activeExtensionName = string.Empty;
    public string ActiveExtensionName { get => _activeExtensionName; set => SetProperty(ref _activeExtensionName, value); }

    private string _activeExtensionSummaryText = string.Empty;
    public string ActiveExtensionSummaryText { get => _activeExtensionSummaryText; set => SetProperty(ref _activeExtensionSummaryText, value); }

    private string _activeExtensionTruncatedText = string.Empty;
    public string ActiveExtensionTruncatedText { get => _activeExtensionTruncatedText; set => SetProperty(ref _activeExtensionTruncatedText, value); }

    private bool _hasActiveExtensionTruncation;
    public bool HasActiveExtensionTruncation { get => _hasActiveExtensionTruncation; set => SetProperty(ref _hasActiveExtensionTruncation, value); }

    private SolidColorBrush _activeExtensionSwatchBrush = new(Colors.CornflowerBlue);
    public SolidColorBrush ActiveExtensionSwatchBrush { get => _activeExtensionSwatchBrush; set => SetProperty(ref _activeExtensionSwatchBrush, value); }

    public MainWorkspaceViewModel()
    {
        RefreshPrivilegeStatus();
        RefreshVolumes();
        Banner.RefreshSavedSessions();
    }

    internal EngineSessionSafeHandle? CurrentSession
    {
        get
        {
            lock (_sessionGate)
            {
                return _session;
            }
        }
    }

    public ulong CurrentUiGeneration => _lastUiGeneration;

    public void RefreshPrivilegeStatus()
    {
        bool admin = EngineSessionSafeHandle.IsAdminWithBackupPrivilege();
        IsElevatedAdmin = admin;
        AdminBadgeText = admin ? "Administrator" : "Standard Mode";
        ShowElevateButton = !admin;
    }

    public void RefreshVolumes()
    {
        VolumeTargets.Clear();
        try
        {
            IReadOnlyList<VolumeInfoDto> vols = EngineSessionSafeHandle.ListVolumes();
            foreach (VolumeInfoDto v in vols)
            {
                ulong usedBytes = v.TotalBytes >= v.FreeBytes ? v.TotalBytes - v.FreeBytes : 0;
                string labelPart = string.IsNullOrWhiteSpace(v.VolumeLabel) ? "Local Disk" : v.VolumeLabel;
                string fsPart = string.IsNullOrWhiteSpace(v.FilesystemName) ? "FS" : v.FilesystemName;
                string driveLetter = v.RootPath.TrimEnd('\\');
                string driveTitle = $"{labelPart} ({driveLetter})";
                double usedPct = v.TotalBytes > 0 ? Math.Clamp((usedBytes * 100.0) / v.TotalBytes, 0.0, 100.0) : 0.0;
                string compact = v.TotalBytes > 0
                    ? $"{driveLetter}  {labelPart} ({fsPart}) — {ShellHelpers.FormatBytes(v.FreeBytes)} free"
                    : $"{driveLetter}  {labelPart} ({fsPart})";
                string display = v.TotalBytes > 0
                    ? $"{v.RootPath} {labelPart} {fsPart} ({ShellHelpers.FormatBytes(usedBytes)} / {ShellHelpers.FormatBytes(v.TotalBytes)})"
                    : $"{v.RootPath} {labelPart} ({fsPart})";
                string usageSummary = v.TotalBytes > 0
                    ? $"{ShellHelpers.FormatBytes(usedBytes)} used of {ShellHelpers.FormatBytes(v.TotalBytes)}"
                    : fsPart;
                string freeText = v.TotalBytes > 0
                    ? $"{ShellHelpers.FormatBytes(v.FreeBytes)} free"
                    : string.Empty;

                VolumeTargets.Add(new VolumeTargetItem
                {
                    TargetPath = v.RootPath,
                    DisplayLabel = display,
                    CompactLabel = compact,
                    DriveTitle = driveTitle,
                    FilesystemName = fsPart,
                    UsageSummary = usageSummary,
                    FreeSpaceText = freeText,
                    UsedPercent = usedPct,
                    HasCapacity = v.TotalBytes > 0,
                    IsCustomFolder = false
                });
            }
        }
        catch
        {
            // Ignore transient enumeration errors.
        }

        if (VolumeTargets.Count > 0 && SelectedVolumeTarget is null)
        {
            SelectedVolumeTarget = VolumeTargets[0];
        }
    }

    public void SetCustomTargetFolder(string folderPath)
    {
        if (string.IsNullOrWhiteSpace(folderPath))
        {
            return;
        }
        string trimmed = folderPath.Trim();
        for (int i = 0; i < VolumeTargets.Count; i++)
        {
            if (PathsEqual(VolumeTargets[i].TargetPath, trimmed))
            {
                SelectedVolumeTarget = VolumeTargets[i];
                CurrentTargetPath = VolumeTargets[i].TargetPath;
                UpdateScanActionState();
                return;
            }
        }

        string leaf = Path.GetFileName(trimmed.TrimEnd('\\', '/'));
        if (string.IsNullOrEmpty(leaf))
        {
            leaf = trimmed;
        }

        var item = new VolumeTargetItem
        {
            TargetPath = trimmed,
            DisplayLabel = $"Folder: {trimmed}",
            CompactLabel = $"{leaf} — {trimmed}",
            DriveTitle = leaf,
            FilesystemName = "Folder",
            UsageSummary = trimmed,
            FreeSpaceText = string.Empty,
            UsedPercent = 0,
            HasCapacity = false,
            IsCustomFolder = true
        };
        VolumeTargets.Insert(0, item);
        SelectedVolumeTarget = item;
        CurrentTargetPath = trimmed;
        UpdateScanActionState();
    }

    public bool StartNewScan(string? explicitPath = null)
    {
        string target = !string.IsNullOrWhiteSpace(explicitPath)
            ? explicitPath.Trim()
            : (!string.IsNullOrWhiteSpace(CurrentTargetPath)
                ? CurrentTargetPath
                : (SelectedVolumeTarget?.TargetPath ?? @"C:\"));

        if (!Directory.Exists(target) && !File.Exists(target))
        {
            Banner.UpdateWarning(EngineConstants.WarnVolumeOffline, target);
            return false;
        }

        SetCustomTargetFolder(target);
        CloseCurrentSession();
        Banner.ClearWarning();

        EngineSessionSafeHandle? created = EngineSessionSafeHandle.StartScan(target, IoLowPriority);
        if (created is null)
        {
            Banner.UpdateWarning(EngineConstants.WarnVolumeOffline, target);
            return false;
        }

        Exclusions.ApplyPendingRulesToNewSession(created);
        AttachNewSession(created);
        Banner.DismissRecoveryBanner();
        return true;
    }

    public bool ResumeSavedSession(string vspPath, bool applyUsnSync = true)
    {
        if (string.IsNullOrWhiteSpace(vspPath))
        {
            return false;
        }
        CloseCurrentSession();
        Banner.ClearWarning();

        EngineSessionSafeHandle? resumed = EngineSessionSafeHandle.OpenAndResume(vspPath, applyUsnSync);
        if (resumed is null)
        {
            return false;
        }

        AttachNewSession(resumed);
        Banner.DismissRecoveryBanner();
        return true;
    }

    public bool InspectSavedSession(string vspPath)
    {
        if (string.IsNullOrWhiteSpace(vspPath))
        {
            return false;
        }
        CloseCurrentSession();
        Banner.ClearWarning();

        EngineSessionSafeHandle? inspected = EngineSessionSafeHandle.OpenInspect(vspPath);
        if (inspected is null)
        {
            return false;
        }

        AttachNewSession(inspected);
        Banner.DismissRecoveryBanner();
        return true;
    }

    public void DiscardSavedSession(string vspPath)
    {
        if (!string.IsNullOrWhiteSpace(vspPath))
        {
            _ = EngineSessionSafeHandle.DiscardSession(vspPath);
        }
        Banner.RefreshSavedSessions();
    }

    public void ToggleStartPauseResume()
    {
        EngineSessionSafeHandle? session = CurrentSession;
        if (session is null || IsSelectedTargetDifferentFromActiveSession)
        {
            _ = StartNewScan();
            return;
        }

        switch (CurrentSessionState)
        {
            case EngineConstants.SessionStateScanning:
                _ = session.Pause();
                SessionSavedText = "Session paused & flushed";
                break;
            case EngineConstants.SessionStatePausedClean:
                _ = session.ResumeInMemory();
                SessionSavedText = "Scanning resumed";
                break;
            default:
                _ = StartNewScan();
                break;
        }

        PollTelemetryTick(forceTreeRefresh: true);
    }

    public void StopScan()
    {
        EngineSessionSafeHandle? session = CurrentSession;
        if (session is null)
        {
            return;
        }
        _ = session.Stop();
        SessionSavedText = "Scan stopped & saved";
        PollTelemetryTick(forceTreeRefresh: true);
    }

    public void RefreshUsnDelta()
    {
        EngineSessionSafeHandle? session = CurrentSession;
        if (session is null)
        {
            return;
        }
        int warn = session.RefreshDelta();
        if (warn > 0)
        {
            Banner.UpdateWarning(warn, GetEffectiveSessionPath());
            _lastWarningSeen = warn;
        }
        else if (warn == 0)
        {
            SessionSavedText = "USN Delta synced";
        }
        PollTelemetryTick(forceTreeRefresh: true);
    }

    public void SetSort(uint column)
    {
        if (SortColumn == column)
        {
            SortDescending = !SortDescending;
        }
        else
        {
            SortColumn = column;
            SortDescending = column != EngineConstants.SortColumnName;
        }

        EngineSessionSafeHandle? session = CurrentSession;
        if (session is not null)
        {
            TotalVisibleRows = session.TreeSetSort(SortColumn, SortDescending);
            TreeStateChanged?.Invoke();
        }
    }

    public void ToggleNodeExpand(uint nodeIdx)
    {
        EngineSessionSafeHandle? session = CurrentSession;
        if (session is null || nodeIdx == EngineConstants.NoNode)
        {
            return;
        }
        TotalVisibleRows = session.TreeToggleExpand(nodeIdx);
        TreeStateChanged?.Invoke();
    }

    public void SelectNode(uint nodeIdx, bool expandInTree = false)
    {
        SelectedNodeIdx = nodeIdx;
        EngineSessionSafeHandle? session = CurrentSession;
        if (session is not null && nodeIdx != EngineConstants.NoNode)
        {
            if (expandInTree)
            {
                TotalVisibleRows = session.TreeExpandToNode(nodeIdx);
                TreeStateChanged?.Invoke();
            }

            if (session.TryGetNodeDetails(nodeIdx, out TreeRowData details))
            {
                string path = session.GetNodeFullPath(nodeIdx) ?? details.Name;
                SelectedNodeSummaryText = $"{path}  ({ShellHelpers.FormatBytes(details.AllocatedSize)})";
            }
            else
            {
                SelectedNodeSummaryText = string.Empty;
            }
        }
        else
        {
            SelectedNodeSummaryText = string.Empty;
        }
        SelectionChanged?.Invoke(nodeIdx);
        if (expandInTree && nodeIdx != EngineConstants.NoNode)
        {
            ScrollToNodeRequested?.Invoke(nodeIdx);
        }
    }

    public void OpenExtensionDrilldown(ExtensionStatViewItem item)
    {
        if (item.ExtId == 0)
        {
            return;
        }
        ActiveExtensionId = item.ExtId;
        ActiveExtensionName = item.ExtName;
        ActiveExtensionSwatchBrush = item.SwatchBrush;
        IsExtensionDrilldownOpen = true;
        RefreshActiveExtensionDrilldown();
    }

    public void CloseExtensionDrilldown()
    {
        IsExtensionDrilldownOpen = false;
        ActiveExtensionId = 0;
        ActiveExtensionName = string.Empty;
        ActiveExtensionSummaryText = string.Empty;
        ActiveExtensionTruncatedText = string.Empty;
        HasActiveExtensionTruncation = false;
        ActiveExtensionFiles.Clear();
    }

    public void RefreshActiveExtensionDrilldown()
    {
        if (!IsExtensionDrilldownOpen || ActiveExtensionId == 0)
        {
            return;
        }
        EngineSessionSafeHandle? session = CurrentSession;
        if (session is null)
        {
            ActiveExtensionFiles.Clear();
            ActiveExtensionSummaryText = string.Empty;
            ActiveExtensionTruncatedText = string.Empty;
            HasActiveExtensionTruncation = false;
            return;
        }

        const int MaxFiles = 500;
        ExtFilesResponseDto resp = session.GetFilesByExtension(ActiveExtensionId, MaxFiles);
        if (!string.IsNullOrWhiteSpace(resp.ExtName))
        {
            ActiveExtensionName = resp.ExtName;
        }

        ActiveExtensionFiles.Clear();
        ulong listedAlloc = 0;
        foreach (ExtFileEntryDto f in resp.Files)
        {
            listedAlloc += f.AllocatedSize;
            string dir = Path.GetDirectoryName(f.FullPath) ?? string.Empty;
            ActiveExtensionFiles.Add(new ExtensionFileViewItem
            {
                NodeIdx = f.NodeIdx,
                Name = string.IsNullOrWhiteSpace(f.Name) ? Path.GetFileName(f.FullPath) : f.Name,
                FullPath = f.FullPath,
                DirectoryPath = string.IsNullOrWhiteSpace(dir) ? f.FullPath : dir,
                AllocatedText = ShellHelpers.FormatBytes(f.AllocatedSize),
                LogicalText = ShellHelpers.FormatBytes(f.LogicalSize),
                ModifiedText = ShellHelpers.FormatUnixSeconds(f.MtimeUnixSec),
                Flags = f.Flags
            });
        }

        ExtensionStatViewItem? matchingStat = null;
        foreach (ExtensionStatViewItem s in ExtensionStats)
        {
            if (s.ExtId == ActiveExtensionId)
            {
                matchingStat = s;
                break;
            }
        }

        string totalSizeStr = matchingStat is not null
            ? matchingStat.SizeText
            : ShellHelpers.FormatBytes(listedAlloc);
        ActiveExtensionSummaryText = $"{ShellHelpers.FormatCount(resp.TotalCount)} files • {totalSizeStr}";

        if (resp.TotalCount > (ulong)resp.Files.Count)
        {
            ActiveExtensionTruncatedText = $"Showing top {ShellHelpers.FormatCount((ulong)resp.Files.Count)} largest of {ShellHelpers.FormatCount(resp.TotalCount)} files";
            HasActiveExtensionTruncation = true;
        }
        else
        {
            ActiveExtensionTruncatedText = string.Empty;
            HasActiveExtensionTruncation = false;
        }
    }

    public void LocateFileFromExtensionList(uint nodeIdx)
    {
        if (nodeIdx == EngineConstants.NoNode || CurrentSession is null)
        {
            return;
        }
        ZoomTreemapTo(nodeIdx, syncSelection: false);
        SelectNode(nodeIdx, expandInTree: true);
    }

    public void SelectNodeFromTree(uint nodeIdx, bool isDir)
    {
        SelectNode(nodeIdx, expandInTree: false);
        if (isDir && nodeIdx != EngineConstants.NoNode)
        {
            ZoomTreemapTo(nodeIdx, syncSelection: false);
        }
    }

    public void ZoomTreemapUp()
    {
        if (Breadcrumbs.Count >= 2)
        {
            uint parentIdx = Breadcrumbs[Breadcrumbs.Count - 2].NodeIdx;
            ZoomTreemapTo(parentIdx);
        }
        else
        {
            ZoomTreemapTo(EngineConstants.NoNode);
        }
    }

    public void ReturnToOverview()
    {
        CloseCurrentSession();
        Banner.RefreshSavedSessions();
    }

    public void ZoomTreemapTo(uint nodeIdx, bool syncSelection = true)
    {
        EngineSessionSafeHandle? session = CurrentSession;
        if (session is null)
        {
            return;
        }
        if (session.SetTreemapZoomRoot(nodeIdx))
        {
            RefreshBreadcrumbs(session);
            uint resolvedZoomRoot = Breadcrumbs.Count > 0 ? Breadcrumbs[Breadcrumbs.Count - 1].NodeIdx : 0;
            if (syncSelection)
            {
                SelectNode(resolvedZoomRoot, expandInTree: true);
            }
            ZoomRootChanged?.Invoke(resolvedZoomRoot);
        }
    }

    public void ExcludeNodeLive(uint nodeIdx)
    {
        EngineSessionSafeHandle? session = CurrentSession;
        if (session is null)
        {
            return;
        }
        if (Exclusions.ExcludeNodeLive(session, nodeIdx))
        {
            if (SelectedNodeIdx == nodeIdx)
            {
                SelectedNodeIdx = EngineConstants.NoNode;
            }
            PollTelemetryTick(forceTreeRefresh: true);
            if (IsExtensionDrilldownOpen) RefreshActiveExtensionDrilldown();
        }
    }

    public void ExcludeFolderNameLive(string folderName)
    {
        if (string.IsNullOrWhiteSpace(folderName))
        {
            return;
        }
        if (Exclusions.AddRule(CurrentSession, folderName, EngineConstants.ExclusionKindFolderName))
        {
            PollTelemetryTick(forceTreeRefresh: true);
            if (IsExtensionDrilldownOpen) RefreshActiveExtensionDrilldown();
        }
    }

    public void AddExclusionRule(string pattern, uint ruleKind)
    {
        if (Exclusions.AddRule(CurrentSession, pattern, ruleKind))
        {
            PollTelemetryTick(forceTreeRefresh: true);
            if (IsExtensionDrilldownOpen) RefreshActiveExtensionDrilldown();
        }
    }

    public void RemoveExclusionRule(ExclusionRuleViewItem item)
    {
        if (Exclusions.RemoveRule(CurrentSession, item))
        {
            PollTelemetryTick(forceTreeRefresh: true);
            if (IsExtensionDrilldownOpen) RefreshActiveExtensionDrilldown();
        }
    }

    public bool MarkNodeDeleted(uint nodeIdx)
    {
        EngineSessionSafeHandle? session = CurrentSession;
        if (session is null)
        {
            return false;
        }
        if (session.MarkNodeDeleted(nodeIdx))
        {
            if (SelectedNodeIdx == nodeIdx)
            {
                SelectedNodeIdx = EngineConstants.NoNode;
            }
            PollTelemetryTick(forceTreeRefresh: true);
            if (IsExtensionDrilldownOpen) RefreshActiveExtensionDrilldown();
            return true;
        }
        return false;
    }

    public bool RelaunchElevated(nint ownerHwnd)
    {
        EngineSessionSafeHandle? session = CurrentSession;
        if (session is not null)
        {
            CloseCurrentSession();
        }
        bool launched = ShellHelpers.TryRelaunchElevated(null, null, ownerHwnd);
        if (!launched)
        {
            Banner.RefreshSavedSessions();
        }
        return launched;
    }

    public void PollTelemetryTick(bool forceTreeRefresh = false)
    {
        EngineSessionSafeHandle? session = CurrentSession;
        if (session is null)
        {
            return;
        }

        if (!session.TryGetTelemetry(out VsTelemetrySnapshot snap))
        {
            return;
        }

        CurrentSessionState = snap.session_state;
        IsElevatedAdmin = snap.is_elevated_admin != 0;
        AdminBadgeText = IsElevatedAdmin ? "Administrator" : "Standard Mode";
        ShowElevateButton = !IsElevatedAdmin;

        string engineName = snap.active_engine == EngineConstants.ActiveEngineRawMft
            ? "NTFS Raw $MFT"
            : "Win11 Directory Engine";
        string stateLabel = snap.session_state switch
        {
            EngineConstants.SessionStateScanning => "Scanning",
            EngineConstants.SessionStatePausedClean => "Paused",
            EngineConstants.SessionStateCompleted => "Completed",
            EngineConstants.SessionStateError => "Error",
            _ => "Idle"
        };

        EngineStatusText = $"{engineName} • {stateLabel}";
        ThroughputText = $"{ShellHelpers.FormatCount(snap.throughput_files_per_sec)} files/s";
        ScannedCountText = $"{ShellHelpers.FormatCount(snap.scanned_files)} files • {ShellHelpers.FormatCount(snap.scanned_dirs)} folders";
        CapacitySummaryText = $"{ShellHelpers.FormatBytes(snap.total_allocated_bytes)} on disk ({ShellHelpers.FormatBytes(snap.total_logical_bytes)} logical)";
        ExcludedSummaryText = $"Excluded: {ShellHelpers.FormatBytes(snap.excluded_bytes)}";
        HasExcludedBytes = snap.excluded_bytes > 0;

        IsScanActive = snap.session_state == EngineConstants.SessionStateScanning;
        ScanProgressPercent = snap.progress_permille / 10.0;
        IsScanProgressIndeterminate = IsScanActive && snap.progress_permille == 0;

        UpdateScanActionState();

        bool stateChanged = snap.session_state != _lastObservedState;
        bool transitionedToCompleted = snap.session_state == EngineConstants.SessionStateCompleted &&
                                       _lastObservedState != EngineConstants.SessionStateCompleted;
        if (transitionedToCompleted)
        {
            SessionSavedText = "Session completed & saved";
        }
        else if (snap.session_state == EngineConstants.SessionStateScanning)
        {
            SessionSavedText = "Auto-saving .vsp (5s)";
        }
        _lastObservedState = snap.session_state;

        int warn = session.GetLastWarningCode();
        if (warn != EngineConstants.WarnOk && warn != _lastWarningSeen)
        {
            _lastWarningSeen = warn;
            Banner.UpdateWarning(warn, GetEffectiveSessionPath());
        }

        if (forceTreeRefresh || stateChanged || snap.ui_tree_generation != _lastUiGeneration)
        {
            _lastUiGeneration = snap.ui_tree_generation;
            TotalVisibleRows = session.TreeSetSort(SortColumn, SortDescending);
            Exclusions.RefreshFromSession(session, snap.excluded_bytes);
            RefreshBreadcrumbs(session);
            RefreshExtensionStats(session, snap.total_allocated_bytes);
            TreeStateChanged?.Invoke();
            if (transitionedToCompleted && IsExtensionDrilldownOpen)
            {
                RefreshActiveExtensionDrilldown();
            }
        }
        else
        {
            _lastExtPollTick++;
            if ((_lastExtPollTick % 10 == 0 && snap.session_state == EngineConstants.SessionStateScanning) ||
                (ExtensionStats.Count == 0 && snap.scanned_files > 0))
            {
                RefreshExtensionStats(session, snap.total_allocated_bytes);
            }
        }
    }

    public void HibernateAndClose()
    {
        CloseCurrentSession();
    }

    public void Dispose()
    {
        if (!_disposed)
        {
            _disposed = true;
            CloseCurrentSession();
        }
    }

    private void AttachNewSession(EngineSessionSafeHandle newSession)
    {
        lock (_sessionGate)
        {
            _session?.Dispose();
            _session = newSession;
        }
        _lastUiGeneration = ulong.MaxValue;
        _lastObservedState = EngineConstants.SessionStateIdle;
        _lastWarningSeen = EngineConstants.WarnOk;
        SelectedNodeIdx = EngineConstants.NoNode;
        HoveredNodeIdx = EngineConstants.NoNode;

        string? rootPath = newSession.GetNodeFullPath(0);
        if (!string.IsNullOrWhiteSpace(rootPath))
        {
            ActiveSessionTargetPath = rootPath;
            SetCustomTargetFolder(rootPath);
        }
        else
        {
            ActiveSessionTargetPath = CurrentTargetPath;
        }

        HasActiveSession = true;
        UpdateScanActionState();
        SelectedNodeSummaryText = string.Empty;
        CloseExtensionDrilldown();
        SessionReplaced?.Invoke();
        PollTelemetryTick(forceTreeRefresh: true);
    }

    private void CloseCurrentSession()
    {
        EngineSessionSafeHandle? old;
        lock (_sessionGate)
        {
            old = _session;
            _session = null;
        }
        old?.Dispose();

        CloseExtensionDrilldown();
        HasActiveSession = false;
        ActiveSessionTargetPath = string.Empty;
        HasExtensionStats = false;
        IsTreemapZoomed = false;
        HasExcludedBytes = false;
        IsScanActive = false;
        CurrentSessionState = EngineConstants.SessionStateIdle;
        UpdateScanActionState();
        EngineStatusText = "Ready";
        ThroughputText = "0 files/s";
        ScannedCountText = "0 files • 0 folders";
        CapacitySummaryText = "0 B on disk";
        ExcludedSummaryText = "Excluded: 0 B";
        SessionSavedText = "Idle";
        SelectedNodeSummaryText = string.Empty;
        TotalVisibleRows = 0;
        ExtensionStats.Clear();
        Breadcrumbs.Clear();
    }

    private void RefreshBreadcrumbs(EngineSessionSafeHandle session)
    {
        uint[] chain = session.GetTreemapBreadcrumbs();
        Breadcrumbs.Clear();
        for (int i = 0; i < chain.Length; i++)
        {
            uint idx = chain[i];
            string label = idx.ToString();
            if (session.TryGetNodeDetails(idx, out TreeRowData details) && !string.IsNullOrWhiteSpace(details.Name))
            {
                label = details.Name;
            }
            Breadcrumbs.Add(new BreadcrumbNodeItem
            {
                NodeIdx = idx,
                Label = label,
                ShowSeparator = i < chain.Length - 1
            });
        }
        IsTreemapZoomed = chain.Length > 1;
    }

    private void RefreshExtensionStats(EngineSessionSafeHandle session, ulong totalAllocatedBytes)
    {
        List<ExtensionStatDto> raw = session.GetExtensionStats(24);
        ulong denom = totalAllocatedBytes;
        if (denom == 0)
        {
            foreach (ExtensionStatDto s in raw)
            {
                denom += s.TotalAllocatedBytes;
            }
        }

        var nextIds = new HashSet<ushort>(raw.Count);
        foreach (ExtensionStatDto s in raw)
        {
            nextIds.Add(s.ExtId);
        }

        for (int i = ExtensionStats.Count - 1; i >= 0; i--)
        {
            if (!nextIds.Contains(ExtensionStats[i].ExtId))
            {
                ExtensionStats.RemoveAt(i);
            }
        }

        for (int targetIdx = 0; targetIdx < raw.Count; targetIdx++)
        {
            ExtensionStatDto s = raw[targetIdx];
            double pct = denom > 0 ? (s.TotalAllocatedBytes * 100.0) / denom : 0.0;
            double clampedPct = Math.Clamp(pct, 0.0, 100.0);
            string sizeStr = ShellHelpers.FormatBytes(s.TotalAllocatedBytes);
            string pctStr = $"{pct:F1}%";
            string countStr = $"{ShellHelpers.FormatCount(s.FileCount)} files";

            byte r = (byte)((s.ColorRgba >> 24) & 0xFF);
            byte g = (byte)((s.ColorRgba >> 16) & 0xFF);
            byte b = (byte)((s.ColorRgba >> 8) & 0xFF);
            byte a = (byte)(s.ColorRgba & 0xFF);
            if (a == 0) a = 255;
            Color col = Color.FromArgb(a, r, g, b);

            int existingIdx = -1;
            for (int j = 0; j < ExtensionStats.Count; j++)
            {
                if (ExtensionStats[j].ExtId == s.ExtId)
                {
                    existingIdx = j;
                    break;
                }
            }

            if (existingIdx >= 0)
            {
                if (existingIdx != targetIdx)
                {
                    ExtensionStats.Move(existingIdx, targetIdx);
                }
                ExtensionStatViewItem item = ExtensionStats[targetIdx];
                item.TotalAllocatedBytes = s.TotalAllocatedBytes;
                item.FileCount = s.FileCount;
                item.SizeText = sizeStr;
                item.PercentText = pctStr;
                item.CountText = countStr;
                item.PercentValue = clampedPct;
                if (item.SwatchBrush.Color != col)
                {
                    item.SwatchBrush = new SolidColorBrush(col);
                }
            }
            else
            {
                ExtensionStats.Insert(targetIdx, new ExtensionStatViewItem
                {
                    ExtId = s.ExtId,
                    ExtName = s.ExtName,
                    TotalAllocatedBytes = s.TotalAllocatedBytes,
                    FileCount = s.FileCount,
                    SizeText = sizeStr,
                    PercentText = pctStr,
                    CountText = countStr,
                    PercentValue = clampedPct,
                    SwatchBrush = new SolidColorBrush(col)
                });
            }
        }
        HasExtensionStats = ExtensionStats.Count > 0;
    }

    private string GetEffectiveSessionPath() =>
        !string.IsNullOrWhiteSpace(ActiveSessionTargetPath) ? ActiveSessionTargetPath : CurrentTargetPath;

    private void UpdateScanActionState()
    {
        if (!HasActiveSession || CurrentSession is null)
        {
            PrimaryScanActionText = "Scan";
            IsPrimaryActionPause = false;
            PrimaryScanToolTip = string.IsNullOrWhiteSpace(CurrentTargetPath)
                ? "Start scanning selected target"
                : $"Scan {CurrentTargetPath}";
            CanPauseOrResume = true;
            CanStopScan = false;
            StopScanToolTip = "Stop scan and save current checkpoint";
            CanRefreshDelta = false;
            return;
        }

        bool isDifferentTarget = IsSelectedTargetDifferentFromActiveSession;
        bool isActiveScanOrPaused = CurrentSessionState == EngineConstants.SessionStateScanning ||
                                    CurrentSessionState == EngineConstants.SessionStatePausedClean;

        if (isDifferentTarget)
        {
            PrimaryScanActionText = "Scan";
            IsPrimaryActionPause = false;
            PrimaryScanToolTip = $"Scan {CurrentTargetPath}";
        }
        else
        {
            PrimaryScanActionText = CurrentSessionState switch
            {
                EngineConstants.SessionStateScanning => "Pause",
                EngineConstants.SessionStatePausedClean => "Resume",
                _ => "Rescan"
            };
            IsPrimaryActionPause = CurrentSessionState == EngineConstants.SessionStateScanning;
            PrimaryScanToolTip = CurrentSessionState switch
            {
                EngineConstants.SessionStateScanning => $"Pause scan on {ActiveSessionTargetPath}",
                EngineConstants.SessionStatePausedClean => $"Resume scan on {ActiveSessionTargetPath}",
                _ => string.IsNullOrWhiteSpace(ActiveSessionTargetPath)
                    ? "Rescan target"
                    : $"Rescan {ActiveSessionTargetPath}"
            };
        }

        CanPauseOrResume = true;
        CanStopScan = isActiveScanOrPaused;
        StopScanToolTip = isDifferentTarget && isActiveScanOrPaused && !string.IsNullOrWhiteSpace(ActiveSessionTargetPath)
            ? $"Stop scan on {ActiveSessionTargetPath} and save current checkpoint"
            : "Stop scan and save current checkpoint";
        CanRefreshDelta = CurrentSessionState != EngineConstants.SessionStateScanning;
    }

    private static string NormalizePathForComparison(string? path)
    {
        if (string.IsNullOrWhiteSpace(path))
        {
            return string.Empty;
        }
        string trimmed = path.Trim();
        if (trimmed.StartsWith(@"\\?\", StringComparison.Ordinal))
        {
            trimmed = trimmed[4..];
        }
        trimmed = trimmed.Replace('/', '\\');
        while (trimmed.Length > 3 && trimmed.EndsWith('\\'))
        {
            trimmed = trimmed[..^1];
        }
        if (trimmed.Length == 2 && trimmed[1] == ':')
        {
            trimmed += "\\";
        }
        return trimmed;
    }

    private static bool PathsEqual(string? a, string? b)
    {
        string na = NormalizePathForComparison(a);
        string nb = NormalizePathForComparison(b);
        return na.Length > 0 && nb.Length > 0 && string.Equals(na, nb, StringComparison.OrdinalIgnoreCase);
    }
}
