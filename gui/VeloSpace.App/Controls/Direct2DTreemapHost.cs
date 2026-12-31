using System.Runtime.InteropServices;
using Microsoft.UI;
using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Controls.Primitives;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using VeloSpace.App.Interop;
using VeloSpace.App.ViewModels;
using VeloSpace.App.Views;
using Windows.Foundation;
using Windows.UI;
using WinRT;

namespace VeloSpace.App.Controls;

internal sealed class Direct2DTreemapHost : SwapChainPanel
{
    private MainWorkspaceViewModel? _vm;
    private nint _ownerHwnd;
    private nuint _attachedSessionHandle;
    private bool _isLoaded;
    private bool _isRenderingHooked;
    private bool _needsRender = true;

    private uint _hoveredNodeIdx = EngineConstants.NoNode;
    private uint _lastRenderedHover = EngineConstants.NoNode;
    private uint _lastRenderedSelected = EngineConstants.NoNode;
    private ulong _lastRenderedGeneration = ulong.MaxValue;

    private readonly Popup _hoverPopup;
    private readonly Border _hoverCard;
    private readonly FontIcon _hoverIcon;
    private readonly TextBlock _hoverTitleText;
    private readonly TextBlock _hoverPathText;
    private readonly TextBlock _hoverStatsText;

    public Direct2DTreemapHost()
    {
        _hoverIcon = new FontIcon
        {
            Glyph = "\uE8B7",
            FontSize = 13,
            VerticalAlignment = VerticalAlignment.Center
        };

        _hoverTitleText = new TextBlock
        {
            FontWeight = FontWeights.SemiBold,
            FontSize = 12,
            TextTrimming = TextTrimming.CharacterEllipsis,
            MaxWidth = 340,
            VerticalAlignment = VerticalAlignment.Center
        };

        var titleRow = new StackPanel
        {
            Orientation = Orientation.Horizontal,
            Spacing = 6
        };
        titleRow.Children.Add(_hoverIcon);
        titleRow.Children.Add(_hoverTitleText);

        _hoverPathText = new TextBlock
        {
            FontSize = 11,
            FontFamily = new FontFamily("Cascadia Mono, Consolas"),
            TextTrimming = TextTrimming.CharacterEllipsis,
            MaxWidth = 360
        };

        _hoverStatsText = new TextBlock
        {
            FontSize = 11.5,
            FontWeight = FontWeights.SemiBold
        };

        var stack = new StackPanel { Spacing = 3 };
        stack.Children.Add(titleRow);
        stack.Children.Add(_hoverPathText);
        stack.Children.Add(_hoverStatsText);

        _hoverCard = new Border
        {
            BorderThickness = new Thickness(1),
            CornerRadius = new CornerRadius(6),
            Padding = new Thickness(10, 7, 10, 7),
            IsHitTestVisible = false,
            Child = stack
        };

        _hoverPopup = new Popup
        {
            IsHitTestVisible = false,
            Child = _hoverCard
        };

        ApplyTooltipTheme(ActualTheme);

        Loaded += OnLoaded;
        Unloaded += OnUnloaded;
        ActualThemeChanged += (_, _) => ApplyTooltipTheme(ActualTheme);
        SizeChanged += OnSizeChanged;
        PointerMoved += OnPointerMoved;
        PointerExited += OnPointerExited;
        PointerPressed += OnPointerPressed;
        DoubleTapped += OnDoubleTapped;
        RightTapped += OnRightTapped;
    }

    private void ApplyTooltipTheme(ElementTheme theme)
    {
        bool isLight = theme == ElementTheme.Light;
        _hoverCard.Background = new SolidColorBrush(isLight
            ? Color.FromArgb(248, 250, 250, 252)
            : Color.FromArgb(246, 32, 34, 38));
        _hoverCard.BorderBrush = new SolidColorBrush(isLight
            ? Color.FromArgb(60, 0, 0, 0)
            : Color.FromArgb(80, 255, 255, 255));
        _hoverIcon.Foreground = new SolidColorBrush(isLight
            ? Color.FromArgb(255, 217, 119, 6)
            : Color.FromArgb(255, 252, 200, 61));
        _hoverTitleText.Foreground = new SolidColorBrush(isLight
            ? Color.FromArgb(255, 24, 24, 27)
            : Color.FromArgb(255, 245, 246, 248));
        _hoverPathText.Foreground = new SolidColorBrush(isLight
            ? Color.FromArgb(255, 100, 106, 118)
            : Color.FromArgb(255, 168, 176, 188));
        _hoverStatsText.Foreground = new SolidColorBrush(isLight
            ? Color.FromArgb(255, 0, 103, 192)
            : Color.FromArgb(255, 96, 205, 255));
    }

    public void AttachViewModel(MainWorkspaceViewModel vm, nint ownerHwnd)
    {
        if (_vm is not null)
        {
            _vm.SessionReplaced -= OnSessionReplaced;
            _vm.TreeStateChanged -= OnTreeStateChanged;
            _vm.SelectionChanged -= OnSelectionChanged;
            _vm.ZoomRootChanged -= OnZoomRootChanged;
        }

        _vm = vm;
        _ownerHwnd = ownerHwnd;
        _vm.SessionReplaced += OnSessionReplaced;
        _vm.TreeStateChanged += OnTreeStateChanged;
        _vm.SelectionChanged += OnSelectionChanged;
        _vm.ZoomRootChanged += OnZoomRootChanged;

        EnsurePanelAttached();
        RequestRender();
    }

    private void OnLoaded(object sender, RoutedEventArgs e)
    {
        _isLoaded = true;
        ApplyTooltipTheme(ActualTheme);
        if (XamlRoot is not null)
        {
            _hoverPopup.XamlRoot = XamlRoot;
            XamlRoot.Changed += OnXamlRootChanged;
        }
        EnsurePanelAttached();
        HookRenderingLoop();
        RequestRender();
    }

    private void OnUnloaded(object sender, RoutedEventArgs e)
    {
        _isLoaded = false;
        _hoverPopup.IsOpen = false;
        if (XamlRoot is not null)
        {
            XamlRoot.Changed -= OnXamlRootChanged;
        }
        UnhookRenderingLoop();
    }

    private void OnXamlRootChanged(XamlRoot sender, XamlRootChangedEventArgs args)
    {
        ResizeNativePanel();
    }

    private void OnSizeChanged(object sender, SizeChangedEventArgs e)
    {
        ResizeNativePanel();
    }

    private void OnSessionReplaced()
    {
        _attachedSessionHandle = 0;
        _hoveredNodeIdx = EngineConstants.NoNode;
        _hoverPopup.IsOpen = false;
        EnsurePanelAttached();
        RequestRender();
    }

    private void OnTreeStateChanged()
    {
        RequestRender();
    }

    private void OnSelectionChanged(uint nodeIdx)
    {
        RequestRender();
    }

    private void OnZoomRootChanged(uint nodeIdx)
    {
        _hoveredNodeIdx = EngineConstants.NoNode;
        _hoverPopup.IsOpen = false;
        RequestRender();
    }

    public void RequestRender()
    {
        _needsRender = true;
    }

    private void HookRenderingLoop()
    {
        if (!_isRenderingHooked)
        {
            CompositionTarget.Rendering += OnCompositionTargetRendering;
            _isRenderingHooked = true;
        }
    }

    private void UnhookRenderingLoop()
    {
        if (_isRenderingHooked)
        {
            CompositionTarget.Rendering -= OnCompositionTargetRendering;
            _isRenderingHooked = false;
        }
    }

    private void OnCompositionTargetRendering(object? sender, object e)
    {
        if (!_isLoaded || _vm is null)
        {
            return;
        }

        EngineSessionSafeHandle? session = _vm.CurrentSession;
        if (session is null || session.IsClosed || session.IsInvalid)
        {
            return;
        }

        if (_attachedSessionHandle != session.RawHandle)
        {
            EnsurePanelAttached();
        }

        uint selected = _vm.SelectedNodeIdx;
        ulong gen = _vm.CurrentUiGeneration;
        if (!_needsRender &&
            gen == _lastRenderedGeneration &&
            _hoveredNodeIdx == _lastRenderedHover &&
            selected == _lastRenderedSelected)
        {
            return;
        }

        if (session.RenderTreemapFrame(_hoveredNodeIdx, selected))
        {
            _needsRender = false;
            _lastRenderedGeneration = gen;
            _lastRenderedHover = _hoveredNodeIdx;
            _lastRenderedSelected = selected;
        }
    }

    private void EnsurePanelAttached()
    {
        if (!_isLoaded || _vm is null)
        {
            return;
        }

        EngineSessionSafeHandle? session = _vm.CurrentSession;
        if (session is null || session.IsClosed || session.IsInvalid)
        {
            return;
        }

        if (_attachedSessionHandle == session.RawHandle)
        {
            return;
        }

        float w = (float)Math.Max(1.0, ActualWidth);
        float h = (float)Math.Max(1.0, ActualHeight);
        float scale = (float)(XamlRoot?.RasterizationScale ?? 1.0);

        nint unk = 0;
        try
        {
            unk = MarshalInspectable<SwapChainPanel>.FromManaged(this);
            if (unk != 0 && session.AttachTreemapPanel(unk, w, h, scale))
            {
                _attachedSessionHandle = session.RawHandle;
                _needsRender = true;
            }
        }
        finally
        {
            if (unk != 0)
            {
                Marshal.Release(unk);
            }
        }
    }

    private void ResizeNativePanel()
    {
        if (!_isLoaded || _vm is null)
        {
            return;
        }

        EngineSessionSafeHandle? session = _vm.CurrentSession;
        if (session is null || session.IsClosed || session.IsInvalid)
        {
            return;
        }

        if (_attachedSessionHandle != session.RawHandle)
        {
            EnsurePanelAttached();
            return;
        }

        float w = (float)Math.Max(1.0, ActualWidth);
        float h = (float)Math.Max(1.0, ActualHeight);
        float scale = (float)(XamlRoot?.RasterizationScale ?? 1.0);
        if (session.ResizeTreemap(w, h, scale))
        {
            _needsRender = true;
        }
    }

    private void OnPointerMoved(object sender, PointerRoutedEventArgs e)
    {
        if (_vm is null)
        {
            return;
        }
        EngineSessionSafeHandle? session = _vm.CurrentSession;
        if (session is null)
        {
            _hoverPopup.IsOpen = false;
            return;
        }

        Point pos = e.GetCurrentPoint(this).Position;
        uint hit = session.HitTestTreemap((float)pos.X, (float)pos.Y);
        if (hit != _hoveredNodeIdx)
        {
            _hoveredNodeIdx = hit;
            _vm.HoveredNodeIdx = hit;
            _needsRender = true;

            if (hit == EngineConstants.NoNode)
            {
                _hoverPopup.IsOpen = false;
            }
            else if (session.TryGetNodeDetails(hit, out TreeRowData details))
            {
                string fullPath = session.GetNodeFullPath(hit) ?? details.Name;
                _hoverIcon.Glyph = details.IsDir ? "\uE8B7" : "\uE8A5";
                _hoverTitleText.Text = string.IsNullOrEmpty(details.Name) ? fullPath : details.Name;
                _hoverPathText.Text = fullPath;
                uint files = details.IsDir ? details.DescendantFiles : 1;
                _hoverStatsText.Text = details.IsDir
                    ? $"{ShellHelpers.FormatBytes(details.AllocatedSize)} on disk  •  {ShellHelpers.FormatCount(files)} files"
                    : $"{ShellHelpers.FormatBytes(details.AllocatedSize)} on disk  •  {ShellHelpers.FormatBytes(details.LogicalSize)} logical";
                _hoverPopup.IsOpen = true;
            }
            else
            {
                _hoverPopup.IsOpen = false;
            }
        }

        if (_hoverPopup.IsOpen)
        {
            GeneralTransform t = TransformToVisual(null);
            Point rootOrigin = t.TransformPoint(new Point(0, 0));
            double x = rootOrigin.X + pos.X + 14;
            double y = rootOrigin.Y + pos.Y + 16;
            if (XamlRoot is not null)
            {
                double maxW = Math.Max(100, XamlRoot.Size.Width - 384);
                double maxH = Math.Max(80, XamlRoot.Size.Height - 92);
                x = Math.Min(x, maxW);
                y = Math.Min(y, maxH);
            }
            _hoverPopup.HorizontalOffset = x;
            _hoverPopup.VerticalOffset = y;
        }
    }

    private void OnPointerExited(object sender, PointerRoutedEventArgs e)
    {
        _hoverPopup.IsOpen = false;
        if (_hoveredNodeIdx != EngineConstants.NoNode)
        {
            _hoveredNodeIdx = EngineConstants.NoNode;
            if (_vm is not null)
            {
                _vm.HoveredNodeIdx = EngineConstants.NoNode;
            }
            _needsRender = true;
        }
    }

    private void OnPointerPressed(object sender, PointerRoutedEventArgs e)
    {
        if (_vm is null) return;
        EngineSessionSafeHandle? session = _vm.CurrentSession;
        if (session is null) return;

        var props = e.GetCurrentPoint(this).Properties;
        if (!props.IsLeftButtonPressed)
        {
            return;
        }

        Point pos = e.GetCurrentPoint(this).Position;
        uint hit = session.HitTestTreemap((float)pos.X, (float)pos.Y);
        if (hit != EngineConstants.NoNode)
        {
            _vm.SelectNode(hit, expandInTree: true);
        }
    }

    private void OnDoubleTapped(object sender, DoubleTappedRoutedEventArgs e)
    {
        if (_vm is null) return;
        EngineSessionSafeHandle? session = _vm.CurrentSession;
        if (session is null) return;

        Point pos = e.GetPosition(this);
        uint hit = session.HitTestTreemap((float)pos.X, (float)pos.Y);
        if (hit != EngineConstants.NoNode)
        {
            _vm.ZoomTreemapTo(hit);
        }
    }

    private void OnRightTapped(object sender, RightTappedRoutedEventArgs e)
    {
        if (_vm is null) return;
        EngineSessionSafeHandle? session = _vm.CurrentSession;
        if (session is null) return;

        Point pos = e.GetPosition(this);
        uint hit = session.HitTestTreemap((float)pos.X, (float)pos.Y);
        if (hit == EngineConstants.NoNode)
        {
            return;
        }

        _hoverPopup.IsOpen = false;
        _vm.SelectNode(hit, expandInTree: false);
        if (session.TryGetNodeDetails(hit, out TreeRowData details))
        {
            MenuFlyout flyout = SystemDeleteGuardDialog.BuildNodeContextFlyout(_vm, details, XamlRoot, _ownerHwnd);
            flyout.ShowAt(this, pos);
            e.Handled = true;
        }
    }
}
