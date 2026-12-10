using System;
using System.Collections.Generic;
using System.Linq;
using System.Reflection;
using System.Text.Json.Nodes;
using Godot;
using HarmonyLib;
using MegaCrit.Sts2.Core.CardSelection;
using MegaCrit.Sts2.Core.Combat;
using MegaCrit.Sts2.Core.Context;
using MegaCrit.Sts2.Core.Entities.Actions;
using MegaCrit.Sts2.Core.GameActions;
using MegaCrit.Sts2.Core.Models;
using MegaCrit.Sts2.Core.Nodes.Combat;
using MegaCrit.Sts2.Core.Runs;

namespace SpireMentor;

internal static partial class SimScreenAdvice
{
    private static readonly FieldInfo? CombatChoicePrefs =
        typeof(NPlayerHand).GetField("_prefs", BindingFlags.Instance | BindingFlags.NonPublic);
    private static readonly FieldInfo? CombatChoiceSelected =
        typeof(NPlayerHand).GetField("_selectedCards", BindingFlags.Instance | BindingFlags.NonPublic);

    internal static bool IsSpireMindCombatChoiceActive(NPlayerHand hand) =>
        hand is { CurrentMode: NPlayerHand.Mode.UpgradeSelect or NPlayerHand.Mode.SimpleSelect } &&
        GodotObject.IsInstanceValid(hand) && hand.IsVisibleInTree() &&
        SpireMindCombatChoicePlay.Current() != null;

    private static SimScreenDecision? DescribeObservedCombatChoice(bool witnessOnly)
    {
        if (NPlayerHand.Instance is not { } hand ||
            hand.CurrentMode is not (NPlayerHand.Mode.UpgradeSelect or NPlayerHand.Mode.SimpleSelect) ||
            !GodotObject.IsInstanceValid(hand) || !hand.IsVisibleInTree() ||
            SpireMindCombatChoicePlay.Current() is not { } pending ||
            CombatManager.Instance.DebugOnlyGetState() is not { } combat ||
            RunManager.Instance.DebugOnlyGetState() is not { } run ||
            LocalContext.GetMe(run) is not { PlayerCombatState: { } pcs } player ||
            CombatChoicePrefs?.GetValue(hand) is not CardSelectorPrefs prefs ||
            CombatChoiceSelected?.GetValue(hand) is not System.Collections.IEnumerable selected ||
            selected.Cast<object>().Any() || prefs.MinSelect != 1 || prefs.MaxSelect != 1 ||
            prefs.Cancelable || (pending.Kind == "upgrade") != (hand.CurrentMode == NPlayerHand.Mode.UpgradeSelect) ||
            prefs.Prompt.LocEntryKey != (pending.Kind == "upgrade"
                ? "CHOOSE_CARD_UPGRADE_HEADER"
                : CardSelectorPrefs.ExhaustSelectionPrompt.LocEntryKey))
            return null;

        var offers = new List<Dictionary<string, object?>>();
        var nodes = new List<Control?>();
        var labels = new List<string>();
        foreach (var holder in hand.ActiveHolders)
        {
            if (!GodotObject.IsInstanceValid(holder) || !holder.IsVisibleInTree() ||
                holder.CardNode is not { Model: { } card } node || !node.IsVisibleInTree())
                continue;
            offers.Add(new()
            {
                ["index"] = offers.Count,
                ["id"] = card.Id.Entry,
                ["name"] = card.Title,
                ["upgrade_level"] = card.CurrentUpgradeLevel,
                ["instance_id"] = SpireMindCurrent.HandInstance(card),
            });
            nodes.Add(holder);
            labels.Add(card.Title);
        }
        if (offers.Count == 0)
            return null;
        var state = new Dictionary<string, object>
        {
            ["type"] = "combat_choice",
            ["choice_version"] = 1,
            ["source"] = new { id = pending.Card.Id.Entry, instance_id = pending.Instance,
                upgrade_level = pending.Upgrade },
            ["choice_kind"] = pending.Kind,
            ["min_select"] = prefs.MinSelect,
            ["max_select"] = prefs.MaxSelect,
            ["selected_count"] = 0,
            ["can_cancel"] = prefs.Cancelable,
            ["cards"] = offers,
            ["current"] = new
            {
                hp = player.Creature.CurrentHp,
                block = player.Creature.Block,
                energy = pcs.Energy,
                stars = pcs.Stars,
                draw_count = pcs.DrawPile.Cards.Count,
                discard_count = pcs.DiscardPile.Cards.Count,
                exhaust_count = pcs.ExhaustPile.Cards.Count,
                hand = pcs.Hand.Cards.Select(SpireMindCurrent.HandInstance).ToArray(),
                enemies = combat.Enemies.Select(enemy => new
                {
                    combat_id = enemy.CombatId, hp = enemy.CurrentHp, block = enemy.Block,
                }).ToArray(),
            },
        };
        string signature = SpireMindCurrent.CombatChoiceKey(pending.StateId, state);
        if (!witnessOnly)
        {
            state["before"] = pending.Before;
            SimStateExtractor.ApplyEnvelope(state, run, player, nativeCurrent: true);
        }
        return new SimScreenDecision
        {
            AdviceFor = "combat_choice",
            Screen = hand,
            ScreenName = nameof(NPlayerHand),
            OptionCount = nodes.Count,
            OptionNodes = nodes,
            OptionLabels = labels,
            State = state,
            Signature = signature,
        };
    }

    [HarmonyPatch(typeof(NPlayerHand), "OnHolderPressed")]
    internal static class SpireMindCombatChoicePress
    {
        [HarmonyPrefix]
        private static void Prefix(NPlayerHand __instance)
        {
            if (IsSpireMindCombatChoiceActive(__instance))
                SimAdvisor.Instance.OnSpireMindObservedScreenChange();
        }
    }
}

[HarmonyPatch(typeof(PlayCardAction), "ExecuteAction")]
internal static class SpireMindCombatChoicePlay
{
    internal sealed record Witness(PlayCardAction Action, CardModel Card, long Connection,
        long StateId, long Instance, int Upgrade, string Kind, JsonObject Before);

    private static Witness? _last;

    internal static Witness? Current()
    {
        if (_last is not { } witness)
            return null;
        if (!CombatManager.Instance.IsInProgress || BridgeServer.Instance.ClientGeneration != witness.Connection ||
            witness.Action.State is GameActionState.Finished or GameActionState.Canceled)
        {
            _last = null;
            return null;
        }
        if (witness.Action.State != GameActionState.GatheringPlayerChoice ||
            witness.Card.Owner.PlayerCombatState?.PlayPile?.Cards is not { Count: 1 } resolving ||
            !ReferenceEquals(resolving[0], witness.Card))
            return null;
        return witness;
    }

    [HarmonyPrefix]
    private static void Prefix(PlayCardAction __instance)
    {
        _last = null;
        try
        {
            if (SimRuntime.Mode != SimMode.Advisor || !BridgeServer.Instance.IsClientConnected ||
                SimMp.PlayerCount != 1)
                return;
            string? kind = __instance.CardModelId.Entry switch
            {
                "ARMAMENTS" => "upgrade",
                "BURNING_PACT" or "TRUE_GRIT" => "exhaust",
                _ => null,
            };
            if (kind == null || __instance.NetCombatCard.ToCardModel() is not { } card ||
                RunManager.Instance.DebugOnlyGetState() is not { CurrentMapCoord: not null } run ||
                LocalContext.GetMe(run) is not { PlayerCombatState: { } pcs } player ||
                (__instance.TargetId is { } target && target != player.Creature.CombatId) ||
                !ReferenceEquals(card.Owner, player) || !pcs.Hand.Cards.Any(c => ReferenceEquals(c, card)) ||
                !SpireMindCurrent.IsSettled(pcs.PlayPile.Cards.Count) ||
                (card.Id.Entry == "ARMAMENTS" && card.IsUpgraded) ||
                (card.Id.Entry == "TRUE_GRIT" && !card.IsUpgraded) ||
                SimCombatHandler.BuildCombatState(player, nativeCurrent: true) is not { } state)
                return;
            state["map"] = SimStateExtractor.SerializeMapGraph(run);
            state["type"] = "advice_request";
            state["advice_for"] = "combat_action";
            var before = SpireMindCurrent.Combat(state);
            _last = new(__instance, card, BridgeServer.Instance.ClientGeneration,
                before["state_id"]!.GetValue<long>(), SpireMindCurrent.HandInstance(card),
                card.CurrentUpgradeLevel, kind, before);
        }
        catch (Exception ex)
        {
            Logger.Log($"[SpireMind] Combat choice witness unavailable: {ex.Message}");
        }
    }
}
