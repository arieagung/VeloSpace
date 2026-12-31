using Microsoft.UI.Xaml;
using VeloSpace.App.Interop;
using VeloSpace.App.Views;

namespace VeloSpace.App;

public sealed partial class App : Application
{
    private Window? _mainWindow;

    public App()
    {
        InitializeComponent();
        UnhandledException += OnAppUnhandledException;
        _ = EngineSessionSafeHandle.InitRuntime();
    }

    private static void OnAppUnhandledException(object sender, Microsoft.UI.Xaml.UnhandledExceptionEventArgs e)
    {
        try
        {
            string dir = Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                "VeloSpace");
            Directory.CreateDirectory(dir);
            File.AppendAllText(
                Path.Combine(dir, "last_error.log"),
                $"[{DateTimeOffset.Now:O}] {e.Message}\n{e.Exception}\n\n");
        }
        catch
        {
            // Ignore logging error.
        }
    }

    protected override void OnLaunched(LaunchActivatedEventArgs args)
    {
        (string? scanPath, string? elevatedResumeVsp) = ParseCommandLine(Environment.GetCommandLineArgs());
        _mainWindow = new MainWindow(scanPath, elevatedResumeVsp);
        _mainWindow.Activate();
    }

    private static (string? ScanPath, string? ElevatedResumeVsp) ParseCommandLine(string[] args)
    {
        string? scanPath = null;
        string? elevatedResumeVsp = null;

        for (int i = 1; i < args.Length; i++)
        {
            string arg = args[i];
            if (string.Equals(arg, "--scan", StringComparison.OrdinalIgnoreCase) && i + 1 < args.Length)
            {
                scanPath = args[++i];
            }
            else if (arg.StartsWith("--scan=", StringComparison.OrdinalIgnoreCase))
            {
                scanPath = arg["--scan=".Length..].Trim('"');
            }
            else if (string.Equals(arg, "--elevated-resume", StringComparison.OrdinalIgnoreCase) && i + 1 < args.Length)
            {
                elevatedResumeVsp = args[++i];
            }
            else if (arg.StartsWith("--elevated-resume=", StringComparison.OrdinalIgnoreCase))
            {
                elevatedResumeVsp = arg["--elevated-resume=".Length..].Trim('"');
            }
            else if (!arg.StartsWith("--", StringComparison.Ordinal) && scanPath is null && (Directory.Exists(arg) || File.Exists(arg)))
            {
                scanPath = arg;
            }
        }

        return (scanPath, elevatedResumeVsp);
    }
}
