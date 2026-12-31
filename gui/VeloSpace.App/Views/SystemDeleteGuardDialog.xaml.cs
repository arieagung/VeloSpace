using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using VeloSpace.App.Interop;
using VeloSpace.App.ViewModels;

namespace VeloSpace.App.Views;

internal sealed partial class SystemDeleteGuardDialog : ContentDialog
{
    public SystemDeleteGuardDialog(string targetPath, bool permanentDelete)
    {
        InitializeComponent();
        TargetPathText.Text = targetPath;
        ActionSummaryText.Text = permanentDelete
            ? "Requested action: Permanent Delete (bypasses Recycle Bin)."
            : "Requested action: Move to Recycle Bin.";
    }

    private void OnConfirmationInputChanged(object sender, RoutedEventArgs e)
    {
        UpdateUnlockState();
    }

    private void OnConfirmationInputChanged(object sender, TextChangedEventArgs e)
    {
        UpdateUnlockState();
    }

    private void UpdateUnlockState()
    {
        bool checkedRisk = MaintenanceModeCheck.IsChecked == true;
        bool phraseOk = string.Equals(ConfirmPhraseBox.Text.Trim(), "DELETE SYSTEM", StringComparison.Ordinal);
        IsPrimaryButtonEnabled = checkedRisk && phraseOk;
    }

    public static async Task<bool> ConfirmSystemDeleteAsync(XamlRoot xamlRoot, string targetPath, bool permanentDelete)
    {
        var dialog = new SystemDeleteGuardDialog(targetPath, permanentDelete)
        {
            XamlRoot = xamlRoot
        };
        ContentDialogResult result = await dialog.ShowAsync();
        return result == ContentDialogResult.Primary;
    }

    public static MenuFlyout BuildNodeContextFlyout(
        MainWorkspaceViewModel vm,
        TreeRowData row,
        XamlRoot? xamlRoot,
        nint ownerHwnd)
    {
        var flyout = new MenuFlyout();
        string fullPath = vm.CurrentSession?.GetNodeFullPath(row.NodeIdx) ?? row.Name;
        string displayName = string.IsNullOrWhiteSpace(row.Name) ? fullPath : row.Name;
        bool isRoot = row.NodeIdx == 0;

        if (row.IsDir)
        {
            var zoomItem = new MenuFlyoutItem
            {
                Text = "Zoom Treemap Here",
                Icon = new FontIcon { Glyph = "\uE8A3" }
            };
            zoomItem.Click += (_, _) => vm.ZoomTreemapTo(row.NodeIdx);
            flyout.Items.Add(zoomItem);
            flyout.Items.Add(new MenuFlyoutSeparator());
        }

        if (row.IsDir && !isRoot)
        {
            var exclNode = new MenuFlyoutItem
            {
                Text = "Exclude This Folder Now",
                Icon = new FontIcon { Glyph = "\uE711" }
            };
            exclNode.Click += (_, _) => vm.ExcludeNodeLive(row.NodeIdx);
            flyout.Items.Add(exclNode);

            if (!string.IsNullOrWhiteSpace(row.Name))
            {
                var exclAll = new MenuFlyoutItem
                {
                    Text = $"Exclude All Folders Named \"{row.Name}\"",
                    Icon = new FontIcon { Glyph = "\uE8EC" }
                };
                exclAll.Click += (_, _) => vm.ExcludeFolderNameLive(row.Name);
                flyout.Items.Add(exclAll);
            }

            flyout.Items.Add(new MenuFlyoutSeparator());
        }

        var openExplorer = new MenuFlyoutItem
        {
            Text = "Open in File Explorer",
            Icon = new FontIcon { Glyph = "\uEC50" }
        };
        openExplorer.Click += (_, _) => ShellHelpers.OpenInExplorer(fullPath);
        flyout.Items.Add(openExplorer);

        var openTerminal = new MenuFlyoutItem
        {
            Text = "Open in Windows Terminal",
            Icon = new FontIcon { Glyph = "\uE756" }
        };
        openTerminal.Click += (_, _) => ShellHelpers.OpenInTerminal(fullPath);
        flyout.Items.Add(openTerminal);

        var copyPath = new MenuFlyoutItem
        {
            Text = "Copy Path",
            Icon = new FontIcon { Glyph = "\uE8C8" }
        };
        copyPath.Click += (_, _) => ShellHelpers.CopyTextToClipboard(fullPath);
        flyout.Items.Add(copyPath);

        if (!isRoot)
        {
            flyout.Items.Add(new MenuFlyoutSeparator());

            if (row.IsSystemProtected)
            {
                var protectedRecycle = new MenuFlyoutItem
                {
                    Text = "Move to Recycle Bin (Protected Windows System Component)",
                    IsEnabled = false,
                    Icon = new FontIcon { Glyph = "\uE74D" }
                };
                flyout.Items.Add(protectedRecycle);

                var protectedPerm = new MenuFlyoutItem
                {
                    Text = "Permanent Delete (Protected Windows System Component)",
                    IsEnabled = false,
                    Icon = new FontIcon { Glyph = "\uE74D" }
                };
                flyout.Items.Add(protectedPerm);

                var advSub = new MenuFlyoutSubItem
                {
                    Text = "Advanced Maintenance Mode",
                    Icon = new FontIcon { Glyph = "\uE7BA" }
                };

                var unlockRecycle = new MenuFlyoutItem
                {
                    Text = $"Move \"{displayName}\" to Recycle Bin..."
                };
                unlockRecycle.Click += async (_, _) =>
                {
                    if (xamlRoot is null) return;
                    if (await ConfirmSystemDeleteAsync(xamlRoot, fullPath, permanentDelete: false))
                    {
                        if (ShellHelpers.MoveToRecycleBin(fullPath, ownerHwnd))
                        {
                            vm.MarkNodeDeleted(row.NodeIdx);
                        }
                    }
                };
                advSub.Items.Add(unlockRecycle);

                var unlockPerm = new MenuFlyoutItem
                {
                    Text = $"Permanent Delete \"{displayName}\"..."
                };
                unlockPerm.Click += async (_, _) =>
                {
                    if (xamlRoot is null) return;
                    if (await ConfirmSystemDeleteAsync(xamlRoot, fullPath, permanentDelete: true))
                    {
                        if (ShellHelpers.PermanentDelete(fullPath, ownerHwnd))
                        {
                            vm.MarkNodeDeleted(row.NodeIdx);
                        }
                    }
                };
                advSub.Items.Add(unlockPerm);
                flyout.Items.Add(advSub);
            }
            else
            {
                var recycleItem = new MenuFlyoutItem
                {
                    Text = "Move to Recycle Bin",
                    Icon = new FontIcon { Glyph = "\uE74D" }
                };
                recycleItem.Click += (_, _) =>
                {
                    if (ShellHelpers.MoveToRecycleBin(fullPath, ownerHwnd))
                    {
                        vm.MarkNodeDeleted(row.NodeIdx);
                    }
                };
                flyout.Items.Add(recycleItem);

                var permItem = new MenuFlyoutItem
                {
                    Text = "Permanent Delete",
                    Icon = new FontIcon { Glyph = "\uE74D" }
                };
                permItem.Click += async (_, _) =>
                {
                    if (xamlRoot is not null)
                    {
                        var confirm = new ContentDialog
                        {
                            XamlRoot = xamlRoot,
                            Title = "Confirm Permanent Delete",
                            Content = $"Permanently delete \"{fullPath}\"?\nThis bypasses the Recycle Bin and cannot be undone.",
                            PrimaryButtonText = "Delete Permanently",
                            CloseButtonText = "Cancel",
                            DefaultButton = ContentDialogButton.Close
                        };
                        if (await confirm.ShowAsync() != ContentDialogResult.Primary)
                        {
                            return;
                        }
                    }
                    if (ShellHelpers.PermanentDelete(fullPath, ownerHwnd))
                    {
                        vm.MarkNodeDeleted(row.NodeIdx);
                    }
                };
                flyout.Items.Add(permItem);
            }
        }

        return flyout;
    }
}
