using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using Windows.ApplicationModel.DataTransfer;

namespace VeloSpace.App.Interop;

internal static class ShellHelpers
{
    private const uint SeeMaskNoCloseProcess = 0x00000040;
    private const int SwShowNormal = 1;

    private const uint FoDelete = 0x0003;
    private const ushort FofSilent = 0x0004;
    private const ushort FofNoConfirmation = 0x0010;
    private const ushort FofAllowUndo = 0x0040;
    private const ushort FofNoErrorUi = 0x0400;

    private const uint WmSetIcon = 0x0080;
    private const nint IconSmall = 0;
    private const nint IconBig = 1;
    private const uint ImageIcon = 1;
    private const uint LrLoadFromFile = 0x00000010;
    private const uint LrDefaultSize = 0x00000040;
    private const int SmCxIcon = 11;
    private const int SmCyIcon = 12;
    private const int SmCxSmIcon = 49;
    private const int SmCySmIcon = 50;

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct ShellExecuteInfoW
    {
        public int cbSize;
        public uint fMask;
        public nint hwnd;
        public string? lpVerb;
        public string lpFile;
        public string? lpParameters;
        public string? lpDirectory;
        public int nShow;
        public nint hInstApp;
        public nint lpIDList;
        public string? lpClass;
        public nint hkeyClass;
        public uint dwHotKey;
        public nint hIcon;
        public nint hProcess;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct ShFileOpStructW
    {
        public nint hwnd;
        public uint wFunc;
        public string pFrom;
        public string? pTo;
        public ushort fFlags;
        public int fAnyOperationsAborted;
        public nint hNameMappings;
        public string? lpszProgressTitle;
    }

    [DllImport("shell32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool ShellExecuteExW(ref ShellExecuteInfoW lpExecInfo);

    [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
    private static extern int SHFileOperationW(ref ShFileOpStructW lpFileOp);

    [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
    private static extern uint ExtractIconExW(string lpszFile, int nIconIndex, nint[]? phiconLarge, nint[]? phiconSmall, uint nIcons);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern nint LoadImageW(nint hInst, string name, uint type, int cx, int cy, uint fuLoad);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern nint SendMessageW(nint hWnd, uint msg, nint wParam, nint lParam);

    [DllImport("user32.dll")]
    private static extern int GetSystemMetrics(int nIndex);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool DestroyIcon(nint hIcon);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CloseHandle(nint hObject);

    public static (nint SmallIcon, nint BigIcon) LoadWindowIcons(string? icoPath)
    {
        nint smallIcon = 0;
        nint bigIcon = 0;

        int cxBig = Math.Max(32, GetSystemMetrics(SmCxIcon));
        int cyBig = Math.Max(32, GetSystemMetrics(SmCyIcon));
        int cxSmall = Math.Max(16, GetSystemMetrics(SmCxSmIcon));
        int cySmall = Math.Max(16, GetSystemMetrics(SmCySmIcon));

        if (!string.IsNullOrWhiteSpace(icoPath) && File.Exists(icoPath))
        {
            bigIcon = LoadImageW(0, icoPath, ImageIcon, cxBig, cyBig, LrLoadFromFile);
            if (bigIcon == 0)
            {
                bigIcon = LoadImageW(0, icoPath, ImageIcon, 0, 0, LrLoadFromFile | LrDefaultSize);
            }

            smallIcon = LoadImageW(0, icoPath, ImageIcon, cxSmall, cySmall, LrLoadFromFile);
        }

        if (bigIcon == 0 || smallIcon == 0)
        {
            string? exePath = Environment.ProcessPath;
            if (!string.IsNullOrWhiteSpace(exePath) && File.Exists(exePath))
            {
                nint[] largeArr = new nint[1];
                nint[] smallArr = new nint[1];
                if (ExtractIconExW(exePath, 0, largeArr, smallArr, 1) > 0)
                {
                    if (bigIcon == 0)
                    {
                        bigIcon = largeArr[0];
                    }
                    else if (largeArr[0] != 0)
                    {
                        DestroyIcon(largeArr[0]);
                    }

                    if (smallIcon == 0)
                    {
                        smallIcon = smallArr[0];
                    }
                    else if (smallArr[0] != 0)
                    {
                        DestroyIcon(smallArr[0]);
                    }
                }
            }
        }

        return (smallIcon, bigIcon);
    }

    public static void ApplyWindowIcons(nint hwnd, nint smallIcon, nint bigIcon)
    {
        if (hwnd == 0)
        {
            return;
        }
        if (bigIcon != 0)
        {
            SendMessageW(hwnd, WmSetIcon, IconBig, bigIcon);
        }
        if (smallIcon != 0)
        {
            SendMessageW(hwnd, WmSetIcon, IconSmall, smallIcon);
        }
        else if (bigIcon != 0)
        {
            SendMessageW(hwnd, WmSetIcon, IconSmall, bigIcon);
        }
    }

    public static void DestroyWindowIcon(nint hIcon)
    {
        if (hIcon != 0)
        {
            DestroyIcon(hIcon);
        }
    }

    internal static string QuoteWin32Arg(string arg)
    {
        var sb = new StringBuilder(arg.Length + 4);
        sb.Append('"');
        int backslashes = 0;
        foreach (char ch in arg)
        {
            if (ch == '\\')
            {
                backslashes++;
            }
            else if (ch == '"')
            {
                sb.Append('\\', backslashes * 2 + 1);
                sb.Append('"');
                backslashes = 0;
            }
            else
            {
                if (backslashes > 0)
                {
                    sb.Append('\\', backslashes);
                    backslashes = 0;
                }
                sb.Append(ch);
            }
        }
        if (backslashes > 0)
        {
            sb.Append('\\', backslashes * 2);
        }
        sb.Append('"');
        return sb.ToString();
    }

    public static bool TryRelaunchElevated(string? vspPath, string? scanTargetPath, nint ownerHwnd = 0)
    {
        string? exePath = Environment.ProcessPath;
        if (string.IsNullOrWhiteSpace(exePath))
        {
            return false;
        }

        string arguments;
        if (!string.IsNullOrWhiteSpace(vspPath))
        {
            arguments = $"--elevated-resume {QuoteWin32Arg(vspPath)}";
        }
        else if (!string.IsNullOrWhiteSpace(scanTargetPath))
        {
            arguments = $"--scan {QuoteWin32Arg(scanTargetPath)}";
        }
        else
        {
            arguments = string.Empty;
        }

        var sei = new ShellExecuteInfoW
        {
            cbSize = Marshal.SizeOf<ShellExecuteInfoW>(),
            fMask = SeeMaskNoCloseProcess,
            hwnd = ownerHwnd,
            lpVerb = "runas",
            lpFile = exePath,
            lpParameters = string.IsNullOrEmpty(arguments) ? null : arguments,
            lpDirectory = Path.GetDirectoryName(exePath),
            nShow = SwShowNormal
        };

        if (!ShellExecuteExW(ref sei))
        {
            return false;
        }

        if (sei.hProcess != 0)
        {
            CloseHandle(sei.hProcess);
        }
        return true;
    }

    public static void CopyTextToClipboard(string text)
    {
        if (string.IsNullOrWhiteSpace(text))
        {
            return;
        }

        try
        {
            var package = new DataPackage();
            package.SetText(text);
            Clipboard.SetContent(package);
            Clipboard.Flush();
        }
        catch
        {
            // Ignore transient clipboard lock failures.
        }
    }

    public static void OpenInExplorer(string fullPath)
    {
        if (string.IsNullOrWhiteSpace(fullPath))
        {
            return;
        }

        try
        {
            string normalized = fullPath.Trim();
            if (Directory.Exists(normalized))
            {
                Process.Start(new ProcessStartInfo
                {
                    FileName = "explorer.exe",
                    Arguments = QuoteWin32Arg(normalized),
                    UseShellExecute = true
                });
            }
            else if (File.Exists(normalized))
            {
                Process.Start(new ProcessStartInfo
                {
                    FileName = "explorer.exe",
                    Arguments = $"/select,{QuoteWin32Arg(normalized)}",
                    UseShellExecute = true
                });
            }
            else
            {
                string? parent = Path.GetDirectoryName(normalized);
                if (!string.IsNullOrWhiteSpace(parent) && Directory.Exists(parent))
                {
                    Process.Start(new ProcessStartInfo
                    {
                        FileName = "explorer.exe",
                        Arguments = QuoteWin32Arg(parent),
                        UseShellExecute = true
                    });
                }
            }
        }
        catch
        {
            // Ignore shell launch failures.
        }
    }

    public static void OpenInTerminal(string fullPath)
    {
        if (string.IsNullOrWhiteSpace(fullPath))
        {
            return;
        }

        string targetDir = Directory.Exists(fullPath)
            ? fullPath
            : (Path.GetDirectoryName(fullPath) ?? Environment.GetFolderPath(Environment.SpecialFolder.UserProfile));

        try
        {
            Process.Start(new ProcessStartInfo
            {
                FileName = "wt.exe",
                Arguments = $"-d {QuoteWin32Arg(targetDir)}",
                UseShellExecute = true
            });
        }
        catch
        {
            try
            {
                Process.Start(new ProcessStartInfo
                {
                    FileName = "powershell.exe",
                    WorkingDirectory = targetDir,
                    UseShellExecute = true
                });
            }
            catch
            {
                // Ignore fallback failure.
            }
        }
    }

    public static bool MoveToRecycleBin(string fullPath, nint ownerHwnd = 0)
    {
        return ExecuteShDelete(fullPath, allowUndo: true, ownerHwnd);
    }

    public static bool PermanentDelete(string fullPath, nint ownerHwnd = 0)
    {
        if (ExecuteShDelete(fullPath, allowUndo: false, ownerHwnd))
        {
            return true;
        }

        // Direct fallback for long paths or non-shell targets.
        try
        {
            if (File.Exists(fullPath))
            {
                File.SetAttributes(fullPath, FileAttributes.Normal);
                File.Delete(fullPath);
                return !File.Exists(fullPath);
            }
            if (Directory.Exists(fullPath))
            {
                Directory.Delete(fullPath, recursive: true);
                return !Directory.Exists(fullPath);
            }
        }
        catch
        {
            return false;
        }
        return false;
    }

    private static bool ExecuteShDelete(string fullPath, bool allowUndo, nint ownerHwnd)
    {
        if (string.IsNullOrWhiteSpace(fullPath))
        {
            return false;
        }

        string trimmed = fullPath.TrimEnd('\\');
        if (trimmed.Length <= 2 && trimmed.EndsWith(':'))
        {
            // Never permit deleting a drive root.
            return false;
        }

        var op = new ShFileOpStructW
        {
            hwnd = ownerHwnd,
            wFunc = FoDelete,
            pFrom = trimmed + "\0\0",
            pTo = null,
            fFlags = (ushort)((allowUndo ? FofAllowUndo : 0) | FofNoConfirmation | FofSilent | FofNoErrorUi),
            fAnyOperationsAborted = 0,
            hNameMappings = 0,
            lpszProgressTitle = null
        };

        int rc = SHFileOperationW(ref op);
        return rc == 0 && op.fAnyOperationsAborted == 0;
    }

    public static string FormatBytes(ulong bytes)
    {
        const double Kb = 1024.0;
        const double Mb = Kb * 1024.0;
        const double Gb = Mb * 1024.0;
        const double Tb = Gb * 1024.0;

        if (bytes >= Tb) return $"{bytes / Tb:F2} TB";
        if (bytes >= Gb) return $"{bytes / Gb:F2} GB";
        if (bytes >= Mb) return $"{bytes / Mb:F1} MB";
        if (bytes >= Kb) return $"{bytes / Kb:F1} KB";
        return $"{bytes} B";
    }

    public static string FormatCount(ulong count) => count.ToString("N0");

    public static string FormatUnixSeconds(long unixSec)
    {
        if (unixSec <= 0)
        {
            return "-";
        }
        try
        {
            return DateTimeOffset.FromUnixTimeSeconds(unixSec).ToLocalTime().ToString("yyyy-MM-dd HH:mm");
        }
        catch
        {
            return "-";
        }
    }

    public static string FormatUnixMilliseconds(long unixMs)
    {
        if (unixMs <= 0)
        {
            return "Unknown time";
        }
        try
        {
            return DateTimeOffset.FromUnixTimeMilliseconds(unixMs).ToLocalTime().ToString("yyyy-MM-dd HH:mm");
        }
        catch
        {
            return "Unknown time";
        }
    }
}
