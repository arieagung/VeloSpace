using System.ComponentModel;
using Microsoft.UI;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using VeloSpace.App.Interop;
using VeloSpace.App.ViewModels;
using Windows.Graphics;
using Windows.Storage.Pickers;
using Windows.UI;
using WinRT.Interop;

namespace VeloSpace.App.Views;

internal sealed partial class MainWindow : Window
{
    private static readonly SolidColorBrush DotScanningBrush = new(Color.FromArgb(255, 16, 185, 129));
    private static readonly SolidColorBrush DotPausedBrush = new(Color.FromArgb(255, 245, 158, 11));
    private static readonly SolidColorBrush DotCompletedBrush = new(Color.FromArgb(255, 56, 189, 248));
    private static readonly SolidColorBrush DotErrorBrush = new(Color.FromArgb(255, 239, 68, 68));
    private static readonly SolidColorBrush DotIdleBrush = new(Color.FromArgb(255, 128, 134, 145));

    private readonly MainWorkspaceViewModel _vm = new();
    private readonly DispatcherQueueTimer _telemetryTimer;
    private readonly nint _hwnd;
    private readonly AppWindow _appWindow;
    private readonly string? _startupScanPath;
    private readonly string? _startupElevatedResumeVsp;
    private nint _hIconSmall;
    private nint _hIconBig;
    private RectInt32 _lastRestoredBounds;
    private bool _isRestoringPlacement;
    private bool _startupExecuted;
    private bool _suppressVolumeSelection;

    public MainWorkspaceViewModel ViewModel => _vm;

    public MainWindow(string? startupScanPath = null, string? startupElevatedResumeVsp = null)
    {
        _startupScanPath = startupScanPath;
        _startupElevatedResumeVsp = startupElevatedResumeVsp;

        InitializeComponent();

        _hwnd = WindowNative.GetWindowHandle(this);
        var windowId = Win32Interop.GetWindowIdFromWindow(_hwnd);
        _appWindow = AppWindow.GetFromWindowId(windowId);

        ExtendsContentIntoTitleBar = true;
        SetTitleBar(AppTitleBar);
        ConfigureWindowAndTitleBar();

        RootGrid.ActualThemeChanged += (_, _) =>
        {
            ApplyTitleBarThemeColors();
            SyncPrivilegeBindings();
            SyncStatusBarBindings();
        };

        VerticalPaneSplitter.DragDelta += OnVerticalSplitterDragDelta;
        HorizontalPaneSplitter.DragDelta += OnHorizontalSplitterDragDelta;

        TreeGridControl.AttachViewModel(_vm, _hwnd);
        TreemapHost.AttachViewModel(_vm, _hwnd);
        ExclusionsFlyoutControl.AttachViewModel(_vm, _hwnd);

        DriveCardsRepeater.ItemsSource = _vm.VolumeTargets;
        ExtensionRepeater.ItemsSource = _vm.ExtensionStats;
        ExtensionFilesListView.ItemsSource = _vm.ActiveExtensionFiles;
        BreadcrumbRepeater.ItemsSource = _vm.Breadcrumbs;

        _suppressVolumeSelection = true;
        VolumeComboBox.ItemsSource = _vm.VolumeTargets;
        VolumeComboBox.SelectedItem = _vm.SelectedVolumeTarget;
        _suppressVolumeSelection = false;

        _vm.PropertyChanged += OnViewModelPropertyChanged;
        _vm.Banner.PropertyChanged += OnBannerPropertyChanged;
        _vm.Exclusions.PropertyChanged += OnExclusionsPropertyChanged;

        SyncAllBindings();

        _telemetryTimer = DispatcherQueue.CreateTimer();
        _telemetryTimer.Interval = TimeSpan.FromMilliseconds(33); // ~30 Hz UI telemetry & viewport tick
        _telemetryTimer.Tick += OnTelemetryTimerTick;
        _telemetryTimer.Start();

        _appWindow.Changed += OnAppWindowChanged;
        Activated += OnWindowActivated;
        Closed += OnWindowClosed;
    }

    private void ConfigureWindowAndTitleBar()
    {
        (RectInt32 initialBounds, bool shouldMaximize) = WindowPlacementStore.ComputeInitialPlacement(_appWindow, _hwnd);
        _lastRestoredBounds = initialBounds;

        _isRestoringPlacement = true;
        try
        {
            _appWindow.MoveAndResize(initialBounds);
            if (shouldMaximize && _appWindow.Presenter is OverlappedPresenter presenter)
            {
                presenter.Maximize();
            }
        }
        finally
        {
            _isRestoringPlacement = false;
        }

        string icoPath = Path.Combine(AppContext.BaseDirectory, "Assets", "VeloSpace.ico");
        (_hIconSmall, _hIconBig) = ShellHelpers.LoadWindowIcons(icoPath);
        ApplyNativeWindowIcons(icoPath);

        if (AppWindowTitleBar.IsCustomizationSupported())
        {
            AppWindowTitleBar tb = _appWindow.TitleBar;
            tb.ExtendsContentIntoTitleBar = true;
            tb.PreferredHeightOption = TitleBarHeightOption.Standard;
            ApplyTitleBarThemeColors();

            if (tb.RightInset > 0)
            {
                double scale = RootGrid.XamlRoot?.RasterizationScale ?? 1.0;
                double rightDip = Math.Max(138.0, (tb.RightInset / Math.Max(1.0, scale)) + 10.0);
                AppTitleBar.Padding = new Thickness(12, 0, rightDip, 0);
            }
        }
    }

    private void ApplyNativeWindowIcons(string? icoPath = null)
    {
        if (_hIconBig != 0)
        {
            IconId bigId = Win32Interop.GetIconIdFromIcon(_hIconBig);
            _appWindow.SetIcon(bigId);
            _appWindow.SetTaskbarIcon(bigId);
        }
        else if (!string.IsNullOrWhiteSpace(icoPath) && File.Exists(icoPath))
        {
            _appWindow.SetIcon(icoPath);
            _appWindow.SetTaskbarIcon(icoPath);
        }

        if (_hIconSmall != 0)
        {
            _appWindow.SetTitleBarIcon(Win32Interop.GetIconIdFromIcon(_hIconSmall));
        }

        ShellHelpers.ApplyWindowIcons(_hwnd, _hIconSmall, _hIconBig);
    }

    private void ApplyTitleBarThemeColors()
    {
        if (!AppWindowTitleBar.IsCustomizationSupported())
        {
            return;
        }

        bool isLight = RootGrid.ActualTheme == ElementTheme.Light;
        AppWindowTitleBar tb = _appWindow.TitleBar;
        tb.ButtonBackgroundColor = Colors.Transparent;
        tb.ButtonInactiveBackgroundColor = Colors.Transparent;

        if (isLight)
        {
            tb.ButtonForegroundColor = Color.FromArgb(255, 24, 24, 27);
            tb.ButtonHoverForegroundColor = Colors.Black;
            tb.ButtonHoverBackgroundColor = Color.FromArgb(16, 0, 0, 0);
            tb.ButtonPressedForegroundColor = Colors.Black;
            tb.ButtonPressedBackgroundColor = Color.FromArgb(28, 0, 0, 0);
            tb.ButtonInactiveForegroundColor = Color.FromArgb(255, 140, 144, 152);
        }
        else
        {
            tb.ButtonForegroundColor = Color.FromArgb(255, 240, 242, 245);
            tb.ButtonHoverForegroundColor = Colors.White;
            tb.ButtonHoverBackgroundColor = Color.FromArgb(22, 255, 255, 255);
            tb.ButtonPressedForegroundColor = Colors.White;
            tb.ButtonPressedBackgroundColor = Color.FromArgb(34, 255, 255, 255);
            tb.ButtonInactiveForegroundColor = Color.FromArgb(255, 128, 134, 145);
        }
    }

    private void OnVerticalSplitterDragDelta(double deltaX)
    {
        double currentWidth = ExtensionPaneColumn.ActualWidth;
        double maxAllowed = Math.Max(240.0, Math.Min(760.0, TopPanesGrid.ActualWidth - 420.0));
        double nextWidth = Math.Clamp(currentWidth - deltaX, 210.0, maxAllowed);
        ExtensionPaneColumn.Width = new GridLength(nextWidth, GridUnitType.Pixel);
    }

    private void OnHorizontalSplitterDragDelta(double deltaY)
    {
        double totalH = WorkspaceSplitGrid.ActualHeight - 5.0;
        if (totalH <= 320.0)
        {
            return;
        }
        double newTop = Math.Clamp(TopWorkspaceRow.ActualHeight + deltaY, 160.0, totalH - 140.0);
        double newBottom = Math.Max(140.0, totalH - newTop);
        TopWorkspaceRow.Height = new GridLength(newTop, GridUnitType.Star);
        BottomWorkspaceRow.Height = new GridLength(newBottom, GridUnitType.Star);
    }

    private void OnWindowActivated(object sender, WindowActivatedEventArgs args)
    {
        ApplyTitleBarThemeColors();

        if (_startupExecuted)
        {
            return;
        }
        _startupExecuted = true;
        ApplyNativeWindowIcons();

        if (!string.IsNullOrWhiteSpace(_startupElevatedResumeVsp) && File.Exists(_startupElevatedResumeVsp))
        {
            _ = _vm.ResumeSavedSession(_startupElevatedResumeVsp, applyUsnSync: true);
        }
        else if (!string.IsNullOrWhiteSpace(_startupScanPath))
        {
            _vm.SetCustomTargetFolder(_startupScanPath);
            _suppressVolumeSelection = true;
            VolumeComboBox.SelectedItem = _vm.SelectedVolumeTarget;
            _suppressVolumeSelection = false;
            _ = _vm.StartNewScan(_startupScanPath);
        }
    }

    private void OnAppWindowChanged(AppWindow sender, AppWindowChangedEventArgs args)
    {
        if (_isRestoringPlacement || (!args.DidSizeChange && !args.DidPositionChange))
        {
            return;
        }

        if (sender.Presenter is OverlappedPresenter presenter &&
            presenter.State == OverlappedPresenterState.Restored &&
            sender.Size.Width >= 320 &&
            sender.Size.Height >= 240)
        {
            _lastRestoredBounds = new RectInt32(
                sender.Position.X,
                sender.Position.Y,
                sender.Size.Width,
                sender.Size.Height);
        }
    }

    private void OnWindowClosed(object sender, WindowEventArgs args)
    {
        bool isMaximized = _appWindow.Presenter is OverlappedPresenter presenter &&
                           presenter.State == OverlappedPresenterState.Maximized;
        if (!isMaximized &&
            _appWindow.Presenter is OverlappedPresenter p &&
            p.State == OverlappedPresenterState.Restored &&
            _appWindow.Size.Width >= 320 &&
            _appWindow.Size.Height >= 240)
        {
            _lastRestoredBounds = new RectInt32(
                _appWindow.Position.X,
                _appWindow.Position.Y,
                _appWindow.Size.Width,
                _appWindow.Size.Height);
        }
        WindowPlacementStore.Save(_lastRestoredBounds, isMaximized);

        _appWindow.Changed -= OnAppWindowChanged;
        _telemetryTimer.Stop();
        _vm.HibernateAndClose();
        _vm.Dispose();
        ShellHelpers.DestroyWindowIcon(_hIconSmall);
        ShellHelpers.DestroyWindowIcon(_hIconBig);
        _hIconSmall = 0;
        _hIconBig = 0;
    }

    private void OnTelemetryTimerTick(DispatcherQueueTimer sender, object args)
    {
        _vm.PollTelemetryTick();
    }

    private void OnViewModelPropertyChanged(object? sender, PropertyChangedEventArgs e)
    {
        switch (e.PropertyName)
        {
            case nameof(MainWorkspaceViewModel.AdminBadgeText):
            case nameof(MainWorkspaceViewModel.IsElevatedAdmin):
            case nameof(MainWorkspaceViewModel.ShowElevateButton):
                SyncPrivilegeBindings();
                break;

            case nameof(MainWorkspaceViewModel.SelectedVolumeTarget):
                if (!_suppressVolumeSelection && !ReferenceEquals(VolumeComboBox.SelectedItem, _vm.SelectedVolumeTarget))
                {
                    _suppressVolumeSelection = true;
                    VolumeComboBox.SelectedItem = _vm.SelectedVolumeTarget;
                    _suppressVolumeSelection = false;
                }
                SyncCommandBarBindings();
                break;

            case nameof(MainWorkspaceViewModel.PrimaryScanActionText):
            case nameof(MainWorkspaceViewModel.IsPrimaryActionPause):
            case nameof(MainWorkspaceViewModel.PrimaryScanToolTip):
            case nameof(MainWorkspaceViewModel.CurrentSessionState):
            case nameof(MainWorkspaceViewModel.CanStopScan):
            case nameof(MainWorkspaceViewModel.StopScanToolTip):
            case nameof(MainWorkspaceViewModel.CanRefreshDelta):
            case nameof(MainWorkspaceViewModel.HasActiveSession):
            case nameof(MainWorkspaceViewModel.CurrentTargetPath):
            case nameof(MainWorkspaceViewModel.ActiveSessionTargetPath):
                SyncCommandBarBindings();
                SyncWorkspaceModeBindings();
                break;

            case nameof(MainWorkspaceViewModel.HasExtensionStats):
            case nameof(MainWorkspaceViewModel.IsTreemapZoomed):
            case nameof(MainWorkspaceViewModel.SelectedNodeSummaryText):
                SyncWorkspaceModeBindings();
                break;

            case nameof(MainWorkspaceViewModel.IsExtensionDrilldownOpen):
            case nameof(MainWorkspaceViewModel.ActiveExtensionName):
            case nameof(MainWorkspaceViewModel.ActiveExtensionSummaryText):
            case nameof(MainWorkspaceViewModel.ActiveExtensionTruncatedText):
            case nameof(MainWorkspaceViewModel.HasActiveExtensionTruncation):
            case nameof(MainWorkspaceViewModel.ActiveExtensionSwatchBrush):
                SyncExtensionPaneBindings();
                break;

            case nameof(MainWorkspaceViewModel.IsScanActive):
            case nameof(MainWorkspaceViewModel.IsScanProgressIndeterminate):
            case nameof(MainWorkspaceViewModel.ScanProgressPercent):
                SyncProgressBindings();
                break;

            case nameof(MainWorkspaceViewModel.EngineStatusText):
            case nameof(MainWorkspaceViewModel.ThroughputText):
            case nameof(MainWorkspaceViewModel.ScannedCountText):
            case nameof(MainWorkspaceViewModel.CapacitySummaryText):
            case nameof(MainWorkspaceViewModel.ExcludedSummaryText):
            case nameof(MainWorkspaceViewModel.HasExcludedBytes):
            case nameof(MainWorkspaceViewModel.SessionSavedText):
                SyncStatusBarBindings();
                break;

            default:
                SyncAllBindings();
                break;
        }
    }

    private void OnBannerPropertyChanged(object? sender, PropertyChangedEventArgs e)
    {
        SyncBannerBindings();
    }

    private void OnExclusionsPropertyChanged(object? sender, PropertyChangedEventArgs e)
    {
        ExclusionsButtonText.Text = _vm.Exclusions.ButtonLabel;
    }

    private void SyncAllBindings()
    {
        SyncPrivilegeBindings();
        SyncCommandBarBindings();
        SyncWorkspaceModeBindings();
        SyncProgressBindings();
        ExclusionsButtonText.Text = _vm.Exclusions.ButtonLabel;
        SyncStatusBarBindings();
        SyncBannerBindings();
    }

    private void SyncPrivilegeBindings()
    {
        bool admin = _vm.IsElevatedAdmin;
        bool isLight = RootGrid.ActualTheme == ElementTheme.Light;

        AdminStatusText.Text = _vm.AdminBadgeText;
        if (admin)
        {
            AdminStatusPill.Background = new SolidColorBrush(isLight
                ? Color.FromArgb(26, 16, 185, 129)
                : Color.FromArgb(36, 16, 185, 129));
            AdminStatusPill.BorderBrush = new SolidColorBrush(isLight
                ? Color.FromArgb(90, 5, 150, 105)
                : Color.FromArgb(100, 52, 211, 153));
            var fg = new SolidColorBrush(isLight
                ? Color.FromArgb(255, 4, 120, 87)
                : Color.FromArgb(255, 110, 231, 183));
            AdminStatusText.Foreground = fg;
            AdminStatusIcon.Foreground = fg;
        }
        else
        {
            AdminStatusPill.Background = new SolidColorBrush(isLight
                ? Color.FromArgb(14, 0, 0, 0)
                : Color.FromArgb(20, 255, 255, 255));
            AdminStatusPill.BorderBrush = new SolidColorBrush(isLight
                ? Color.FromArgb(28, 0, 0, 0)
                : Color.FromArgb(34, 255, 255, 255));
            var fg = new SolidColorBrush(isLight
                ? Color.FromArgb(255, 95, 100, 110)
                : Color.FromArgb(255, 172, 179, 190));
            AdminStatusText.Foreground = fg;
            AdminStatusIcon.Foreground = fg;
        }

        Visibility elevateVis = _vm.ShowElevateButton ? Visibility.Visible : Visibility.Collapsed;
        ElevateButton.Visibility = elevateVis;
        OverviewElevateTip.Visibility = elevateVis;
    }

    private void SyncCommandBarBindings()
    {
        PrimaryScanLabel.Text = _vm.PrimaryScanActionText;
        PrimaryScanIcon.Glyph = _vm.IsPrimaryActionPause
            ? "\uE769"
            : "\uE768";
        ToolTipService.SetToolTip(PrimaryScanButton, _vm.PrimaryScanToolTip);
        StopScanButton.IsEnabled = _vm.CanStopScan;
        ToolTipService.SetToolTip(StopScanButton, _vm.StopScanToolTip);
        RefreshDeltaButton.IsEnabled = _vm.CanRefreshDelta;

        string titlePath = !string.IsNullOrWhiteSpace(_vm.ActiveSessionTargetPath)
            ? _vm.ActiveSessionTargetPath
            : _vm.CurrentTargetPath;
        TitleSubtitleText.Text = _vm.HasActiveSession && !string.IsNullOrWhiteSpace(titlePath)
            ? titlePath
            : "Disk Space Analyzer";
    }

    private void SyncWorkspaceModeBindings()
    {
        bool active = _vm.HasActiveSession;
        DrivesOverviewPanel.Visibility = active ? Visibility.Collapsed : Visibility.Visible;
        WorkspaceSplitGrid.IsHitTestVisible = active;
        WorkspaceSplitGrid.Opacity = active ? 1.0 : 0.0;

        ExtensionEmptyState.Visibility = _vm.HasExtensionStats ? Visibility.Collapsed : Visibility.Visible;
        SyncExtensionPaneBindings();

        ZoomUpButton.IsEnabled = active && _vm.IsTreemapZoomed;
        ZoomRootButton.IsEnabled = active && _vm.IsTreemapZoomed;
        SelectedNodeSummaryLabel.Text = _vm.SelectedNodeSummaryText;
    }

    private void SyncExtensionPaneBindings()
    {
        bool drilldown = _vm.IsExtensionDrilldownOpen;
        ExtensionListContainer.Visibility = drilldown ? Visibility.Collapsed : Visibility.Visible;
        ExtensionFilesContainer.Visibility = drilldown ? Visibility.Visible : Visibility.Collapsed;
        ActiveExtSwatch.Background = _vm.ActiveExtensionSwatchBrush;
        ActiveExtNameText.Text = _vm.ActiveExtensionName;
        ActiveExtSummaryText.Text = _vm.ActiveExtensionSummaryText;
        ExtensionFilesTruncatedBanner.Visibility = _vm.HasActiveExtensionTruncation
            ? Visibility.Visible
            : Visibility.Collapsed;
        ExtensionFilesTruncatedText.Text = _vm.ActiveExtensionTruncatedText;
        ExtensionFilesEmptyText.Visibility = drilldown && _vm.ActiveExtensionFiles.Count == 0
            ? Visibility.Visible
            : Visibility.Collapsed;
    }

    private void SyncProgressBindings()
    {
        ScanProgressBar.Visibility = _vm.IsScanActive ? Visibility.Visible : Visibility.Collapsed;
        ScanProgressBar.IsIndeterminate = _vm.IsScanProgressIndeterminate;
        ScanProgressBar.Value = _vm.ScanProgressPercent;
    }

    private void SyncStatusBarBindings()
    {
        bool isLight = RootGrid.ActualTheme == ElementTheme.Light;

        StatusStateDot.Fill = _vm.CurrentSessionState switch
        {
            EngineConstants.SessionStateScanning => DotScanningBrush,
            EngineConstants.SessionStatePausedClean => DotPausedBrush,
            EngineConstants.SessionStateCompleted => DotCompletedBrush,
            EngineConstants.SessionStateError => DotErrorBrush,
            _ => DotIdleBrush
        };

        StatusEngineText.Text = _vm.EngineStatusText;
        StatusThroughputText.Text = _vm.ThroughputText;
        StatusCountsText.Text = _vm.ScannedCountText;
        StatusCapacityText.Text = _vm.CapacitySummaryText;
        StatusExcludedText.Text = _vm.ExcludedSummaryText;
        StatusExcludedText.Foreground = _vm.HasExcludedBytes
            ? new SolidColorBrush(isLight
                ? Color.FromArgb(255, 180, 83, 9)
                : Color.FromArgb(255, 251, 191, 36))
            : new SolidColorBrush(isLight
                ? Color.FromArgb(255, 100, 105, 115)
                : Color.FromArgb(255, 160, 168, 180));
        StatusSessionText.Text = _vm.SessionSavedText;
    }

    private void SyncBannerBindings()
    {
        RecoveryBanner.Visibility = _vm.Banner.IsRecoveryBannerVisible
            ? Visibility.Visible
            : Visibility.Collapsed;
        RecoveryTitleText.Text = _vm.Banner.RecoveryTitle;
        RecoverySummaryText.Text = _vm.Banner.RecoverySummary;

        WarningInfoBar.IsOpen = _vm.Banner.IsWarningVisible;
        WarningInfoBar.Severity = _vm.Banner.WarningSeverity;
        WarningInfoBar.Title = _vm.Banner.WarningTitle;
        WarningInfoBar.Message = _vm.Banner.WarningMessage;
        UsnRescanButton.Visibility = _vm.Banner.IsUsnWrappedActionVisible
            ? Visibility.Visible
            : Visibility.Collapsed;
    }

    private void OnVolumeSelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (_suppressVolumeSelection) return;
        if (VolumeComboBox.SelectedItem is VolumeTargetItem item)
        {
            _vm.SelectedVolumeTarget = item;
        }
    }

    private void OnDriveCardClick(object sender, RoutedEventArgs e)
    {
        if (sender is Button btn && btn.Tag is string targetPath && !string.IsNullOrWhiteSpace(targetPath))
        {
            _vm.SetCustomTargetFolder(targetPath);
            _suppressVolumeSelection = true;
            VolumeComboBox.SelectedItem = _vm.SelectedVolumeTarget;
            _suppressVolumeSelection = false;
            _ = _vm.StartNewScan(targetPath);
        }
    }

    private async void OnBrowseFolderClick(object sender, RoutedEventArgs e)
    {
        var picker = new FolderPicker
        {
            SuggestedStartLocation = PickerLocationId.ComputerFolder
        };
        picker.FileTypeFilter.Add("*");
        InitializeWithWindow.Initialize(picker, _hwnd);

        Windows.Storage.StorageFolder? folder = await picker.PickSingleFolderAsync();
        if (folder is not null)
        {
            _vm.SetCustomTargetFolder(folder.Path);
            _suppressVolumeSelection = true;
            VolumeComboBox.SelectedItem = _vm.SelectedVolumeTarget;
            _suppressVolumeSelection = false;
            if (_vm.CurrentSessionState != EngineConstants.SessionStatePausedClean)
            {
                _ = _vm.StartNewScan(folder.Path);
            }
        }
    }

    private void OnPrimaryScanClick(object sender, RoutedEventArgs e)
    {
        _vm.ToggleStartPauseResume();
    }

    private void OnStopScanClick(object sender, RoutedEventArgs e)
    {
        _vm.StopScan();
    }

    private void OnRefreshDeltaClick(object sender, RoutedEventArgs e)
    {
        _vm.RefreshUsnDelta();
    }

    private void OnIoPriorityToggled(object sender, RoutedEventArgs e)
    {
        _vm.IoLowPriority = IoLowPriorityToggle.IsChecked == true;
    }

    private void OnElevateClick(object sender, RoutedEventArgs e)
    {
        if (_vm.RelaunchElevated(_hwnd))
        {
            Close();
        }
    }

    private void OnResumeSavedClick(object sender, RoutedEventArgs e)
    {
        string? vsp = _vm.Banner.ActiveVspPath;
        if (!string.IsNullOrWhiteSpace(vsp))
        {
            _ = _vm.ResumeSavedSession(vsp, applyUsnSync: true);
        }
    }

    private void OnInspectSavedClick(object sender, RoutedEventArgs e)
    {
        string? vsp = _vm.Banner.ActiveVspPath;
        if (!string.IsNullOrWhiteSpace(vsp))
        {
            _ = _vm.InspectSavedSession(vsp);
        }
    }

    private void OnDiscardSavedClick(object sender, RoutedEventArgs e)
    {
        string? vsp = _vm.Banner.ActiveVspPath;
        if (!string.IsNullOrWhiteSpace(vsp))
        {
            _vm.DiscardSavedSession(vsp);
        }
    }

    private void OnWarningInfoBarClosed(InfoBar sender, object args)
    {
        _vm.Banner.ClearWarning();
    }

    private void OnRescanFreshClick(object sender, RoutedEventArgs e)
    {
        string? target = string.IsNullOrWhiteSpace(_vm.ActiveSessionTargetPath)
            ? null
            : _vm.ActiveSessionTargetPath;
        _ = _vm.StartNewScan(target);
    }

    private void OnBreadcrumbClick(object sender, RoutedEventArgs e)
    {
        if (sender is Button btn && btn.Tag is uint nodeIdx)
        {
            _vm.ZoomTreemapTo(nodeIdx);
        }
    }

    private void OnZoomUpClick(object sender, RoutedEventArgs e)
    {
        _vm.ZoomTreemapUp();
    }

    private void OnResetZoomClick(object sender, RoutedEventArgs e)
    {
        _vm.ZoomTreemapTo(EngineConstants.NoNode);
    }

    private void OnExtensionItemClick(object sender, RoutedEventArgs e)
    {
        if (sender is FrameworkElement fe &&
            ((fe.Tag as ExtensionStatViewItem) ?? (fe.DataContext as ExtensionStatViewItem)) is ExtensionStatViewItem item)
        {
            _vm.OpenExtensionDrilldown(item);
            SyncExtensionPaneBindings();
        }
    }

    private void OnBackToExtensionsClick(object sender, RoutedEventArgs e)
    {
        _vm.CloseExtensionDrilldown();
        SyncExtensionPaneBindings();
    }

    private void OnRefreshExtensionFilesClick(object sender, RoutedEventArgs e)
    {
        _vm.RefreshActiveExtensionDrilldown();
        SyncExtensionPaneBindings();
    }

    private void OnExtensionFileItemClick(object sender, ItemClickEventArgs e)
    {
        if (e.ClickedItem is ExtensionFileViewItem fileItem)
        {
            _vm.LocateFileFromExtensionList(fileItem.NodeIdx);
        }
    }

    private void OnExtensionFileDoubleTapped(object sender, DoubleTappedRoutedEventArgs e)
    {
        if (sender is FrameworkElement fe &&
            ((fe.Tag as ExtensionFileViewItem) ?? (fe.DataContext as ExtensionFileViewItem)) is ExtensionFileViewItem fileItem)
        {
            ShellHelpers.OpenInExplorer(fileItem.FullPath);
            e.Handled = true;
        }
    }

    private void OnOpenExtensionFileInExplorerClick(object sender, RoutedEventArgs e)
    {
        if (sender is FrameworkElement fe &&
            ((fe.Tag as ExtensionFileViewItem) ?? (fe.DataContext as ExtensionFileViewItem)) is ExtensionFileViewItem fileItem)
        {
            ShellHelpers.OpenInExplorer(fileItem.FullPath);
        }
    }

    private void OnExtensionFileRightTapped(object sender, RightTappedRoutedEventArgs e)
    {
        if (sender is FrameworkElement fe &&
            ((fe.Tag as ExtensionFileViewItem) ?? (fe.DataContext as ExtensionFileViewItem)) is ExtensionFileViewItem fileItem)
        {
            EngineSessionSafeHandle? session = _vm.CurrentSession;
            if (session is null)
            {
                return;
            }
            _vm.LocateFileFromExtensionList(fileItem.NodeIdx);
            if (session.TryGetNodeDetails(fileItem.NodeIdx, out TreeRowData details))
            {
                MenuFlyout flyout = SystemDeleteGuardDialog.BuildNodeContextFlyout(_vm, details, RootGrid.XamlRoot, _hwnd);
                flyout.ShowAt(fe, e.GetPosition(fe));
                e.Handled = true;
            }
        }
    }
}
