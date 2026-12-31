using Microsoft.UI.Input;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Shapes;
using Windows.UI;

namespace VeloSpace.App.Controls;

internal sealed class PaneSplitter : Grid
{
    private readonly Rectangle _line;
    private readonly Border _grip;
    private bool _isDragging;
    private bool _isHovered;

    public bool IsVertical { get; set; } = true;

    public event Action<double>? DragDelta;

    private double _dragLastCoord;

    public PaneSplitter()
    {
        Background = new SolidColorBrush(Color.FromArgb(1, 0, 0, 0)); // Hit-testable transparent surface

        _line = new Rectangle
        {
            HorizontalAlignment = HorizontalAlignment.Stretch,
            VerticalAlignment = VerticalAlignment.Stretch
        };

        _grip = new Border
        {
            CornerRadius = new CornerRadius(1.5),
            HorizontalAlignment = HorizontalAlignment.Center,
            VerticalAlignment = VerticalAlignment.Center,
            Opacity = 0.0
        };

        Children.Add(_line);
        Children.Add(_grip);

        Loaded += OnLoaded;
        ActualThemeChanged += (_, _) => UpdateVisualState();
        PointerEntered += OnPointerEntered;
        PointerExited += OnPointerExited;
        PointerPressed += OnPointerPressed;
        PointerMoved += OnPointerMoved;
        PointerReleased += OnPointerReleased;
        PointerCaptureLost += OnPointerCaptureLost;
    }

    private void OnLoaded(object sender, RoutedEventArgs e)
    {
        ProtectedCursor = InputSystemCursor.Create(
            IsVertical ? InputSystemCursorShape.SizeWestEast : InputSystemCursorShape.SizeNorthSouth);

        if (IsVertical)
        {
            _line.Width = 1;
            _line.HorizontalAlignment = HorizontalAlignment.Center;
            _line.VerticalAlignment = VerticalAlignment.Stretch;
            _grip.Width = 3;
            _grip.Height = 28;
        }
        else
        {
            _line.Height = 1;
            _line.VerticalAlignment = VerticalAlignment.Center;
            _line.HorizontalAlignment = HorizontalAlignment.Stretch;
            _grip.Width = 28;
            _grip.Height = 3;
        }

        UpdateVisualState();
    }

    private void UpdateVisualState()
    {
        bool isLight = ActualTheme == ElementTheme.Light;
        if (_isDragging || _isHovered)
        {
            Color accent = isLight
                ? Color.FromArgb(255, 0, 103, 192)
                : Color.FromArgb(255, 96, 205, 255);
            _line.Fill = new SolidColorBrush(accent);
            _grip.Background = new SolidColorBrush(accent);
            _grip.Opacity = 1.0;
        }
        else
        {
            Color divider = isLight
                ? Color.FromArgb(24, 0, 0, 0)
                : Color.FromArgb(28, 255, 255, 255);
            _line.Fill = new SolidColorBrush(divider);
            _grip.Opacity = 0.0;
        }
    }

    private void OnPointerEntered(object sender, PointerRoutedEventArgs e)
    {
        _isHovered = true;
        UpdateVisualState();
    }

    private void OnPointerExited(object sender, PointerRoutedEventArgs e)
    {
        _isHovered = false;
        UpdateVisualState();
    }

    private void OnPointerPressed(object sender, PointerRoutedEventArgs e)
    {
        if (!e.GetCurrentPoint(this).Properties.IsLeftButtonPressed)
        {
            return;
        }
        _isDragging = true;
        CapturePointer(e.Pointer);
        var rootPos = e.GetCurrentPoint(null).Position;
        _dragLastCoord = IsVertical ? rootPos.X : rootPos.Y;
        UpdateVisualState();
        e.Handled = true;
    }

    private void OnPointerMoved(object sender, PointerRoutedEventArgs e)
    {
        if (!_isDragging)
        {
            return;
        }
        var rootPos = e.GetCurrentPoint(null).Position;
        double current = IsVertical ? rootPos.X : rootPos.Y;
        double delta = current - _dragLastCoord;
        if (Math.Abs(delta) >= 0.5)
        {
            _dragLastCoord = current;
            DragDelta?.Invoke(delta);
        }
        e.Handled = true;
    }

    private void OnPointerReleased(object sender, PointerRoutedEventArgs e)
    {
        if (_isDragging)
        {
            _isDragging = false;
            ReleasePointerCapture(e.Pointer);
            UpdateVisualState();
            e.Handled = true;
        }
    }

    private void OnPointerCaptureLost(object sender, PointerRoutedEventArgs e)
    {
        _isDragging = false;
        UpdateVisualState();
    }
}
