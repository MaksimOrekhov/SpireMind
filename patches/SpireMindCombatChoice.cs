using System;
using System.Collections.Generic;
using System.Linq;
using System.Reflection;
using System.Text.Json;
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
using MegaCrit.Sts2.Core.Nodes.Screens.CardSelection;
using MegaCrit.Sts2.Core.Runs;

namespace SpireMentor;

internal static partial class SimScreenAdvice
{
    private static readonly FieldInfo? CombatChoicePrefs =
        typeof(NPlayerHand).GetField("_prefs", BindingFlags.Instance | BindingFlags.NonPublic);
    private static readonly FieldInfo? CombatChoiceSelected =
        typeof(NPlayerHand).GetField("_selectedCards", BindingFlags.Instance | BindingFlags.NonPublic);
    private static readonly FieldInfo? CombatChoiceFilter =
        typeof(NPlayerHand).GetField("_currentSelectionFilter", BindingFlags.Instance | BindingFlags.NonPublic);

    internal static bool IsSpireMindCombatChoiceActive(NPlayerHand hand) =>
        hand is { CurrentMode: NPlayerHand.Mode.UpgradeSelect or NPlayerHand.Mode.SimpleSelect } &&
        GodotObject.IsInstanceValid(hand) && hand.IsVisibleInTree() &&
        (SpireMindCombatChoicePlay.Current() != null || IsMittensPrompt(hand));

    // The pinned game awaits CardSelectCmd.FromHand in AfterPlayerTurnStart.
    // A TO_EXHAUST prompt alone also matches several cards and powers.
    private static bool IsMittensPrompt(NPlayerHand hand)
    {
        if (hand.CurrentMode != NPlayerHand.Mode.SimpleSelect || !CombatManager.Instance.IsInProgress ||
            CombatChoicePrefs?.GetValue(hand) is not CardSelectorPrefs prefs ||
            CombatChoiceSelected?.GetValue(hand) is not System.Collections.IEnumerable selected ||
            selected.Cast<object>().Any() || SimCardSelectContext.ChoiceContext == null ||
            SimCardSelectContext.ChoicePlayer is not { PlayerCombatState: { } pcs } player ||
            !SpireMindCurrent.IsSettled(pcs.PlayPile.Cards.Count) || pcs.Hand.Cards.Count < 2)
            return false;
        var (method, prompt, source, cancelable) = SimCardSelectContext.Peek();
        return SpireMindCurrent.MittensPrompt(method, prompt, source, SimCardSelectContext.SourceKind,
            cancelable, prefs.Prompt.LocEntryKey, prefs.MinSelect, prefs.MaxSelect, prefs.Cancelable) &&
            player.Relics.Any(r => r.Id.Entry == source);
    }

    private static SimScreenDecision? DescribeObservedCombatChoice(bool witnessOnly)
    {
        if (NPlayerHand.Instance is not { } hand ||
            hand.CurrentMode is not (NPlayerHand.Mode.UpgradeSelect or NPlayerHand.Mode.SimpleSelect) ||
            !GodotObject.IsInstanceValid(hand) || !hand.IsVisibleInTree() ||
            CombatChoicePrefs?.GetValue(hand) is not CardSelectorPrefs prefs ||
            CombatChoiceSelected?.GetValue(hand) is not System.Collections.IEnumerable selected ||
            CombatChoiceFilter == null || prefs.Cancelable)
            return null;
        var pending = SpireMindCombatChoicePlay.Current();
        if (pending == null)
        {
            if (!IsMittensPrompt(hand)) return null;
        }
        else if (pending.Contract.Pile != "hand" ||
            prefs.MinSelect != pending.Contract.Minimum || prefs.MaxSelect != pending.Contract.Maximum(pending.Upgrade) ||
            (pending.Contract.Kind == "upgrade") != (hand.CurrentMode == NPlayerHand.Mode.UpgradeSelect) ||
            prefs.Prompt.LocEntryKey != pending.Contract.Prompt)
            return null;
        var picked = selected.Cast<CardModel>().ToArray();
        if (picked.Length >= prefs.MaxSelect || (picked.Length > 0 && selected is not IList<CardModel>))
            return null;
        var confirm = HandConfirmButton(hand);
        bool canConfirm = prefs.MaxSelect > 1 && confirm is { IsEnabled: true } && confirm.IsVisibleInTree();
        var filter = CombatChoiceFilter.GetValue(hand) as Func<CardModel, bool>;
        if (filter == null && pending?.Contract.Kind is "upgrade" or "retain")
            return null;
        var mounted = hand.ActiveHolders.Where(holder => GodotObject.IsInstanceValid(holder) &&
            holder.IsVisibleInTree() && holder.CardNode is { Model: { } card } node && node.IsVisibleInTree() &&
            !picked.Contains(card, ReferenceEqualityComparer.Instance) && (filter == null || filter(card)))
            .Select(holder => (holder.CardNode!.Model!, (Control?)holder));
        return BuildObservedCombatChoice(hand, pending, mounted, witnessOnly, picked, canConfirm ? confirm : null);
    }

    private static SimScreenDecision? DescribeObservedCombatPileChoice(NCardGridSelectionScreen screen, bool witnessOnly)
    {
        if (screen is not NCombatPileCardSelectScreen ||
            SpireMindCombatChoicePlay.Current() is not { } pending || pending.Contract.Pile == "hand" ||
            ObservedSelectionPrefs(screen) is not { } prefs || prefs.Prompt.LocEntryKey != pending.Contract.Prompt ||
            prefs.MinSelect != 1 || prefs.MaxSelect != 1 || prefs.Cancelable || SelectedCount(screen) != 0 ||
            DeckChoiceCards?.GetValue(screen) is not IEnumerable<CardModel> offered)
            return null;
        var holders = SelectableHolders(screen).Where(holder => holder.IsVisibleInTree()).ToArray();
        return BuildObservedCombatChoice(screen, pending, offered.Select(card =>
            (card, (Control?)holders.FirstOrDefault(holder => ReferenceEquals(holder.CardModel, card)))), witnessOnly);
    }

    private static SimScreenDecision? BuildObservedCombatChoice(CanvasItem screen, SpireMindCombatChoicePlay.Witness? pending,
        IEnumerable<(CardModel Card, Control? Holder)> options, bool witnessOnly, IReadOnlyList<CardModel>? picked = null,
        Control? confirm = null)
    {
        if (CombatManager.Instance.DebugOnlyGetState() is not { } combat ||
            RunManager.Instance.DebugOnlyGetState() is not { } run ||
            LocalContext.GetMe(run) is not { PlayerCombatState: { } pcs } player)
            return null;
        // Admitted sources have a deterministic prologue. A real perk hook
        // that changes a policy feature must be witnessed before we infer.
        if (pending != null && !JsonNode.DeepEquals(pending.Features,
            SpireMindCombatChoicePlay.FeatureFrame(player, combat, pending.Contract)))
            return null;
        var offers = new List<Dictionary<string, object?>>();
        var nodes = new List<Control?>();
        var labels = new List<string>();
        foreach (var (card, holder) in options)
        {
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
        JsonObject before;
        object source;
        if (pending == null)
        {
            if (screen is not NPlayerHand || SimMp.PlayerCount != 1 ||
                !ReferenceEquals(SimCardSelectContext.ChoicePlayer, player) ||
                run.CurrentMapCoord == null || offers.Count != pcs.Hand.Cards.Count ||
                !pcs.Hand.Cards.Select(SpireMindCurrent.HandInstance).ToHashSet().SetEquals(
                    offers.Select(o => (long)o["instance_id"]!)) ||
                SimCombatHandler.BuildCombatState(player, nativeCurrent: true, stamp: !witnessOnly) is not { } frame)
                return null;
            frame["type"] = "advice_request";
            frame["advice_for"] = "combat_action";
            frame["map"] = SimStateExtractor.SerializeMapGraph(run);
            before = SpireMindCurrent.Combat(frame);
            source = new { kind = "relic", id = "TOASTY_MITTENS", method = "FromHand", prompt = "TO_EXHAUST" };
        }
        else
        {
            before = pending.Before;
            source = new { id = pending.Card.Id.Entry, instance_id = pending.Instance,
                upgrade_level = pending.Upgrade, target_id = pending.Target };
        }
        var state = new Dictionary<string, object>
        {
            ["type"] = "combat_choice",
            ["choice_version"] = 2,
            ["source"] = source,
            ["choice_kind"] = pending?.Contract.Kind ?? "exhaust",
            ["min_select"] = pending?.Contract.Minimum ?? 1,
            ["max_select"] = pending == null ? 1 : pending.Contract.Maximum(pending.Upgrade),
            ["selected_count"] = picked?.Count ?? 0,
            ["selected"] = picked?.Select(SpireMindCurrent.HandInstance).ToArray() ?? Array.Empty<long>(),
            ["can_confirm"] = confirm != null,
            ["can_cancel"] = false,
            ["cards"] = offers,
            ["current"] = new
            {
                stable_features = true,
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
        string signature = SpireMindCurrent.CombatChoiceKey(pending?.StateId ?? 0, state,
            pending == null ? SpireMindCurrent.Key(before) : null);
        if (!witnessOnly)
        {
            state["before"] = before;
            SimStateExtractor.ApplyEnvelope(state, run, player, nativeCurrent: true);
        }
        return new SimScreenDecision
        {
            AdviceFor = "combat_choice",
            Screen = screen,
            ScreenName = screen.GetType().Name,
            OptionCount = nodes.Count,
            OptionNodes = nodes,
            OptionLabels = labels,
            SkipNode = confirm,
            State = state,
            Signature = signature,
        };
    }

    [HarmonyPatch(typeof(NCombatPileCardSelectScreen), "OnCardClicked")]
    internal static class SpireMindCombatPileChoicePress
    {
        [HarmonyPrefix]
        private static void Prefix()
        {
            if (SpireMindCombatChoicePlay.Current() is { Contract.Pile: not "hand" })
                SimAdvisor.Instance.OnSpireMindObservedScreenChange();
        }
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
    internal sealed record Contract(string Kind, string Pile, string Prompt, bool Target, int? Upgrade,
        int? Min, int? Max, [property: System.Text.Json.Serialization.JsonPropertyName("upgradedMax")] int? UpgradedMax)
    {
        internal int Minimum => Min ?? 1;
        internal int Maximum(int level) => (level > 0 ? UpgradedMax : null) ?? Max ?? 1;
    }

    private static readonly Dictionary<string, Contract> Contracts =
        JsonSerializer.Deserialize<Dictionary<string, Contract>>(SpireMindChoiceContracts.Json,
            new JsonSerializerOptions { PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower })!;

    internal sealed record Witness(PlayCardAction Action, CardModel Card, long Connection,
        long StateId, long Instance, int Upgrade, uint? Target, Contract Contract, JsonObject Before, JsonObject Features);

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

    internal static JsonObject FeatureFrame(MegaCrit.Sts2.Core.Entities.Players.Player player, CombatState combat, Contract contract,
        CardModel? excluding = null)
    {
        var pcs = player.PlayerCombatState!;
        object Features(IEnumerable<CardModel> pile) => pile.Where(c => !ReferenceEquals(c, excluding))
            .Select(card => new
            {
                id = SpireMindCurrent.HandInstance(card),
                card.CurrentUpgradeLevel,
                Enchantment = card.Enchantment?.Id.Entry,
                EnchantmentAmount = card.Enchantment?.Amount,
                Affliction = card.Affliction?.Id.Entry,
                AfflictionAmount = card.Affliction?.Amount,
            }).ToArray();
        var raw = new Dictionary<string, object>
        {
            ["player"] = new Dictionary<string, object> { ["powers"] = player.Creature.Powers.Select(SimStateExtractor.SerializePower).ToArray() },
            ["enemies"] = combat.Enemies.Select(enemy => new Dictionary<string, object?>
            {
                ["combat_id"] = enemy.CombatId,
                ["powers"] = enemy.Powers.Select(SimStateExtractor.SerializePower).ToArray(),
            }).ToArray(),
            ["pets"] = SimStateExtractor.SerializePets(player),
            ["run_state"] = new Dictionary<string, object>
            {
                ["relics"] = player.Relics.Select(relic => SimStateExtractor.SerializeRelic(relic, true)).ToArray(),
            },
        };
        var projected = SpireMindCurrent.Combat(raw);
        projected["hand_features"] = JsonSerializer.SerializeToNode(Features(pcs.Hand.Cards));
        if (contract.Pile == "discard_pile")
            projected["pile_features"] = JsonSerializer.SerializeToNode(Features(pcs.DiscardPile.Cards));
        return projected;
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
            if (!Contracts.TryGetValue(__instance.CardModelId.Entry, out var contract) ||
                __instance.NetCombatCard.ToCardModel() is not { } card ||
                RunManager.Instance.DebugOnlyGetState() is not { CurrentMapCoord: not null } run ||
                CombatManager.Instance.DebugOnlyGetState() is not { } combat ||
                LocalContext.GetMe(run) is not { PlayerCombatState: { } pcs } player ||
                !ReferenceEquals(card.Owner, player) || !pcs.Hand.Cards.Any(c => ReferenceEquals(c, card)) ||
                !SpireMindCurrent.IsSettled(pcs.PlayPile.Cards.Count) ||
                (contract.Upgrade is int level && card.CurrentUpgradeLevel != level) ||
                SimCombatHandler.BuildCombatState(player, nativeCurrent: true) is not { } state)
                return;
            uint? target = __instance.TargetId;
            if (contract.Target ? !combat.Enemies.Any(enemy => enemy.CombatId == target && enemy.IsAlive)
                : target != null && target != player.Creature.CombatId)
                return;
            state["map"] = SimStateExtractor.SerializeMapGraph(run);
            state["type"] = "advice_request";
            state["advice_for"] = "combat_action";
            var before = SpireMindCurrent.Combat(state);
            if (contract.Pile == "discard_pile")
            {
                var cards = before["discard_pile"]?["cards"]?.AsArray();
                if (cards == null || cards.Count != pcs.DiscardPile.Cards.Count)
                    return;
                for (int i = 0; i < cards.Count; i++)
                    cards[i]!["instance_id"] = SpireMindCurrent.HandInstance(pcs.DiscardPile.Cards[i]);
            }
            _last = new(__instance, card, BridgeServer.Instance.ClientGeneration,
                before["state_id"]!.GetValue<long>(), SpireMindCurrent.HandInstance(card),
                card.CurrentUpgradeLevel, contract.Target ? target : null, contract, before,
                FeatureFrame(player, combat, contract, card));
        }
        catch (Exception ex)
        {
            Logger.Log($"[SpireMind] Combat choice witness unavailable: {ex.Message}");
        }
    }
}
