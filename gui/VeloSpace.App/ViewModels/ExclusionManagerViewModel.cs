using System.Collections.ObjectModel;
using CommunityToolkit.Mvvm.ComponentModel;
using VeloSpace.App.Interop;

namespace VeloSpace.App.ViewModels;

internal sealed class ExclusionRuleViewItem : ObservableObject
{
    public uint RuleId { get; init; }
    public uint RuleKind { get; init; }
    public string Pattern { get; init; } = string.Empty;
    public bool IsPendingPreScan { get; init; }

    private ulong _excludedBytes;
    public ulong ExcludedBytes
    {
        get => _excludedBytes;
        set
        {
            if (SetProperty(ref _excludedBytes, value))
            {
                OnPropertyChanged(nameof(ExcludedBytesLabel));
            }
        }
    }

    public string KindLabel => RuleKind switch
    {
        EngineConstants.ExclusionKindExactNode => "Path",
        EngineConstants.ExclusionKindPathPrefix => "Path",
        EngineConstants.ExclusionKindFolderName => "Folder",
        EngineConstants.ExclusionKindGlob => "Wildcard",
        _ => "Rule"
    };

    public string ExcludedBytesLabel => IsPendingPreScan
        ? "Pre-scan rule"
        : ShellHelpers.FormatBytes(ExcludedBytes);
}

internal sealed partial class ExclusionManagerViewModel : ObservableObject
{
    private readonly List<(uint RuleKind, string Pattern)> _pendingPreScanRules = new();
    private uint _pendingIdSeq = 1;

    public ObservableCollection<ExclusionRuleViewItem> Rules { get; } = new();

    private int _ruleCount;
    public int RuleCount { get => _ruleCount; set => SetProperty(ref _ruleCount, value); }

    private string _buttonLabel = "Exclusions (0)";
    public string ButtonLabel { get => _buttonLabel; set => SetProperty(ref _buttonLabel, value); }

    private string _totalExcludedLabel = "0 B excluded";
    public string TotalExcludedLabel { get => _totalExcludedLabel; set => SetProperty(ref _totalExcludedLabel, value); }

    public void RefreshFromSession(EngineSessionSafeHandle? session, ulong telemetryExcludedBytes = 0)
    {
        if (session is null || session.IsInvalid || session.IsClosed)
        {
            for (int i = Rules.Count - 1; i >= 0; i--)
            {
                ExclusionRuleViewItem existing = Rules[i];
                if (!existing.IsPendingPreScan ||
                    !_pendingPreScanRules.Exists(r =>
                        r.RuleKind == existing.RuleKind &&
                        string.Equals(r.Pattern, existing.Pattern, StringComparison.OrdinalIgnoreCase)))
                {
                    Rules.RemoveAt(i);
                }
            }

            for (int targetIdx = 0; targetIdx < _pendingPreScanRules.Count; targetIdx++)
            {
                (uint kind, string pat) = _pendingPreScanRules[targetIdx];
                int existingIdx = -1;
                for (int j = 0; j < Rules.Count; j++)
                {
                    if (Rules[j].IsPendingPreScan &&
                        Rules[j].RuleKind == kind &&
                        string.Equals(Rules[j].Pattern, pat, StringComparison.OrdinalIgnoreCase))
                    {
                        existingIdx = j;
                        break;
                    }
                }

                if (existingIdx >= 0)
                {
                    if (existingIdx != targetIdx)
                    {
                        Rules.Move(existingIdx, targetIdx);
                    }
                }
                else
                {
                    Rules.Insert(targetIdx, new ExclusionRuleViewItem
                    {
                        RuleId = _pendingIdSeq++,
                        RuleKind = kind,
                        Pattern = pat,
                        ExcludedBytes = 0,
                        IsPendingPreScan = true
                    });
                }
            }

            RuleCount = Rules.Count;
            ButtonLabel = $"Exclusions ({RuleCount})";
            TotalExcludedLabel = "Pending pre-scan rules";
            return;
        }

        IReadOnlyList<ExclusionRuleDto> list = session.ListExclusions();
        var activeIds = new HashSet<uint>(list.Count);
        foreach (ExclusionRuleDto r in list)
        {
            activeIds.Add(r.RuleId);
        }

        for (int i = Rules.Count - 1; i >= 0; i--)
        {
            ExclusionRuleViewItem existing = Rules[i];
            if (existing.IsPendingPreScan || !activeIds.Contains(existing.RuleId))
            {
                Rules.RemoveAt(i);
            }
        }

        ulong sum = 0;
        for (int targetIdx = 0; targetIdx < list.Count; targetIdx++)
        {
            ExclusionRuleDto r = list[targetIdx];
            sum += r.ExcludedBytes;

            int existingIdx = -1;
            for (int j = 0; j < Rules.Count; j++)
            {
                if (!Rules[j].IsPendingPreScan && Rules[j].RuleId == r.RuleId)
                {
                    existingIdx = j;
                    break;
                }
            }

            if (existingIdx >= 0)
            {
                if (existingIdx != targetIdx)
                {
                    Rules.Move(existingIdx, targetIdx);
                }
                Rules[targetIdx].ExcludedBytes = r.ExcludedBytes;
            }
            else
            {
                Rules.Insert(targetIdx, new ExclusionRuleViewItem
                {
                    RuleId = r.RuleId,
                    RuleKind = r.RuleKind,
                    Pattern = r.Pattern,
                    ExcludedBytes = r.ExcludedBytes,
                    IsPendingPreScan = false
                });
            }
        }

        ulong displayBytes = telemetryExcludedBytes > 0 ? telemetryExcludedBytes : sum;
        RuleCount = Rules.Count;
        ButtonLabel = $"Exclusions ({RuleCount})";
        TotalExcludedLabel = $"{ShellHelpers.FormatBytes(displayBytes)} excluded";
    }

    public bool ExcludeNodeLive(EngineSessionSafeHandle? session, uint nodeIdx)
    {
        if (session is null || session.IsInvalid || session.IsClosed || nodeIdx == EngineConstants.NoNode)
        {
            return false;
        }
        int rc = session.ExcludeNodeLive(nodeIdx);
        if (rc >= 0)
        {
            RefreshFromSession(session);
            return true;
        }
        return false;
    }

    public bool AddRule(EngineSessionSafeHandle? session, string pattern, uint ruleKind)
    {
        string trimmed = pattern.Trim();
        if (string.IsNullOrEmpty(trimmed))
        {
            return false;
        }

        if (session is null || session.IsInvalid || session.IsClosed)
        {
            if (!_pendingPreScanRules.Exists(r => r.RuleKind == ruleKind && string.Equals(r.Pattern, trimmed, StringComparison.OrdinalIgnoreCase)))
            {
                _pendingPreScanRules.Add((ruleKind, trimmed));
            }
            RefreshFromSession(null);
            return true;
        }

        int rc = session.ExcludePatternLive(trimmed, ruleKind);
        if (rc >= 0)
        {
            RefreshFromSession(session);
            return true;
        }
        return false;
    }

    public bool RemoveRule(EngineSessionSafeHandle? session, ExclusionRuleViewItem item)
    {
        if (item.IsPendingPreScan || session is null || session.IsInvalid || session.IsClosed)
        {
            _pendingPreScanRules.RemoveAll(r =>
                r.RuleKind == item.RuleKind &&
                string.Equals(r.Pattern, item.Pattern, StringComparison.OrdinalIgnoreCase));
            RefreshFromSession(session);
            return true;
        }

        if (session.UnexcludeRuleLive(item.RuleId))
        {
            RefreshFromSession(session);
            return true;
        }
        return false;
    }

    public void ApplyPendingRulesToNewSession(EngineSessionSafeHandle session)
    {
        if (_pendingPreScanRules.Count == 0)
        {
            return;
        }
        foreach ((uint kind, string pat) in _pendingPreScanRules)
        {
            _ = session.ExcludePatternLive(pat, kind);
        }
        RefreshFromSession(session);
    }
}
