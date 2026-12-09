using System;
using System.Collections.Generic;
using System.Linq;
using System.Runtime.CompilerServices;
using System.Threading.Tasks;
using Godot;
using HarmonyLib;
using MegaCrit.Sts2.Core.AutoSlay.Helpers;
using MegaCrit.Sts2.Core.CardSelection;
using MegaCrit.Sts2.Core.Context;
using MegaCrit.Sts2.Core.Entities.Players;
using MegaCrit.Sts2.Core.Entities.RestSite;
using MegaCrit.Sts2.Core.Nodes.CommonUi;
using MegaCrit.Sts2.Core.Nodes.RestSite;
using MegaCrit.Sts2.Core.Nodes.Rooms;
using MegaCrit.Sts2.Core.Nodes.Screens.CardSelection;
using MegaCrit.Sts2.Core.Rooms;
using MegaCrit.Sts2.Core.Runs;

namespace SpireMentor;

internal static partial class SimScreenAdvice
{
    private static SimScreenDecision? DescribeObservedRestSite(bool witnessOnly)
    {
        RunState? run = RunManager.Instance.DebugOnlyGetState();
        if (Engine.GetMainLoop() is not SceneTree tree || !IsCurrentRoom(run, RoomType.RestSite) ||
            run == null || LocalContext.GetMe(run) is not Player player ||
            tree.Root.GetNodeOrNull<NRestSiteRoom>(RestSiteRoomPath) is not { } room ||
            !GodotObject.IsInstanceValid(room) || !room.IsVisibleInTree())
            return null;

        var proceed = room.ProceedButton;
        bool canLeave = proceed != null && GodotObject.IsInstanceValid(proceed) &&
            proceed.IsVisibleInTree() && proceed.IsEnabled;
        var nodes = new List<Control?> { canLeave ? proceed : null };
        var labels = new List<string> { "Leave rest site" };
        var options = new List<Dictionary<string, object?>>();
        foreach (var button in UiHelper.FindAll<NRestSiteButton>(room))
        {
            if (!GodotObject.IsInstanceValid(button) || !button.IsVisibleInTree() ||
                !button.IsEnabled || !button.Option.IsEnabled || !room.Options.Contains(button.Option))
                continue;
            string label = button.Option.Title.GetFormattedText();
            options.Add(new()
            {
                ["index"] = nodes.Count,
                ["option_index"] = SimRestOptionSlot.Of(room, button.Option),
                ["id"] = button.Option.OptionId,
                ["name"] = label,
                ["instance_id"] = SpireMindCurrent.HandInstance(button.Option),
            });
            nodes.Add(button);
            labels.Add(label);
        }
        return options.Count == 0 && !canLeave ? null : ObservedRestScreen(
            "rest_site", room, run, player, witnessOnly, options, new(), nodes, labels, canLeave, false);
    }

    private static SimScreenDecision? DescribeObservedSmith(NCardGridSelectionScreen screen, bool witnessOnly)
    {
        RunState? run = RunManager.Instance.DebugOnlyGetState();
        if (screen is not NDeckUpgradeSelectScreen || run == null || !IsCurrentRoom(run, RoomType.RestSite) ||
            !SpireMindSmithSelection.IsPending(run) || LocalContext.GetMe(run) is not Player player)
            return null;
        if (ObservedSelectionPrefs(screen) is not { } prefs ||
            prefs.Prompt.LocEntryKey != CardSelectorPrefs.UpgradeSelectionPrompt.LocEntryKey ||
            prefs.MinSelect != 1 || prefs.MaxSelect != 1 || !prefs.Cancelable || SelectedCount(screen) != 0)
            return null;
        var choices = ObservedDeckChoices(screen, player, card => card.IsUpgradable);
        return choices is not { } valid ? null : ObservedRestScreen(
            "rest_upgrade", screen, run, player, witnessOnly,
            new(), valid.Rows, valid.Nodes, valid.Labels, false, prefs.Cancelable);
    }

    private static SimScreenDecision? ObservedRestScreen(string context, GodotObject screen,
        RunState run, Player player, bool witnessOnly, List<Dictionary<string, object?>> options,
        List<Dictionary<string, object?>> cards, List<Control?> nodes, List<string> labels,
        bool canLeave, bool canCancel)
    {
        var history = run.CurrentMapPointHistoryEntry;
        if (history == null)
            return null;
        var state = new Dictionary<string, object>
        {
            ["type"] = context == "rest_site" ? "rest_site" : "card_select",
            ["rest_options"] = options,
            ["rest_cards"] = cards,
            ["rest_taken"] = history.GetEntry(player.NetId).RestSiteChoices.ToArray(),
            ["rest_can_leave"] = canLeave,
            ["rest_can_cancel"] = canCancel,
            ["rest_witness"] = new
            {
                Floor = run.TotalFloor,
                Hp = player.Creature.CurrentHp,
                MaxHp = player.Creature.MaxHp,
                Gold = player.Gold,
                Potions = player.PotionSlots.Select(p => p?.Id.Entry).ToArray(),
                Relics = player.Relics.Select(r => r.Id.Entry).ToArray(),
                Deck = player.Deck.Cards.Select(card => new
                {
                    Id = SpireMindCurrent.HandInstance(card),
                    card.CurrentUpgradeLevel,
                    Enchantment = card.Enchantment?.Id.Entry,
                    Amount = card.Enchantment?.Amount,
                }).ToArray(),
            },
        };
        string signature = SpireMindCurrent.RestKey(context, state);
        state.Remove("rest_witness");
        if (!witnessOnly)
            SimStateExtractor.ApplyEnvelope(state, run, player, nativeCurrent: true);
        return new SimScreenDecision
        {
            AdviceFor = context,
            State = state,
            Signature = signature,
            Screen = screen,
            ScreenName = screen.GetType().Name,
            OptionCount = nodes.Count,
            OptionNodes = nodes,
            OptionLabels = labels,
        };
    }
}

[HarmonyPatch(typeof(SmithRestSiteOption), nameof(SmithRestSiteOption.OnSelect))]
internal static class SpireMindSmithSelection
{
    private sealed record Pending(int Floor, Task<bool> Selection);
    private static readonly ConditionalWeakTable<RunState, Pending> Visits = new();

    internal static bool IsPending(RunState run) =>
        Visits.TryGetValue(run, out var selection) && selection.Floor == run.TotalFloor &&
        !selection.Selection.IsCompleted;

    [HarmonyPostfix]
    private static void Postfix(Task<bool> __result)
    {
        // Merely observe the task already started by manual input. An
        // unrelated upgrade grid in this room is not a Smith decision.
        if (RunManager.Instance.DebugOnlyGetState() is { } run && !SimMp.IsMultiplayer)
        {
            Visits.Remove(run);
            Visits.Add(run, new(run.TotalFloor, __result));
        }
    }
}

[HarmonyPatch]
internal static class SpireMindRestChanges
{
    private static IEnumerable<System.Reflection.MethodBase> TargetMethods()
    {
        yield return AccessTools.Method(typeof(NRestSiteRoom), "AfterSelectingOption");
        yield return AccessTools.Method(typeof(NDeckUpgradeSelectScreen), "OnCardClicked");
    }

    [HarmonyPostfix]
    private static void Postfix()
    {
        try
        {
            if (RunManager.Instance.DebugOnlyGetState()?.CurrentRoom?.RoomType == RoomType.RestSite)
                SimAdvisor.Instance.OnSpireMindObservedScreenChange();
        }
        catch (Exception ex)
        {
            Logger.Log($"[SpireMind] Rest site observation invalidation failed: {ex.Message}");
        }
    }
}
