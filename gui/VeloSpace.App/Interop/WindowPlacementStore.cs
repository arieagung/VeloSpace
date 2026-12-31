using System.Runtime.InteropServices;
using System.Text.Json;
using Microsoft.UI.Windowing;
using Windows.Graphics;

namespace VeloSpace.App.Interop;

internal sealed class SavedWindowPlacement
{
    public int Width { get; set; }
    public int Height { get; set; }
    public int X { get; set; }
    public int Y { get; set; }
    public bool HasPosition { get; set; }
    public bool IsMaximized { get; set; }
}

internal static class WindowPlacementStore
{
    private const double DefaultWidthDip = 1024.0;
    private const double DefaultHeightDip = 660.0;
    private const double MinWidthDip = 720.0;
    private const double MinHeightDip = 480.0;
    private const double DefaultMaxWorkAreaRatio = 0.85;

    private static readonly JsonSerializerOptions JsonOpts = new()
    {
        WriteIndented = true
    };

    [DllImport("user32.dll")]
    private static extern uint GetDpiForWindow(nint hwnd);

    private static string GetSettingsPath()
    {
        string dir = Path.Combine(
            Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
            "VeloSpace");
        return Path.Combine(dir, "window_state.json");
    }

    public static double GetDpiScale(nint hwnd)
    {
        try
        {
            uint dpi = GetDpiForWindow(hwnd);
            if (dpi >= 72 && dpi <= 480)
            {
                return dpi / 96.0;
            }
        }
        catch
        {
            // Fallback to 100% scale.
        }
        return 1.0;
    }

    public static SavedWindowPlacement? Load()
    {
        try
        {
            string path = GetSettingsPath();
            if (!File.Exists(path))
            {
                return null;
            }
            string json = File.ReadAllText(path);
            SavedWindowPlacement? parsed = JsonSerializer.Deserialize<SavedWindowPlacement>(json);
            if (parsed is null || parsed.Width < 320 || parsed.Height < 240)
            {
                return null;
            }
            return parsed;
        }
        catch
        {
            return null;
        }
    }

    public static void Save(RectInt32 restoredBounds, bool isMaximized)
    {
        if (restoredBounds.Width < 320 || restoredBounds.Height < 240)
        {
            return;
        }

        try
        {
            string path = GetSettingsPath();
            string? dir = Path.GetDirectoryName(path);
            if (!string.IsNullOrEmpty(dir))
            {
                Directory.CreateDirectory(dir);
            }

            var data = new SavedWindowPlacement
            {
                Width = restoredBounds.Width,
                Height = restoredBounds.Height,
                X = restoredBounds.X,
                Y = restoredBounds.Y,
                HasPosition = true,
                IsMaximized = isMaximized
            };
            File.WriteAllText(path, JsonSerializer.Serialize(data, JsonOpts));
        }
        catch
        {
            // Ignore non-fatal persistence errors.
        }
    }

    public static (RectInt32 RestoredBounds, bool ShouldMaximize) ComputeInitialPlacement(AppWindow appWindow, nint hwnd)
    {
        double scale = GetDpiScale(hwnd);
        int minW = (int)Math.Round(MinWidthDip * scale);
        int minH = (int)Math.Round(MinHeightDip * scale);

        SavedWindowPlacement? saved = Load();
        if (saved is not null)
        {
            RectInt32 probeRect = saved.HasPosition
                ? new RectInt32(saved.X, saved.Y, saved.Width, saved.Height)
                : new RectInt32(0, 0, saved.Width, saved.Height);
            DisplayArea display = saved.HasPosition
                ? DisplayArea.GetFromRect(probeRect, DisplayAreaFallback.Primary)
                : DisplayArea.GetFromWindowId(appWindow.Id, DisplayAreaFallback.Primary);
            RectInt32 work = display.WorkArea;

            int effMinW = Math.Min(minW, work.Width);
            int effMinH = Math.Min(minH, work.Height);
            int w = Math.Clamp(saved.Width, effMinW, work.Width);
            int h = Math.Clamp(saved.Height, effMinH, work.Height);

            int x;
            int y;
            if (saved.HasPosition)
            {
                x = Math.Clamp(saved.X, work.X, work.X + Math.Max(0, work.Width - w));
                y = Math.Clamp(saved.Y, work.Y, work.Y + Math.Max(0, work.Height - h));
            }
            else
            {
                x = work.X + Math.Max(0, (work.Width - w) / 2);
                y = work.Y + Math.Max(0, (work.Height - h) / 2);
            }

            return (new RectInt32(x, y, w, h), saved.IsMaximized);
        }

        DisplayArea primary = DisplayArea.GetFromWindowId(appWindow.Id, DisplayAreaFallback.Primary);
        RectInt32 wa = primary.WorkArea;

        int maxDefaultW = Math.Max(480, (int)Math.Round(wa.Width * DefaultMaxWorkAreaRatio));
        int maxDefaultH = Math.Max(360, (int)Math.Round(wa.Height * DefaultMaxWorkAreaRatio));

        int targetW = (int)Math.Round(DefaultWidthDip * scale);
        int targetH = (int)Math.Round(DefaultHeightDip * scale);

        int defW = Math.Clamp(targetW, Math.Min(minW, maxDefaultW), maxDefaultW);
        int defH = Math.Clamp(targetH, Math.Min(minH, maxDefaultH), maxDefaultH);
        int defX = wa.X + Math.Max(0, (wa.Width - defW) / 2);
        int defY = wa.Y + Math.Max(0, (wa.Height - defH) / 2);

        return (new RectInt32(defX, defY, defW, defH), false);
    }
}
