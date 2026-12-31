using CommunityToolkit.Mvvm.ComponentModel;
using Microsoft.UI.Xaml.Controls;
using VeloSpace.App.Interop;

namespace VeloSpace.App.ViewModels;

internal sealed partial class SavedSessionBannerViewModel : ObservableObject
{
    private bool _isRecoveryBannerVisible;
    public bool IsRecoveryBannerVisible { get => _isRecoveryBannerVisible; set => SetProperty(ref _isRecoveryBannerVisible, value); }

    private string? _activeVspPath;
    public string? ActiveVspPath { get => _activeVspPath; set => SetProperty(ref _activeVspPath, value); }

    private string? _activeRootPath;
    public string? ActiveRootPath { get => _activeRootPath; set => SetProperty(ref _activeRootPath, value); }

    private string _recoveryTitle = "Incomplete Scan Session Detected";
    public string RecoveryTitle { get => _recoveryTitle; set => SetProperty(ref _recoveryTitle, value); }

    private string _recoverySummary = string.Empty;
    public string RecoverySummary { get => _recoverySummary; set => SetProperty(ref _recoverySummary, value); }

    private bool _isWarningVisible;
    public bool IsWarningVisible { get => _isWarningVisible; set => SetProperty(ref _isWarningVisible, value); }

    private InfoBarSeverity _warningSeverity = InfoBarSeverity.Informational;
    public InfoBarSeverity WarningSeverity { get => _warningSeverity; set => SetProperty(ref _warningSeverity, value); }

    private string _warningTitle = string.Empty;
    public string WarningTitle { get => _warningTitle; set => SetProperty(ref _warningTitle, value); }

    private string _warningMessage = string.Empty;
    public string WarningMessage { get => _warningMessage; set => SetProperty(ref _warningMessage, value); }

    private bool _isUsnWrappedActionVisible;
    public bool IsUsnWrappedActionVisible { get => _isUsnWrappedActionVisible; set => SetProperty(ref _isUsnWrappedActionVisible, value); }

    public void RefreshSavedSessions()
    {
        try
        {
            IReadOnlyList<SavedSessionInfoDto> sessions = EngineSessionSafeHandle.ListSavedSessions();
            SavedSessionInfoDto? incomplete = null;
            foreach (SavedSessionInfoDto s in sessions)
            {
                if (s.SessionState == EngineConstants.SessionStateScanning ||
                    s.SessionState == EngineConstants.SessionStatePausedClean)
                {
                    incomplete = s;
                    break;
                }
            }

            if (incomplete is null)
            {
                IsRecoveryBannerVisible = false;
                ActiveVspPath = null;
                ActiveRootPath = null;
                RecoverySummary = string.Empty;
                return;
            }

            ActiveVspPath = incomplete.VspPath;
            ActiveRootPath = incomplete.RootPath;
            double pct = incomplete.ProgressPermille / 10.0;
            string savedTime = ShellHelpers.FormatUnixMilliseconds(incomplete.LastSavedUnixMs);
            string stateLabel = incomplete.SessionState == EngineConstants.SessionStateScanning
                ? "Interrupted"
                : "Paused";

            RecoveryTitle = $"{stateLabel} session: {incomplete.RootPath}";
            RecoverySummary =
                $"{pct:F1}% mapped • {ShellHelpers.FormatCount(incomplete.ScannedFiles)} files • " +
                $"{ShellHelpers.FormatBytes(incomplete.TotalAllocatedBytes)} allocated • Saved {savedTime}";
            IsRecoveryBannerVisible = true;
        }
        catch
        {
            IsRecoveryBannerVisible = false;
        }
    }

    public void DismissRecoveryBanner()
    {
        IsRecoveryBannerVisible = false;
    }

    public void UpdateWarning(int warningCode, string? targetPath = null)
    {
        switch (warningCode)
        {
            case EngineConstants.WarnUsnWrapped:
                WarningSeverity = InfoBarSeverity.Warning;
                WarningTitle = "USN Change Journal Wrapped";
                WarningMessage =
                    "NTFS $UsnJrnl wrapped while this session was paused. File deltas since pause could not be fully reconciled. " +
                    "You can continue inspecting the resumed map or start a fresh rescan.";
                IsUsnWrappedActionVisible = true;
                IsWarningVisible = true;
                break;

            case EngineConstants.WarnEngineAFallback:
                WarningSeverity = InfoBarSeverity.Informational;
                WarningTitle = "Using Directory Traversal Engine (Engine B)";
                WarningMessage =
                    "Direct NTFS $MFT volume access requires elevated Administrator privileges. " +
                    "VeloSpace automatically fell back to high-speed NtQueryDirectoryFileEx traversal (<10 ms).";
                IsUsnWrappedActionVisible = false;
                IsWarningVisible = true;
                break;

            case EngineConstants.WarnVolumeOffline:
                WarningSeverity = InfoBarSeverity.Error;
                WarningTitle = "Target Volume Offline or Changed";
                WarningMessage = string.IsNullOrWhiteSpace(targetPath)
                    ? "The target volume for this saved session is currently offline or its serial number changed."
                    : $"Target '{targetPath}' is offline or its volume serial changed. Inspecting cached .vsp data.";
                IsUsnWrappedActionVisible = false;
                IsWarningVisible = true;
                break;

            default:
                IsWarningVisible = false;
                IsUsnWrappedActionVisible = false;
                break;
        }
    }

    public void ClearWarning()
    {
        IsWarningVisible = false;
        IsUsnWrappedActionVisible = false;
    }
}
