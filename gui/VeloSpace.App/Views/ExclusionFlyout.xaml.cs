using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using VeloSpace.App.Interop;
using VeloSpace.App.ViewModels;
using Windows.Storage.Pickers;
using Windows.System;
using WinRT.Interop;

namespace VeloSpace.App.Views;

internal sealed partial class ExclusionFlyout : UserControl
{
    private MainWorkspaceViewModel? _vm;
    private nint _ownerHwnd;

    public ExclusionFlyout()
    {
        InitializeComponent();
    }

    public void AttachViewModel(MainWorkspaceViewModel vm, nint ownerHwnd = 0)
    {
        _vm = vm;
        _ownerHwnd = ownerHwnd;
        RulesListView.ItemsSource = _vm.Exclusions.Rules;
        _vm.Exclusions.PropertyChanged += (_, _) => SyncSummary();
        _vm.Exclusions.Rules.CollectionChanged += (_, _) => SyncSummary();
        SyncSummary();
    }

    public void SyncSummary()
    {
        if (_vm is null) return;
        ExcludedSummaryText.Text = _vm.Exclusions.TotalExcludedLabel;
        EmptyStateText.Visibility = _vm.Exclusions.Rules.Count == 0
            ? Visibility.Visible
            : Visibility.Collapsed;
    }

    private void OnPatternKeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (e.Key == VirtualKey.Enter)
        {
            TryAddRule();
            e.Handled = true;
        }
    }

    private void OnAddRuleClick(object sender, RoutedEventArgs e)
    {
        TryAddRule();
    }

    private async void OnBrowseFolderClick(object sender, RoutedEventArgs e)
    {
        if (_vm is null || _ownerHwnd == 0) return;

        var picker = new FolderPicker
        {
            SuggestedStartLocation = PickerLocationId.ComputerFolder
        };
        picker.FileTypeFilter.Add("*");
        InitializeWithWindow.Initialize(picker, _ownerHwnd);

        Windows.Storage.StorageFolder? folder = await picker.PickSingleFolderAsync();
        if (folder is not null && !string.IsNullOrWhiteSpace(folder.Path))
        {
            _vm.AddExclusionRule(folder.Path.Trim(), EngineConstants.ExclusionKindPathPrefix);
            SyncSummary();
        }
    }

    private void TryAddRule()
    {
        if (_vm is null) return;
        (string pattern, uint kind) = ParseSimpleRule(PatternInputBox.Text);
        if (string.IsNullOrEmpty(pattern)) return;

        _vm.AddExclusionRule(pattern, kind);
        PatternInputBox.Text = string.Empty;
        SyncSummary();
    }

    internal static (string Pattern, uint RuleKind) ParseSimpleRule(string rawInput)
    {
        string trimmed = rawInput.Trim();
        if (trimmed.Length >= 2 && trimmed[0] == '"' && trimmed[^1] == '"')
        {
            trimmed = trimmed[1..^1].Trim();
        }
        if (string.IsNullOrEmpty(trimmed))
        {
            return (string.Empty, EngineConstants.ExclusionKindFolderName);
        }

        if (trimmed.Contains('*') || trimmed.Contains('?'))
        {
            return (trimmed, EngineConstants.ExclusionKindGlob);
        }

        if (trimmed.Contains(':') || trimmed.Contains('\\') || trimmed.Contains('/'))
        {
            return (trimmed, EngineConstants.ExclusionKindPathPrefix);
        }

        return (trimmed, EngineConstants.ExclusionKindFolderName);
    }

    private void OnRemoveRuleClick(object sender, RoutedEventArgs e)
    {
        if (_vm is null) return;
        if (sender is FrameworkElement fe && fe.DataContext is ExclusionRuleViewItem item)
        {
            _vm.RemoveExclusionRule(item);
            SyncSummary();
        }
    }
}
