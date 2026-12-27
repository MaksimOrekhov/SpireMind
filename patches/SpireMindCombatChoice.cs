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
        (SpireMindCombatChoicePlay.Current() != null || IsTurnStartPrompt(hand));

    // The pinned game awaits CardSelectCmd.FromHand in AfterPlayerTurnStart.
    // A TO_EXHAUST prompt alone also matches several cards and powers.
    private static bool IsTurnStartPrompt(NPlayerHand hand)
    {
        if (hand.CurrentMode != NPlayerHand.Mode.SimpleSelect || !CombatManager.Instance.IsInProgress ||
            CombatChoicePrefs?.GetValue(hand) is not CardSelectorPrefs prefs ||
            CombatChoiceSelected?.GetValue(hand) is not System.Collections.IEnumerable selected ||
            SimCardSelectContext.ChoiceContext == null ||
            SimCardSelectContext.ChoicePlayer is not { PlayerCombatState: { } pcs } player ||
            !SpireMindCurrent.IsSettled(pcs.PlayPile.Cards.Count) || pcs.Hand.Cards.Count < 2)
            return false;
        var (method, prompt, source, cancelable) = SimCardSelectContext.Peek();
        if (method != "FromHand" || prompt != prefs.Prompt.LocEntryKey || cancelable != false || prefs.Cancelable)
            return false;
        if (SimCardSelectContext.SourceKind == "power" &&
            source is "TYRANNY" or "TYRANNY_POWER" or "TOOLS_OF_THE_TRADE" or "TOOLS_OF_THE_TRADE_POWER")
            return prompt == (source.StartsWith("TYRANNY", StringComparison.Ordinal) ? "TO_EXHAUST" : "TO_DISCARD") &&
                prefs.MinSelect > 0 && prefs.MaxSelect == prefs.MinSelect && pcs.Hand.Cards.Count > prefs.MaxSelect &&
                player.Creature.Powers.Any(p => p.Id.Entry == source && p.Amount == prefs.MinSelect);
        if (source == "GAMBLING_CHIP" && SimCardSelectContext.SourceKind == "relic")
            return prompt == "GAMBLING_CHIP.selectionScreenPrompt" && prefs.MinSelect == 0 &&
                prefs.MaxSelect >= pcs.Hand.Cards.Count && player.Relics.Any(r => r.Id.Entry == source);
        return !selected.Cast<object>().Any() && SpireMindCurrent.MittensPrompt(method, prompt, source, SimCardSelectContext.SourceKind,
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
        if (ResolvedSingle(hand)) return null;
        var pending = SpireMindCombatChoicePlay.Current();
        if (pending == null)
        {
            if (!IsTurnStartPrompt(hand)) return null;
        }
        else if (pending.Contract.Pile != "hand" ||
            !pending.Contract.Matches(prefs, pending.Upgrade, pending.HandSize) ||
            (pending.Contract.Kind == "upgrade") != (hand.CurrentMode == NPlayerHand.Mode.UpgradeSelect) ||
            prefs.Prompt.LocEntryKey != pending.Contract.Prompt)
            return null;
        var picked = selected.Cast<CardModel>().ToArray();
        if (picked.Length > prefs.MaxSelect || (picked.Length > 0 && selected is not IList<CardModel>))
            return null;
        var confirm = HandConfirmButton(hand);
        bool canConfirm = (prefs.MinSelect == 0 || prefs.MaxSelect > 1) && confirm is { IsEnabled: true } && confirm.IsVisibleInTree();
        var filter = CombatChoiceFilter.GetValue(hand) as Func<CardModel, bool>;
        if (filter == null && pending?.Contract.Kind is "upgrade" or "retain")
            return null;
        var mounted = hand.ActiveHolders.Where(holder => GodotObject.IsInstanceValid(holder) &&
            holder.IsVisibleInTree() && holder.CardNode is { Model: { } card } node && node.IsVisibleInTree() &&
            !picked.Contains(card, ReferenceEqualityComparer.Instance) && (filter == null || filter(card)))
            .Select(holder => (holder.CardNode!.Model!, (Control?)holder));
        return BuildObservedCombatChoice(hand, pending, mounted, witnessOnly, picked, canConfirm ? confirm : null);
    }

    private static readonly FieldInfo? ChoicePile = typeof(NCombatPileCardSelectScreen)
        .GetField("_pile", BindingFlags.Instance | BindingFlags.NonPublic);
    private static readonly FieldInfo? ChoicePileFilter = typeof(NCombatPileCardSelectScreen)
        .GetField("_filter", BindingFlags.Instance | BindingFlags.NonPublic);

    private static SimScreenDecision? DescribeObservedCombatPileChoice(NCardGridSelectionScreen screen, bool witnessOnly)
    {
        if (screen is not NCombatPileCardSelectScreen ||
            SpireMindCombatChoicePlay.Current() is not { } pending || pending.Contract.Pile == "hand" ||
            ObservedSelectionPrefs(screen) is not { } prefs || prefs.Prompt.LocEntryKey != pending.Contract.Prompt ||
            !pending.Contract.Matches(prefs, pending.Upgrade, pending.HandSize) || prefs.Cancelable ||
            SelectedCards(screen) is not { } selected || selected.Count > prefs.MaxSelect ||
            ChoicePile?.GetValue(screen) is not { } pile ||
            ChoicePileFilter?.GetValue(screen) is not Func<CardModel, bool> filter ||
            (pending.Card?.Owner ?? (pending.Action as UsePotionAction)?.Player)?.PlayerCombatState is not { } pcs)
            return null;
        // NCombatPileCardSelectScreen.Create sets the base _cards to Array.Empty.
        // Match the live pile and its own predicate, including virtualized rows.
        // For draw selections read only the mounted offers, never pile order.
        var holders = SelectableHolders(screen).Where(holder => holder.IsVisibleInTree()).ToArray();
        CardModel[] offered;
        if (pending.Contract.Pile == "discard_pile" && ReferenceEquals(pile, pcs.DiscardPile))
            offered = pcs.DiscardPile.Cards.Where(filter).ToArray();
        else if (pending.Contract.Pile == "draw_pile" && ReferenceEquals(pile, pcs.DrawPile))
            offered = holders.Select(h => h.CardModel!).Concat(selected).ToArray();
        else return null;
        var unique = new HashSet<CardModel>(offered, ReferenceEqualityComparer.Instance);
        if (unique.Count != offered.Length || !selected.All(unique.Contains) ||
            holders.Any(h => h.CardModel == null || !unique.Contains(h.CardModel)) ||
            holders.Select(h => h.CardModel).Distinct(ReferenceEqualityComparer.Instance).Count() != holders.Length)
            return null;
        // The game tracks a set. A single pick has unambiguous order; for
        // longer selections use the click witness, never HashSet iteration.
        var picked = pending.OrderedSelection(selected);
        if (picked == null) return null;
        return BuildObservedCombatChoice(screen, pending, offered.Where(c => !selected.Contains(c)).Select(card =>
            (card, (Control?)holders.FirstOrDefault(holder => ReferenceEquals(holder.CardModel, card)))), witnessOnly,
            picked, PendingConfirm(screen));
    }

    private static SimScreenDecision? DescribeGenerated(NChooseACardSelectionScreen screen, bool witnessOnly)
    {
        if (SpireMindCombatChoicePlay.Current() is not { Contract.Pile: "generated" } pending ||
            SkipButton(screen) is not { IsEnabled: true } skip ||
            SimCardSelectContext.Peek() is not ("FromChooseACardScreen", _, var source, true) ||
            source != pending.Id || SimCardSelectContext.SourceKind != (pending.Contract.Potion ? "potion" : "card"))
            return null;
        var holders = CardRowHolders(screen, typeof(NChooseACardSelectionScreen), fallbackScreen: screen);
        if (holders.Count != 3 || holders.Any(h => !h.IsVisibleInTree() || h.CardModel is not
                { CurrentUpgradeLevel: 0 or 1, Enchantment: null, Affliction: null })) return null;
        return BuildObservedCombatChoice(screen, pending, holders.Select(h => (h.CardModel!, (Control?)h)),
            witnessOnly, confirm: skip);
    }

    [HarmonyPatch]
    internal static class GeneratedSelectionPress
    {
        private static IEnumerable<MethodBase> TargetMethods()
        {
            yield return AccessTools.Method(typeof(NSimpleCardSelectScreen), "OnCardClicked");
            yield return AccessTools.Method(typeof(NDeckEnchantSelectScreen), "OnCardClicked");
            yield return AccessTools.Method(typeof(NPlayerHand), "OnSelectModeConfirmButtonPressed");
            yield return AccessTools.Method(typeof(NChooseACardSelectionScreen), "SelectHolder");
            yield return AccessTools.Method(typeof(NChooseACardSelectionScreen), "OnSkipButtonReleased");
        }

        [HarmonyPrefix]
        private static void Prefix() => SimAdvisor.Instance.OnSpireMindObservedScreenChange();
    }

    // A one-card prompt auto-commits. A mounted hand between click and
    // resolution is neither another decision nor a diagnostic failure.
    private static bool ResolvedSingle(NPlayerHand hand) =>
        hand.CurrentMode == NPlayerHand.Mode.SimpleSelect &&
        CombatChoicePrefs?.GetValue(hand) is CardSelectorPrefs prefs &&
        CombatChoiceSelected?.GetValue(hand) is System.Collections.IEnumerable cards &&
        prefs.Prompt.LocEntryKey == "TO_DISCARD" && !prefs.RequireManualConfirmation &&
        SpireMindCurrent.ResolvedSingle(prefs.MinSelect, prefs.MaxSelect, cards.Cast<object>().Any());

    private static SimScreenDecision? UnsupportedHandChoice() =>
        NPlayerHand.Instance is { CurrentMode: NPlayerHand.Mode.UpgradeSelect or NPlayerHand.Mode.SimpleSelect } hand &&
        GodotObject.IsInstanceValid(hand) && hand.IsVisibleInTree() && !ResolvedSingle(hand) ? UnsupportedChoice(hand) : null;

    // Diagnostic-only frames deliberately lack a pre-action board.
    private static SimScreenDecision? UnsupportedChoice(CanvasItem screen)
    {
        if (!CombatManager.Instance.IsInProgress || SimMp.PlayerCount != 1 ||
            RunManager.Instance.DebugOnlyGetState() is not { } run || LocalContext.GetMe(run) is not { } me)
            return null;
        var pending = SpireMindCombatChoicePlay.Current();
        var (_, _, source, _) = SimCardSelectContext.Peek();
        CardSelectorPrefs? prefs = screen switch
        {
            NPlayerHand hand => CombatChoicePrefs?.GetValue(hand) as CardSelectorPrefs?,
            NCardGridSelectionScreen grid => ObservedSelectionPrefs(grid),
            _ => null,
        };
        IEnumerable<CardModel?> available = screen switch
        {
            NPlayerHand hand => hand.ActiveHolders.Select(h => h.CardNode?.Model),
            NCardGridSelectionScreen grid => SelectableHolders(grid).Select(h => h.CardModel),
            NChooseACardSelectionScreen choose => CardRowHolders(choose, typeof(NChooseACardSelectionScreen),
                fallbackScreen: choose).Select(h => h.CardModel),
            _ => Array.Empty<CardModel>(),
        };
        var options = available.OfType<CardModel>().Take(128).Select((c,i) =>
            new { index=i, id=c.Id.Entry, instance_id=SpireMindCurrent.HandInstance(c), upgrade_level=c.CurrentUpgradeLevel }).ToArray();
        var state = new Dictionary<string, object>
        {
            ["type"]="combat_choice", ["choice_version"]=2, ["cards"]=options,
            ["choice_screen"]=screen.GetType().Name,
            ["source"]=new { id=pending?.Id ?? source, kind=pending == null ? SimCardSelectContext.SourceKind :
                pending.Contract.Potion ? "potion" : "card" },
            ["min_select"]=prefs?.MinSelect ?? (screen is NChooseACardSelectionScreen ? 1 : -1),
            ["max_select"]=prefs?.MaxSelect ?? (screen is NChooseACardSelectionScreen ? 1 : -1),
            ["can_cancel"]=prefs?.Cancelable!, ["current"]=new { hero=me.Character.Id.Entry },
            ["choice_failure"]=pending == null ? "missing_source_witness" : "screen_or_feature_mismatch",
        };
        var signature = SpireMindCurrent.CombatChoiceKey(pending?.StateId ?? 0, state);
        SimStateExtractor.ApplyEnvelope(state, run, me, nativeCurrent: true);
        return new SimScreenDecision { AdviceFor="combat_choice", Screen=screen, ScreenName=screen.GetType().Name,
            OptionCount=options.Length, State=state, Signature=signature };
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
        if (offers.Count == 0 && confirm == null)
            return null;
        JsonObject before;
        object source;
        string? turnKind = null;
        int turnMin = 1, turnMax = 1;
        if (pending == null)
        {
            if (screen is not NPlayerHand turnHand || !IsTurnStartPrompt(turnHand) ||
                CombatChoicePrefs?.GetValue(turnHand) is not CardSelectorPrefs turnPrefs || SimMp.PlayerCount != 1 ||
                !ReferenceEquals(SimCardSelectContext.ChoicePlayer, player) ||
                run.CurrentMapCoord == null || offers.Count + (picked?.Count ?? 0) != pcs.Hand.Cards.Count ||
                !pcs.Hand.Cards.Select(SpireMindCurrent.HandInstance).ToHashSet().SetEquals(
                    offers.Select(o => (long)o["instance_id"]!).Concat((picked ?? Array.Empty<CardModel>()).Select(SpireMindCurrent.HandInstance))) ||
                SimCombatHandler.BuildCombatState(player, nativeCurrent: true, stamp: !witnessOnly) is not { } frame)
                return null;
            frame["type"] = "advice_request";
            frame["advice_for"] = "combat_action";
            frame["map"] = SimStateExtractor.SerializeMapGraph(run);
            before = SpireMindCurrent.Combat(frame);
            var (method, prompt, id, _) = SimCardSelectContext.Peek();
            source = new { kind = SimCardSelectContext.SourceKind, id, method, prompt };
            turnKind = id == "GAMBLING_CHIP" ? "cycle" : prompt == "TO_DISCARD" ? "discard" : "exhaust";
            turnMin = turnPrefs.MinSelect;
            turnMax = Math.Min(turnPrefs.MaxSelect, pcs.Hand.Cards.Count);
        }
        else
        {
            before = pending.Before;
            source = pending.Contract.Potion ? new { kind="potion", id=pending.Id, slot=pending.Slot }
                : new { id = pending.Id, instance_id = pending.Instance,
                upgrade_level = pending.Upgrade, target_id = pending.Target };
        }
        int count = offers.Count + (picked?.Count ?? 0);
        int maximum = pending == null ? turnMax : pending.Contract.Limit(pending.Upgrade, pending.HandSize, count);
        var state = new Dictionary<string, object>
        {
            ["choice_screen"] = screen.GetType().Name,
            ["type"] = "combat_choice",
            ["choice_version"] = 2,
            ["source"] = source,
            ["choice_kind"] = pending?.Contract.Kind ?? turnKind!,
            ["min_select"] = Math.Min(maximum, pending == null ? turnMin : pending.Contract.Minimum(pending.Upgrade)),
            ["max_select"] = maximum,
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
        bool Potion, bool All, bool Space, bool Draw, int? Min, int? Max, [property: System.Text.Json.Serialization.JsonPropertyName("upgradedMax")] int? UpgradedMax)
    {
        internal int Minimum(int level) => Draw && level > 0 ? 2 : Min ?? 1;
        internal int Limit(int level, int hand, int count) =>
            Math.Min(count, Math.Min(Space ? Math.Max(0, 10 - hand) : count,
                All ? count : (level > 0 ? UpgradedMax : null) ?? Max ?? 1));
        internal bool Matches(CardSelectorPrefs prefs, int level, int hand) =>
            prefs.MaxSelect > 0 && prefs.MinSelect == Math.Min(Minimum(level), prefs.MaxSelect) &&
            (All ? prefs.MaxSelect >= hand : prefs.MaxSelect == Limit(level, hand, int.MaxValue));
    }

    private static readonly Dictionary<string, Contract> Contracts =
        JsonSerializer.Deserialize<Dictionary<string, Contract>>(SpireMindChoiceContracts.Json,
            new JsonSerializerOptions { PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower })!;

    internal sealed record Witness(GameAction Action, CardModel? Card, string Id, uint? Slot, int HandSize, long Connection,
        long StateId, long Instance, int Upgrade, uint? Target, Contract Contract, JsonObject Before, JsonObject Features)
    {
        private readonly List<CardModel> _order = new();
        internal IReadOnlyList<CardModel>? OrderedSelection(HashSet<CardModel> cards)
        {
            _order.RemoveAll(c => !cards.Contains(c));
            var added = cards.Except(_order).ToList();
            if (added.Count > 1) return null;
            _order.AddRange(added);
            return _order.ToArray();
        }
    }

    private static Witness? _last;
    private static (PotionModel Model, long Connection, JsonObject Frame)? _queued;

    // EnqueueManualUse sets IsQueued BEFORE ExecuteAction, so can_use
    // at ExecuteAction alone cannot witness the previous legal decision.
    internal static void BeforeQueue(PotionModel potion)
    {
        _queued = null;
        try
        {
            if (SimRuntime.Mode != SimMode.Advisor || !BridgeServer.Instance.IsClientConnected ||
                SimMp.PlayerCount != 1 || potion.IsQueued ||
                !Contracts.TryGetValue(potion.Id.Entry, out var contract) || !contract.Potion ||
                RunManager.Instance.DebugOnlyGetState() is not { CurrentMapCoord: not null } run ||
                LocalContext.GetMe(run) is not { PlayerCombatState: { } pcs } me ||
                !ReferenceEquals(me, potion.Owner) || pcs.PlayPile.Cards.Count != 0 ||
                SimCombatHandler.BuildCombatState(me, nativeCurrent: true) is not { } state)
                return;
            state["map"] = SimStateExtractor.SerializeMapGraph(run);
            state["type"] = "advice_request";
            state["advice_for"] = "combat_action";
            _queued = (potion, BridgeServer.Instance.ClientGeneration, SpireMindCurrent.Combat(state));
        }
        catch (Exception ex) { Logger.Log($"[SpireMind] Potion witness unavailable: {ex.Message}"); }
    }

    private static bool SameQueuedPosition(JsonObject before, JsonObject queued, int slot)
    {
        // Compare private projections excluding only the queuing transition.
        var left = before.DeepClone().AsObject();
        var right = queued.DeepClone().AsObject();
        foreach (var frame in new[] { left, right })
        {
            frame.Remove("available_actions");
            frame["potions"]![slot]!.AsObject().Remove("can_use");
            frame["run_state"]!["potions"]![slot]!.AsObject().Remove("can_use");
        }
        return before["potions"]![slot]!["can_use"]!.GetValue<bool>() &&
            SpireMindCurrent.Key(left) == SpireMindCurrent.Key(right);
    }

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
        if (witness.Action.State != GameActionState.GatheringPlayerChoice) return null;
        if (witness.Action is UsePotionAction use)
            return use.Player.PlayerCombatState?.PlayPile.Cards.Count == 0 &&
                use.Player.GetPotionAtSlotIndex(checked((int)use.PotionIndex)) == null ? witness : null;
        if (witness.Card == null ||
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
        // Prepared moves existing instances from the unordered bag to hand.
        // Compare the union by handle. Rust verifies the exact partition.
        projected["hand_features"] = JsonSerializer.SerializeToNode(Features(contract.Draw
            ? pcs.Hand.Cards.Concat(pcs.DrawPile.Cards).OrderBy(c => SpireMindCurrent.HandInstance(c))
            : pcs.Hand.Cards));
        if (contract.Pile == "discard_pile")
            projected["pile_features"] = JsonSerializer.SerializeToNode(Features(pcs.DiscardPile.Cards));
        if (contract.Pile == "draw_pile")
            projected["pile_features"] = JsonSerializer.SerializeToNode(Features(pcs.DrawPile.Cards
                .OrderBy(c => SpireMindCurrent.HandInstance(c))));
        return projected;
    }

    [HarmonyPrefix]
    private static void Prefix(PlayCardAction __instance) => Observe(__instance, null);

    internal static void Observe(PlayCardAction? play, UsePotionAction? use)
    {
        _last = null;
        try
        {
            if (SimRuntime.Mode != SimMode.Advisor || !BridgeServer.Instance.IsClientConnected ||
                SimMp.PlayerCount != 1)
                return;
            var id = play?.CardModelId.Entry ?? use?.Player.GetPotionAtSlotIndex(checked((int)use.PotionIndex))?.Id.Entry;
            if (id == null || !Contracts.TryGetValue(id, out var contract) || contract.Potion != (use != null)) return;
            var card = play?.NetCombatCard.ToCardModel();
            if (play != null && card == null) return;
            if (
                RunManager.Instance.DebugOnlyGetState() is not { CurrentMapCoord: not null } run ||
                CombatManager.Instance.DebugOnlyGetState() is not { } combat ||
                LocalContext.GetMe(run) is not { PlayerCombatState: { } pcs } player ||
                (card != null && (!ReferenceEquals(card.Owner, player) || !pcs.Hand.Cards.Any(c => ReferenceEquals(c, card)))) ||
                (use != null && !ReferenceEquals(use.Player, player)) ||
                !SpireMindCurrent.IsSettled(pcs.PlayPile.Cards.Count) ||
                (contract.Upgrade is int level && card?.CurrentUpgradeLevel != level) ||
                SimCombatHandler.BuildCombatState(player, nativeCurrent: true) is not { } state)
                return;
            uint? target = play?.TargetId ?? use?.TargetId;
            if (contract.Target ? !combat.Enemies.Any(enemy => enemy.CombatId == target && enemy.IsAlive)
                : target != null && target != player.Creature.CombatId)
                return;
            state["map"] = SimStateExtractor.SerializeMapGraph(run);
            state["type"] = "advice_request";
            state["advice_for"] = "combat_action";
            JsonObject? legalPotion = null;
            if (use != null)
            {
                var captured = _queued;
                _queued = null;
                int slot = checked((int)use.PotionIndex);
                if (captured is not { } pre || pre.Connection != BridgeServer.Instance.ClientGeneration ||
                    !ReferenceEquals(pre.Model, player.GetPotionAtSlotIndex(slot)) ||
                    !SameQueuedPosition(pre.Frame, SpireMindCurrent.Combat(state), slot)) return;
                legalPotion = pre.Frame;
            }
            if (contract.Pile == "draw_pile" || contract.Draw)
            {
                // Allocate handles independently of the face-down sequence.
                // Project() canonicalizes the bag again before transmission.
                var unordered = pcs.DrawPile.Cards.OrderBy(c => System.Runtime.CompilerServices.RuntimeHelpers.GetHashCode(c)).ToArray();
                if (unordered.Select(c => System.Runtime.CompilerServices.RuntimeHelpers.GetHashCode(c)).Distinct().Count() != unordered.Length)
                    return;
                var rows = unordered.Select(c => {
                    var row = SimStateExtractor.SerializeCard(c);
                    row["instance_id"] = SpireMindCurrent.HandInstance(c);
                    return row;
                }).ToArray();
                state["draw_pile"] = new { count = rows.Length, cards = rows };
            }
            var before = SpireMindCurrent.Combat(state);
            if (legalPotion != null)
            {
                if (contract.Pile == "draw_pile") legalPotion["draw_pile"] = before["draw_pile"]!.DeepClone();
                before = legalPotion;
            }
            if (contract.Pile == "discard_pile")
            {
                var cards = before["discard_pile"]?["cards"]?.AsArray();
                if (cards == null || cards.Count != pcs.DiscardPile.Cards.Count)
                    return;
                for (int i = 0; i < cards.Count; i++)
                    cards[i]!["instance_id"] = SpireMindCurrent.HandInstance(pcs.DiscardPile.Cards[i]);
            }
            _last = new((GameAction?)play ?? use!, card, id, use?.PotionIndex,
                pcs.Hand.Cards.Count - (card == null ? 0 : 1), BridgeServer.Instance.ClientGeneration,
                before["state_id"]!.GetValue<long>(), card == null ? 0 : SpireMindCurrent.HandInstance(card),
                card?.CurrentUpgradeLevel ?? 0, contract.Target ? target : null, contract, before,
                FeatureFrame(player, combat, contract, card));
        }
        catch (Exception ex)
        {
            Logger.Log($"[SpireMind] Combat choice witness unavailable: {ex.Message}");
        }
    }
}

[HarmonyPatch(typeof(PotionModel), "EnqueueManualUse")]
internal static class SpireMindPotionQueue
{
    [HarmonyPrefix]
    private static void Prefix(PotionModel __instance) => SpireMindCombatChoicePlay.BeforeQueue(__instance);
}

[HarmonyPatch(typeof(UsePotionAction), "ExecuteAction")]
internal static class SpireMindPotionChoice
{
    [HarmonyPrefix]
    private static void Prefix(UsePotionAction __instance) => SpireMindCombatChoicePlay.Observe(null, __instance);
}
