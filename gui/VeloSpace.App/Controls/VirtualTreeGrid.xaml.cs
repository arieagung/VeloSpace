using Microsoft.UI;
using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using VeloSpace.App.Interop;
using VeloSpace.App.ViewModels;
using VeloSpace.App.Views;
using Windows.System;
using Windows.UI;

namespace VeloSpace.App.Controls;

internal sealed partial class VirtualTreeGrid : UserControl
{
    private const double RowHeight = 26.0;
    private const int InitialPoolSize = 52;
    private const int MaxPoolSize = 104;

    private readonly List<RecycledRow> _rowPool = new(InitialPoolSize);
    private readonly Dictionary<uint, SolidColorBrush> _extBrushCache = new();
    private VsUiRowDto[] _dtoBuffer = new VsUiRowDto[MaxPoolSize];
    private TreeRowData[] _rowBuffer = new TreeRowData[MaxPoolSize];

    private MainWorkspaceViewModel? _vm;
    private nint _ownerHwnd;
    private uint _hoveredRowNodeIdx = EngineConstants.NoNode;

    private readonly SolidColorBrush _transparentBrush = new(Colors.Transparent);
    private readonly SolidColorBrush _selectedRowBrush = new();
    private readonly SolidColorBrush _hoverRowBrush = new();
    private readonly SolidColorBrush _zebraRowBrush = new();
    private readonly SolidColorBrush _accentPillBrush = new();
    private readonly SolidColorBrush _folderIconBrush = new();
    private readonly SolidColorBrush _chevronBrush = new();
    private readonly SolidColorBrush _primaryTextBrush = new();
    private readonly SolidColorBrush _secondaryTextBrush = new();
    private readonly SolidColorBrush _shareTrackBrush = new();
    private readonly SolidColorBrush _shareFillBrush = new();
    private readonly SolidColorBrush _systemBadgeBg = new();
    private readonly SolidColorBrush _systemBadgeFg = new();
    private readonly SolidColorBrush _cloudBadgeBg = new();
    private readonly SolidColorBrush _cloudBadgeFg = new();
    private readonly SolidColorBrush _linkBadgeBg = new();
    private readonly SolidColorBrush _linkBadgeFg = new();
    private readonly SolidColorBrush _scanDoneBg = new();
    private readonly SolidColorBrush _scanDoneFg = new();
    private readonly SolidColorBrush _scanRunBg = new();
    private readonly SolidColorBrush _scanRunFg = new();
    private readonly SolidColorBrush _scanQueuedBg = new();
    private readonly SolidColorBrush _scanQueuedFg = new();

    private sealed class RecycledRow
    {
        public required Grid Root { get; init; }
        public required Border SelectionPill { get; init; }
        public required Border IndentSpacer { get; init; }
        public required Button ChevronButton { get; init; }
        public required FontIcon ChevronIcon { get; init; }
        public required Border ColorSwatch { get; init; }
        public required FontIcon TypeIcon { get; init; }
        public required TextBlock NameText { get; init; }
        public required Border ScanStatusBadge { get; init; }
        public required FontIcon ScanStatusIcon { get; init; }
        public required TextBlock ScanStatusText { get; init; }
        public required Border SystemBadge { get; init; }
        public required Border CloudBadge { get; init; }
        public required Border LinkBadge { get; init; }
        public required TextBlock AllocatedText { get; init; }
        public required TextBlock LogicalText { get; init; }
        public required Border ShareFill { get; init; }
        public required TextBlock ShareText { get; init; }
        public required TextBlock FilesText { get; init; }
        public required TextBlock FoldersText { get; init; }
        public required TextBlock ModifiedText { get; init; }
        public uint FlatRowIndex { get; set; }
        public byte LastScanStatus { get; set; }
        public TreeRowData BoundData { get; set; }
    }

    public VirtualTreeGrid()
    {
        InitializeComponent();
        ApplyThemePalette(ActualTheme);
        EnsurePoolCapacity(InitialPoolSize);

        Loaded += (_, _) => ApplyThemePalette(ActualTheme);
        ActualThemeChanged += (_, _) =>
        {
            ApplyThemePalette(ActualTheme);
            UpdateSortHeaders();
            RefreshViewport();
        };
        KeyDown += OnGridKeyDown;
    }

    private void ApplyThemePalette(ElementTheme theme)
    {
        bool isLight = theme == ElementTheme.Light;

        _primaryTextBrush.Color = isLight
            ? Color.FromArgb(255, 24, 24, 27)
            : Color.FromArgb(255, 243, 244, 246);
        _secondaryTextBrush.Color = isLight
            ? Color.FromArgb(255, 95, 99, 108)
            : Color.FromArgb(255, 166, 173, 186);
        _chevronBrush.Color = isLight
            ? Color.FromArgb(255, 100, 105, 115)
            : Color.FromArgb(255, 160, 168, 180);
        _folderIconBrush.Color = isLight
            ? Color.FromArgb(255, 217, 119, 6)
            : Color.FromArgb(255, 252, 200, 61);

        _selectedRowBrush.Color = isLight
            ? Color.FromArgb(28, 0, 103, 192)
            : Color.FromArgb(40, 96, 205, 255);
        _hoverRowBrush.Color = isLight
            ? Color.FromArgb(14, 0, 0, 0)
            : Color.FromArgb(18, 255, 255, 255);
        _zebraRowBrush.Color = isLight
            ? Color.FromArgb(6, 0, 0, 0)
            : Color.FromArgb(8, 255, 255, 255);

        _accentPillBrush.Color = isLight
            ? Color.FromArgb(255, 0, 103, 192)
            : Color.FromArgb(255, 96, 205, 255);
        _shareTrackBrush.Color = isLight
            ? Color.FromArgb(24, 0, 0, 0)
            : Color.FromArgb(32, 255, 255, 255);
        _shareFillBrush.Color = isLight
            ? Color.FromArgb(220, 0, 103, 192)
            : Color.FromArgb(225, 76, 194, 255);

        _systemBadgeBg.Color = isLight
            ? Color.FromArgb(34, 217, 119, 6)
            : Color.FromArgb(44, 245, 158, 11);
        _systemBadgeFg.Color = isLight
            ? Color.FromArgb(255, 180, 83, 9)
            : Color.FromArgb(255, 252, 211, 77);

        _cloudBadgeBg.Color = isLight
            ? Color.FromArgb(28, 2, 132, 199)
            : Color.FromArgb(42, 56, 189, 248);
        _cloudBadgeFg.Color = isLight
            ? Color.FromArgb(255, 3, 105, 161)
            : Color.FromArgb(255, 125, 211, 252);

        _linkBadgeBg.Color = isLight
            ? Color.FromArgb(24, 100, 116, 139)
            : Color.FromArgb(38, 148, 163, 184);
        _linkBadgeFg.Color = isLight
            ? Color.FromArgb(255, 71, 85, 105)
            : Color.FromArgb(255, 203, 213, 225);

        _scanDoneBg.Color = isLight
            ? Color.FromArgb(28, 16, 185, 129)
            : Color.FromArgb(40, 16, 185, 129);
        _scanDoneFg.Color = isLight
            ? Color.FromArgb(255, 4, 120, 87)
            : Color.FromArgb(255, 52, 211, 153);

        _scanRunBg.Color = isLight
            ? Color.FromArgb(30, 0, 103, 192)
            : Color.FromArgb(46, 56, 189, 248);
        _scanRunFg.Color = isLight
            ? Color.FromArgb(255, 0, 90, 175)
            : Color.FromArgb(255, 125, 211, 252);

        _scanQueuedBg.Color = isLight
            ? Color.FromArgb(30, 217, 119, 6)
            : Color.FromArgb(42, 245, 158, 11);
        _scanQueuedFg.Color = isLight
            ? Color.FromArgb(255, 180, 83, 9)
            : Color.FromArgb(255, 251, 191, 36);
    }

    public void AttachViewModel(MainWorkspaceViewModel vm, nint ownerHwnd)
    {
        if (_vm is not null)
        {
            _vm.TreeStateChanged -= OnTreeStateChanged;
            _vm.SelectionChanged -= OnSelectionChanged;
            _vm.ScrollToNodeRequested -= OnScrollToNodeRequested;
            _vm.SessionReplaced -= OnSessionReplaced;
        }
        _vm = vm;
        _ownerHwnd = ownerHwnd;
        _vm.TreeStateChanged += OnTreeStateChanged;
        _vm.SelectionChanged += OnSelectionChanged;
        _vm.ScrollToNodeRequested += OnScrollToNodeRequested;
        _vm.SessionReplaced += OnSessionReplaced;
        UpdateSortHeaders();
        RefreshViewport();
    }

    private void OnSessionReplaced()
    {
        _hoveredRowNodeIdx = EngineConstants.NoNode;
        TreeScrollViewer.ChangeView(null, 0, null, disableAnimation: true);
        RefreshViewport();
    }

    private void OnTreeStateChanged()
    {
        UpdateSortHeaders();
        RefreshViewport();
    }

    private void OnSelectionChanged(uint selectedNodeIdx)
    {
        RefreshViewport();
    }

    private void OnScrollToNodeRequested(uint nodeIdx)
    {
        if (_vm is null || nodeIdx == EngineConstants.NoNode)
        {
            return;
        }
        EngineSessionSafeHandle? session = _vm.CurrentSession;
        if (session is null)
        {
            return;
        }
        int flatRow = session.TreeGetFlatRow(nodeIdx);
        if (flatRow < 0)
        {
            return;
        }

        uint totalRows = _vm.TotalVisibleRows;
        double targetHeight = totalRows * RowHeight;
        if (Math.Abs(ViewportCanvas.Height - targetHeight) > 0.5)
        {
            ViewportCanvas.Height = targetHeight;
        }

        double rowTop = flatRow * RowHeight;
        double rowBottom = rowTop + RowHeight;
        double viewportH = TreeScrollViewer.ViewportHeight;
        if (viewportH > 0)
        {
            if (rowTop < TreeScrollViewer.VerticalOffset ||
                rowBottom > TreeScrollViewer.VerticalOffset + viewportH)
            {
                double targetOffset = Math.Max(0.0, rowTop - Math.Max(0.0, (viewportH - RowHeight) * 0.35));
                TreeScrollViewer.ChangeView(null, targetOffset, null, disableAnimation: true);
            }
        }
        else
        {
            TreeScrollViewer.ChangeView(null, rowTop, null, disableAnimation: true);
        }
        RefreshViewport();
    }

    private void OnScrollViewChanged(object? sender, ScrollViewerViewChangedEventArgs e)
    {
        RefreshViewport();
    }

    private void OnScrollViewerSizeChanged(object sender, SizeChangedEventArgs e)
    {
        double width = Math.Max(420.0, e.NewSize.Width);
        ViewportCanvas.Width = width;
        foreach (RecycledRow r in _rowPool)
        {
            r.Root.Width = width;
        }
        RefreshViewport();
    }

    public void RefreshViewport()
    {
        if (_vm is null)
        {
            return;
        }

        uint totalRows = _vm.TotalVisibleRows;
        double targetHeight = totalRows * RowHeight;
        if (Math.Abs(ViewportCanvas.Height - targetHeight) > 0.5)
        {
            ViewportCanvas.Height = targetHeight;
        }

        EngineSessionSafeHandle? session = _vm.CurrentSession;
        if (session is null || totalRows == 0)
        {
            HideUnusedRows(0);
            return;
        }

        double viewportH = TreeScrollViewer.ViewportHeight > 0 ? TreeScrollViewer.ViewportHeight : 420.0;
        uint firstRow = (uint)Math.Max(0, Math.Floor(TreeScrollViewer.VerticalOffset / RowHeight));
        int needed = Math.Clamp((int)Math.Ceiling(viewportH / RowHeight) + 4, 1, MaxPoolSize);
        EnsurePoolCapacity(needed);

        int fetched = session.TreeFetchViewport(firstRow, _dtoBuffer, needed, _rowBuffer);
        double rowWidth = Math.Max(420.0, TreeScrollViewer.ViewportWidth > 0 ? TreeScrollViewer.ViewportWidth : ViewportCanvas.ActualWidth);
        uint selectedIdx = _vm.SelectedNodeIdx;

        for (int i = 0; i < fetched; i++)
        {
            RecycledRow rowUi = _rowPool[i];
            TreeRowData data = _rowBuffer[i];
            uint flatIdx = firstRow + (uint)i;

            rowUi.BoundData = data;
            rowUi.FlatRowIndex = flatIdx;
            rowUi.Root.Width = rowWidth;
            rowUi.Root.Visibility = Visibility.Visible;
            Canvas.SetTop(rowUi.Root, flatIdx * RowHeight);

            ApplyRowBackground(rowUi, data.NodeIdx, flatIdx, selectedIdx);

            rowUi.IndentSpacer.Width = data.Depth * 15.0;

            if (data.HasChildren)
            {
                rowUi.ChevronButton.Opacity = 1.0;
                rowUi.ChevronButton.IsHitTestVisible = true;
                rowUi.ChevronIcon.Glyph = data.IsExpanded ? "\uE70D" : "\uE76C";
            }
            else
            {
                rowUi.ChevronButton.Opacity = 0.0;
                rowUi.ChevronButton.IsHitTestVisible = false;
            }

            if (data.IsDir)
            {
                rowUi.TypeIcon.Visibility = Visibility.Visible;
                rowUi.TypeIcon.Glyph = data.IsExpanded ? "\uE838" : "\uE8B7";
                rowUi.ColorSwatch.Visibility = Visibility.Collapsed;
            }
            else
            {
                rowUi.TypeIcon.Visibility = Visibility.Collapsed;
                rowUi.ColorSwatch.Visibility = Visibility.Visible;
                rowUi.ColorSwatch.Background = GetOrCreateExtBrush(data.ExtColorRgba);
            }

            rowUi.NameText.Text = string.IsNullOrEmpty(data.Name) ? "(unnamed)" : data.Name;
            rowUi.NameText.FontWeight = data.IsDir ? FontWeights.SemiBold : FontWeights.Normal;

            byte scanStatus = 0;
            if (data.IsDir)
            {
                if (data.IsScanRunning) scanStatus = 2;
                else if (data.IsScanQueued) scanStatus = 1;
                else if (data.IsScanDone) scanStatus = 3;
            }
            ApplyScanStatusBadge(rowUi, scanStatus);

            rowUi.SystemBadge.Visibility = data.IsSystemProtected ? Visibility.Visible : Visibility.Collapsed;
            rowUi.CloudBadge.Visibility = data.IsCloudOnline ? Visibility.Visible : Visibility.Collapsed;
            rowUi.LinkBadge.Visibility = (data.IsReparsePoint || data.IsHardlinkExtra) ? Visibility.Visible : Visibility.Collapsed;

            rowUi.AllocatedText.Text = ShellHelpers.FormatBytes(data.AllocatedSize);
            rowUi.LogicalText.Text = ShellHelpers.FormatBytes(data.LogicalSize);

            double pct = Math.Clamp(data.ParentSharePermille / 10.0, 0.0, 100.0);
            rowUi.ShareFill.Width = Math.Max(0.0, 52.0 * (pct / 100.0));
            rowUi.ShareText.Text = $"{pct:F1}%";

            uint filesCount = data.IsDir ? data.DescendantFiles : 1;
            rowUi.FilesText.Text = ShellHelpers.FormatCount(filesCount);
            rowUi.FoldersText.Text = data.IsDir ? ShellHelpers.FormatCount(data.DescendantDirs) : "—";
            rowUi.ModifiedText.Text = ShellHelpers.FormatUnixSeconds(data.MtimeUnixSec);
        }

        HideUnusedRows(fetched);
    }

    private void ApplyRowBackground(RecycledRow rowUi, uint nodeIdx, uint flatIdx, uint selectedIdx)
    {
        bool isSelected = nodeIdx == selectedIdx && selectedIdx != EngineConstants.NoNode;
        bool isHovered = nodeIdx == _hoveredRowNodeIdx && _hoveredRowNodeIdx != EngineConstants.NoNode;

        rowUi.SelectionPill.Visibility = isSelected ? Visibility.Visible : Visibility.Collapsed;
        if (isSelected)
        {
            rowUi.Root.Background = _selectedRowBrush;
        }
        else if (isHovered)
        {
            rowUi.Root.Background = _hoverRowBrush;
        }
        else
        {
            rowUi.Root.Background = (flatIdx % 2 == 1) ? _zebraRowBrush : _transparentBrush;
        }
    }

    private void HideUnusedRows(int startIdx)
    {
        for (int i = startIdx; i < _rowPool.Count; i++)
        {
            _rowPool[i].Root.Visibility = Visibility.Collapsed;
        }
    }

    private void EnsurePoolCapacity(int target)
    {
        while (_rowPool.Count < target)
        {
            RecycledRow created = CreateRecycledRow();
            _rowPool.Add(created);
            ViewportCanvas.Children.Add(created.Root);
        }
    }

    private RecycledRow CreateRecycledRow()
    {
        var grid = new Grid
        {
            Height = RowHeight,
            Padding = new Thickness(6, 0, 14, 0),
            Visibility = Visibility.Collapsed
        };
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star), MinWidth = 230 });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(96) });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(90) });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(112) });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(76) });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(74) });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(120) });

        var selectionPill = new Border
        {
            Width = 3,
            Height = 14,
            CornerRadius = new CornerRadius(1.5),
            Background = _accentPillBrush,
            HorizontalAlignment = HorizontalAlignment.Left,
            VerticalAlignment = VerticalAlignment.Center,
            Margin = new Thickness(-3, 0, 0, 0),
            Visibility = Visibility.Collapsed
        };
        Grid.SetColumn(selectionPill, 0);
        grid.Children.Add(selectionPill);

        // Cell 0 inner grid so NameText takes 100% of remaining column width and trims cleanly
        var nameCellGrid = new Grid
        {
            VerticalAlignment = VerticalAlignment.Center,
            Margin = new Thickness(4, 0, 8, 0)
        };
        nameCellGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto }); // Indent
        nameCellGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto }); // Chevron
        nameCellGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto }); // Icon / Swatch
        nameCellGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) }); // Name
        nameCellGrid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto }); // Badges

        var indentSpacer = new Border { Width = 0 };
        Grid.SetColumn(indentSpacer, 0);
        nameCellGrid.Children.Add(indentSpacer);

        var chevronIcon = new FontIcon
        {
            Glyph = "\uE76C",
            FontSize = 9.5,
            Foreground = _chevronBrush
        };
        var chevronBtn = new Button
        {
            Width = 20,
            Height = 20,
            Padding = new Thickness(0),
            Margin = new Thickness(0, 0, 3, 0),
            Background = _transparentBrush,
            BorderThickness = new Thickness(0),
            CornerRadius = new CornerRadius(3),
            Content = chevronIcon
        };
        Grid.SetColumn(chevronBtn, 1);
        nameCellGrid.Children.Add(chevronBtn);

        var iconHost = new Grid
        {
            Width = 16,
            Height = 16,
            Margin = new Thickness(0, 0, 6, 0),
            VerticalAlignment = VerticalAlignment.Center
        };
        var typeIcon = new FontIcon
        {
            Glyph = "\uE8B7",
            FontSize = 13,
            Foreground = _folderIconBrush,
            HorizontalAlignment = HorizontalAlignment.Center,
            VerticalAlignment = VerticalAlignment.Center
        };
        var colorSwatch = new Border
        {
            Width = 9,
            Height = 9,
            CornerRadius = new CornerRadius(2),
            HorizontalAlignment = HorizontalAlignment.Center,
            VerticalAlignment = VerticalAlignment.Center,
            Visibility = Visibility.Collapsed
        };
        iconHost.Children.Add(typeIcon);
        iconHost.Children.Add(colorSwatch);
        Grid.SetColumn(iconHost, 2);
        nameCellGrid.Children.Add(iconHost);

        var nameText = new TextBlock
        {
            VerticalAlignment = VerticalAlignment.Center,
            TextTrimming = TextTrimming.CharacterEllipsis,
            TextWrapping = TextWrapping.NoWrap,
            FontSize = 12,
            Foreground = _primaryTextBrush
        };
        Grid.SetColumn(nameText, 3);
        nameCellGrid.Children.Add(nameText);

        var badgeStack = new StackPanel
        {
            Orientation = Orientation.Horizontal,
            Spacing = 4,
            Margin = new Thickness(6, 0, 0, 0),
            VerticalAlignment = VerticalAlignment.Center
        };
        var scanStatusIcon = new FontIcon
        {
            Glyph = "\uE823",
            FontSize = 9.5,
            Foreground = _scanQueuedFg,
            VerticalAlignment = VerticalAlignment.Center
        };
        var scanStatusText = new TextBlock
        {
            Text = "Queued",
            FontSize = 9.5,
            FontWeight = FontWeights.SemiBold,
            Foreground = _scanQueuedFg,
            VerticalAlignment = VerticalAlignment.Center
        };
        var scanStatusBadge = new Border
        {
            Background = _scanQueuedBg,
            CornerRadius = new CornerRadius(3),
            Padding = new Thickness(5, 1, 5, 1),
            VerticalAlignment = VerticalAlignment.Center,
            Visibility = Visibility.Collapsed,
            Child = new StackPanel
            {
                Orientation = Orientation.Horizontal,
                Spacing = 3,
                VerticalAlignment = VerticalAlignment.Center,
                Children = { scanStatusIcon, scanStatusText }
            }
        };
        var sysBadge = CreateBadge("SYSTEM", _systemBadgeBg, _systemBadgeFg);
        var cloudBadge = CreateBadge("CLOUD", _cloudBadgeBg, _cloudBadgeFg);
        var linkBadge = CreateBadge("LINK", _linkBadgeBg, _linkBadgeFg);
        badgeStack.Children.Add(scanStatusBadge);
        badgeStack.Children.Add(sysBadge);
        badgeStack.Children.Add(cloudBadge);
        badgeStack.Children.Add(linkBadge);
        Grid.SetColumn(badgeStack, 4);
        nameCellGrid.Children.Add(badgeStack);

        Grid.SetColumn(nameCellGrid, 0);
        grid.Children.Add(nameCellGrid);

        TextBlock allocText = CreateCellText(1, _primaryTextBrush, FontWeights.SemiBold);
        TextBlock logText = CreateCellText(2, _secondaryTextBrush, FontWeights.Normal);

        var sharePanel = new StackPanel
        {
            Orientation = Orientation.Horizontal,
            Spacing = 6,
            HorizontalAlignment = HorizontalAlignment.Right,
            VerticalAlignment = VerticalAlignment.Center,
            Margin = new Thickness(0, 0, 6, 0)
        };
        var shareTrack = new Border
        {
            Width = 52,
            Height = 5,
            CornerRadius = new CornerRadius(2.5),
            Background = _shareTrackBrush,
            VerticalAlignment = VerticalAlignment.Center
        };
        var shareFill = new Border
        {
            Width = 0,
            Height = 5,
            CornerRadius = new CornerRadius(2.5),
            HorizontalAlignment = HorizontalAlignment.Left,
            Background = _shareFillBrush
        };
        shareTrack.Child = shareFill;
        var shareText = new TextBlock
        {
            Width = 42,
            TextAlignment = TextAlignment.Right,
            FontSize = 11.5,
            Foreground = _secondaryTextBrush,
            VerticalAlignment = VerticalAlignment.Center
        };
        sharePanel.Children.Add(shareTrack);
        sharePanel.Children.Add(shareText);
        Grid.SetColumn(sharePanel, 3);
        grid.Children.Add(sharePanel);

        TextBlock filesText = CreateCellText(4, _secondaryTextBrush, FontWeights.Normal);
        TextBlock foldersText = CreateCellText(5, _secondaryTextBrush, FontWeights.Normal);
        TextBlock modifiedText = CreateCellText(6, _secondaryTextBrush, FontWeights.Normal);

        grid.Children.Add(allocText);
        grid.Children.Add(logText);
        grid.Children.Add(filesText);
        grid.Children.Add(foldersText);
        grid.Children.Add(modifiedText);

        var row = new RecycledRow
        {
            Root = grid,
            SelectionPill = selectionPill,
            IndentSpacer = indentSpacer,
            ChevronButton = chevronBtn,
            ChevronIcon = chevronIcon,
            ColorSwatch = colorSwatch,
            TypeIcon = typeIcon,
            NameText = nameText,
            ScanStatusBadge = scanStatusBadge,
            ScanStatusIcon = scanStatusIcon,
            ScanStatusText = scanStatusText,
            SystemBadge = sysBadge,
            CloudBadge = cloudBadge,
            LinkBadge = linkBadge,
            AllocatedText = allocText,
            LogicalText = logText,
            ShareFill = shareFill,
            ShareText = shareText,
            FilesText = filesText,
            FoldersText = foldersText,
            ModifiedText = modifiedText
        };

        chevronBtn.Click += (_, _) =>
        {
            _vm?.ToggleNodeExpand(row.BoundData.NodeIdx);
        };

        grid.PointerEntered += (_, _) =>
        {
            _hoveredRowNodeIdx = row.BoundData.NodeIdx;
            ApplyRowBackground(row, row.BoundData.NodeIdx, row.FlatRowIndex, _vm?.SelectedNodeIdx ?? EngineConstants.NoNode);
        };

        grid.PointerExited += (_, _) =>
        {
            if (_hoveredRowNodeIdx == row.BoundData.NodeIdx)
            {
                _hoveredRowNodeIdx = EngineConstants.NoNode;
            }
            ApplyRowBackground(row, row.BoundData.NodeIdx, row.FlatRowIndex, _vm?.SelectedNodeIdx ?? EngineConstants.NoNode);
        };

        grid.Tapped += (_, _) =>
        {
            Focus(FocusState.Pointer);
            _vm?.SelectNodeFromTree(row.BoundData.NodeIdx, row.BoundData.IsDir);
        };

        grid.DoubleTapped += (_, _) =>
        {
            if (row.BoundData.IsDir)
            {
                _vm?.ToggleNodeExpand(row.BoundData.NodeIdx);
            }
        };

        grid.RightTapped += (_, e) =>
        {
            if (_vm is null) return;
            Focus(FocusState.Pointer);
            _vm.SelectNode(row.BoundData.NodeIdx);
            MenuFlyout flyout = SystemDeleteGuardDialog.BuildNodeContextFlyout(_vm, row.BoundData, XamlRoot, _ownerHwnd);
            flyout.ShowAt(grid, e.GetPosition(grid));
            e.Handled = true;
        };

        return row;
    }

    private void OnGridKeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (_vm is null) return;
        EngineSessionSafeHandle? session = _vm.CurrentSession;
        if (session is null || _vm.TotalVisibleRows == 0) return;

        // Locate currently selected row in the visible viewport or move from top
        int activePoolIdx = -1;
        for (int i = 0; i < _rowPool.Count; i++)
        {
            if (_rowPool[i].Root.Visibility == Visibility.Visible &&
                _rowPool[i].BoundData.NodeIdx == _vm.SelectedNodeIdx)
            {
                activePoolIdx = i;
                break;
            }
        }

        switch (e.Key)
        {
            case VirtualKey.Down:
            {
                uint nextFlat = activePoolIdx >= 0
                    ? Math.Min(_vm.TotalVisibleRows - 1, _rowPool[activePoolIdx].FlatRowIndex + 1)
                    : (uint)Math.Max(0, Math.Floor(TreeScrollViewer.VerticalOffset / RowHeight));
                SelectFlatRow(session, nextFlat);
                e.Handled = true;
                break;
            }
            case VirtualKey.Up:
            {
                uint prevFlat = activePoolIdx >= 0 && _rowPool[activePoolIdx].FlatRowIndex > 0
                    ? _rowPool[activePoolIdx].FlatRowIndex - 1
                    : 0;
                SelectFlatRow(session, prevFlat);
                e.Handled = true;
                break;
            }
            case VirtualKey.Right:
            {
                if (activePoolIdx >= 0 && _rowPool[activePoolIdx].BoundData.IsDir && !_rowPool[activePoolIdx].BoundData.IsExpanded)
                {
                    _vm.ToggleNodeExpand(_rowPool[activePoolIdx].BoundData.NodeIdx);
                    e.Handled = true;
                }
                break;
            }
            case VirtualKey.Left:
            {
                if (activePoolIdx >= 0 && _rowPool[activePoolIdx].BoundData.IsDir && _rowPool[activePoolIdx].BoundData.IsExpanded)
                {
                    _vm.ToggleNodeExpand(_rowPool[activePoolIdx].BoundData.NodeIdx);
                    e.Handled = true;
                }
                break;
            }
            case VirtualKey.Enter:
            {
                if (activePoolIdx >= 0 && _rowPool[activePoolIdx].BoundData.IsDir)
                {
                    _vm.ToggleNodeExpand(_rowPool[activePoolIdx].BoundData.NodeIdx);
                    e.Handled = true;
                }
                break;
            }
        }
    }

    private void SelectFlatRow(EngineSessionSafeHandle session, uint flatRow)
    {
        if (_vm is null) return;
        int fetched = session.TreeFetchViewport(flatRow, _dtoBuffer, 1, _rowBuffer);
        if (fetched > 0)
        {
            _vm.SelectNodeFromTree(_rowBuffer[0].NodeIdx, _rowBuffer[0].IsDir);
            double rowTop = flatRow * RowHeight;
            double rowBottom = rowTop + RowHeight;
            if (rowTop < TreeScrollViewer.VerticalOffset)
            {
                TreeScrollViewer.ChangeView(null, rowTop, null, disableAnimation: true);
            }
            else if (rowBottom > TreeScrollViewer.VerticalOffset + TreeScrollViewer.ViewportHeight)
            {
                TreeScrollViewer.ChangeView(null, rowBottom - TreeScrollViewer.ViewportHeight, null, disableAnimation: true);
            }
        }
    }

    private void ApplyScanStatusBadge(RecycledRow rowUi, byte scanStatus)
    {
        if (rowUi.LastScanStatus == scanStatus)
        {
            return;
        }
        rowUi.LastScanStatus = scanStatus;

        switch (scanStatus)
        {
            case 2:
                rowUi.ScanStatusBadge.Background = _scanRunBg;
                rowUi.ScanStatusIcon.Foreground = _scanRunFg;
                rowUi.ScanStatusText.Foreground = _scanRunFg;
                rowUi.ScanStatusIcon.Glyph = "\uE895";
                rowUi.ScanStatusText.Text = "Scanning";
                rowUi.ScanStatusBadge.Visibility = Visibility.Visible;
                ToolTipService.SetToolTip(rowUi.ScanStatusBadge, "Currently scanning this folder");
                break;
            case 1:
                rowUi.ScanStatusBadge.Background = _scanQueuedBg;
                rowUi.ScanStatusIcon.Foreground = _scanQueuedFg;
                rowUi.ScanStatusText.Foreground = _scanQueuedFg;
                rowUi.ScanStatusIcon.Glyph = "\uE823";
                rowUi.ScanStatusText.Text = "Queued";
                rowUi.ScanStatusBadge.Visibility = Visibility.Visible;
                ToolTipService.SetToolTip(rowUi.ScanStatusBadge, "Queued for scanning");
                break;
            case 3:
                rowUi.ScanStatusBadge.Background = _scanDoneBg;
                rowUi.ScanStatusIcon.Foreground = _scanDoneFg;
                rowUi.ScanStatusText.Foreground = _scanDoneFg;
                rowUi.ScanStatusIcon.Glyph = "\uE73E";
                rowUi.ScanStatusText.Text = "Done";
                rowUi.ScanStatusBadge.Visibility = Visibility.Visible;
                ToolTipService.SetToolTip(rowUi.ScanStatusBadge, "Folder scan completed");
                break;
            default:
                rowUi.ScanStatusBadge.Visibility = Visibility.Collapsed;
                ToolTipService.SetToolTip(rowUi.ScanStatusBadge, null);
                break;
        }
    }

    private static Border CreateBadge(string label, Brush bg, Brush fg)
    {
        return new Border
        {
            Background = bg,
            CornerRadius = new CornerRadius(3),
            Padding = new Thickness(4, 1, 4, 1),
            VerticalAlignment = VerticalAlignment.Center,
            Visibility = Visibility.Collapsed,
            Child = new TextBlock
            {
                Text = label,
                FontSize = 9.5,
                FontWeight = FontWeights.SemiBold,
                Foreground = fg
            }
        };
    }

    private static TextBlock CreateCellText(int column, Brush fg, Windows.UI.Text.FontWeight weight)
    {
        var tb = new TextBlock
        {
            HorizontalAlignment = HorizontalAlignment.Right,
            VerticalAlignment = VerticalAlignment.Center,
            FontSize = 11.5,
            FontWeight = weight,
            Foreground = fg,
            Margin = new Thickness(0, 0, 6, 0)
        };
        Grid.SetColumn(tb, column);
        return tb;
    }

    private void OnHeaderClick(object sender, RoutedEventArgs e)
    {
        if (_vm is null || sender is not Button btn || btn.Tag is not string tagStr)
        {
            return;
        }
        if (uint.TryParse(tagStr, out uint col))
        {
            _vm.SetSort(col);
            UpdateSortHeaders();
        }
    }

    private void UpdateSortHeaders()
    {
        if (_vm is null) return;
        string glyph = _vm.SortDescending ? "\uE70D" : "\uE70E";
        uint col = _vm.SortColumn;

        SetHeaderSortVisual(SortIconName, null, col == EngineConstants.SortColumnName, glyph);
        SetHeaderSortVisual(SortIconAllocated, HdrAllocatedText, col == EngineConstants.SortColumnAllocated, glyph);
        SetHeaderSortVisual(SortIconLogical, HdrLogicalText, col == EngineConstants.SortColumnLogical, glyph);
        SetHeaderSortVisual(SortIconFiles, HdrFilesText, col == EngineConstants.SortColumnFiles, glyph);
        SetHeaderSortVisual(SortIconFolders, HdrFoldersText, col == EngineConstants.SortColumnSubfolders, glyph);
        SetHeaderSortVisual(SortIconModified, HdrModifiedText, col == EngineConstants.SortColumnModified, glyph);
    }

    private void SetHeaderSortVisual(FontIcon icon, TextBlock? label, bool active, string glyph)
    {
        icon.Visibility = active ? Visibility.Visible : Visibility.Collapsed;
        icon.Glyph = glyph;
        if (label is not null)
        {
            label.Foreground = active ? _primaryTextBrush : _secondaryTextBrush;
        }
    }

    private SolidColorBrush GetOrCreateExtBrush(uint rgba)
    {
        if (_extBrushCache.TryGetValue(rgba, out SolidColorBrush? cached))
        {
            return cached;
        }
        byte r = (byte)((rgba >> 24) & 0xFF);
        byte g = (byte)((rgba >> 16) & 0xFF);
        byte b = (byte)((rgba >> 8) & 0xFF);
        byte a = (byte)(rgba & 0xFF);
        if (a == 0) a = 255;
        var brush = new SolidColorBrush(Color.FromArgb(a, r, g, b));
        _extBrushCache[rgba] = brush;
        return brush;
    }
}
