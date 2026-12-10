using System;
using System.Collections.Generic;
using System.Linq;
using System.Reflection;
using System.Text.Json;
using Godot;
using HarmonyLib;
using MegaCrit.Sts2.Core.AutoSlay.Helpers;
using MegaCrit.Sts2.Core.CardSelection;
using MegaCrit.Sts2.Core.Context;
using MegaCrit.Sts2.Core.Entities.Merchant;
using MegaCrit.Sts2.Core.Entities.Players;
using MegaCrit.Sts2.Core.Models;
using MegaCrit.Sts2.Core.Nodes.CommonUi;
using MegaCrit.Sts2.Core.Nodes.Rooms;
using MegaCrit.Sts2.Core.Nodes.Screens.CardSelection;
using MegaCrit.Sts2.Core.Nodes.Screens.Shops;
using MegaCrit.Sts2.Core.Rooms;
using MegaCrit.Sts2.Core.Runs;

namespace SpireMentor;

internal static partial class SimScreenAdvice
{
    private static readonly FieldInfo? DeckChoiceCards = typeof(NCardGridSelectionScreen)
        .GetField("_cards", BindingFlags.Instance | BindingFlags.NonPublic | BindingFlags.DeclaredOnly);

    // Both describers only read manually opened screens. They deliberately
    // leave SimScreenDecision.Choose on its read-only default.
    private static SimScreenDecision? DescribeObservedShop(NMerchantRoom room, RunState run, bool witnessOnly)
    {
        if (!room.Inventory.IsOpen || room.Inventory.Inventory is not MerchantInventory inventory ||
            LocalContext.GetMe(run) is not Player player)
            return null;
        var back = UiHelper.FindAll<NBackButton>(room).FirstOrDefault(b => b.IsVisibleInTree() && b.IsEnabled);
        if (back == null)
            return null;

        var options = new List<Dictionary<string, object?>>();
        var nodes = new List<Control?> { back };
        var labels = new List<string> { "Leave shop" };
        bool canRemove = false;
        foreach (NMerchantSlot slot in room.Inventory.GetAllSlots())
        {
            MerchantEntry entry = slot.Entry;
            bool stocked = entry.IsStocked;
            string kind;
            object? item = null;
            bool sale = false;
            bool colorless = false;
            string label = "";
            switch (entry)
            {
                case MerchantCardEntry card:
                    kind = "buy_card";
                    sale = card.IsOnSale;
                    colorless = inventory.ColorlessCardEntries.Any(other => ReferenceEquals(other, card));
                    if (stocked && card.CreationResult?.Card is CardModel model)
                    {
                        item = model;
                        label = model.Title;
                    }
                    break;
                case MerchantRelicEntry relic:
                    kind = "buy_relic";
                    if (stocked && relic.Model is RelicModel relicModel)
                    {
                        item = relicModel;
                        label = relicModel.Title.GetFormattedText();
                    }
                    break;
                case MerchantPotionEntry potion:
                    kind = "buy_potion";
                    if (stocked && potion.Model is PotionModel potionModel)
                    {
                        item = potionModel;
                        label = potionModel.Title.GetFormattedText();
                    }
                    break;
                case MerchantCardRemovalEntry:
                    kind = "remove_card";
                    label = "Remove card";
                    break;
                default:
                    return null;
            }
            if (stocked && item == null && kind != "remove_card")
                return null;
            bool enabled = stocked && entry.EnoughGold &&
                (entry is not MerchantPotionEntry p || SimPotionRules.CanProcure(player, p.Model));
            if (enabled && !slot.IsVisibleInTree())
                return null;
            canRemove |= kind == "remove_card" && enabled;
            var row = new Dictionary<string, object?>
            {
                ["index"] = nodes.Count,
                ["kind"] = kind,
                ["stocked"] = stocked,
                ["enabled"] = enabled,
                ["price"] = stocked ? entry.Cost : null,
                ["on_sale"] = sale,
                ["is_colorless"] = colorless,
                ["id"] = (item as AbstractModel)?.Id.Entry,
                ["name"] = label,
                ["instance_id"] = SpireMindCurrent.HandInstance(entry),
                ["offer_version"] = item == null ? null : SpireMindCurrent.HandInstance(item),
            };
            if (item is CardModel offered)
                AddShopCardFields(row, offered);
            labels.Add(label);
            nodes.Add(slot);
            options.Add(row);
        }

        var removals = new List<Dictionary<string, object?>>();
        if (canRemove)
        {
            for (int i = 0; i < player.Deck.Cards.Count; i++)
            {
                CardModel card = player.Deck.Cards[i];
                if (card.IsRemovable)
                    removals.Add(ShopDeckCard(card, removals.Count, i));
            }
        }
        return ObservedMerchantScreen("shop", room, run, player, witnessOnly,
            options, removals, nodes, labels, canCancel: false, removalPrice: null);
    }

    private static SimScreenDecision? DescribeObservedShopRemoval(NCardGridSelectionScreen screen, bool witnessOnly)
    {
        RunState? run = RunManager.Instance.DebugOnlyGetState();
        if (run == null || !IsCurrentRoom(run, RoomType.Shop) ||
            LocalContext.GetMe(run) is not Player player || screen is not NDeckCardSelectScreen)
            return null;
        if (ObservedSelectionPrefs(screen) is not { } prefs ||
            prefs.Prompt.LocEntryKey != CardSelectorPrefs.RemoveSelectionPrompt.LocEntryKey ||
            prefs.MinSelect != 1 || prefs.MaxSelect != 1 || SelectedCount(screen) != 0)
            return null;
        NMerchantRoom? room = SimRoomNodes.MerchantRoom();
        if (room?.Inventory.Inventory?.CardRemovalEntry is not { IsStocked: true } service ||
            !service.EnoughGold)
            return null;

        var choices = ObservedDeckChoices(screen, player, card => card.IsRemovable);
        if (choices is not { } valid)
            return null;
        return ObservedMerchantScreen("shop_removal", screen, run, player, witnessOnly,
            new(), valid.Rows, valid.Nodes, valid.Labels, prefs.Cancelable, service.Cost);
    }

    private static (List<Dictionary<string, object?>> Rows, List<Control?> Nodes, List<string> Labels)?
        ObservedDeckChoices(NCardGridSelectionScreen screen, Player player, Func<CardModel, bool> eligible)
    {
        // The grid virtualizes its scroll rows. The screen-owned source is
        // the complete choice. Holders only tell the HUD where it may draw.
        if (DeckChoiceCards?.GetValue(screen) is not IEnumerable<CardModel> offered)
            return null;
        var deck = new Dictionary<CardModel, int>(ReferenceEqualityComparer.Instance);
        for (int i = 0; i < player.Deck.Cards.Count; i++)
            if (!deck.TryAdd(player.Deck.Cards[i], i))
                return null;
        var mounted = new Dictionary<CardModel, Control>(ReferenceEqualityComparer.Instance);
        foreach (var holder in SelectableHolders(screen))
            if (holder.CardModel is { } card && holder.IsVisibleInTree() && !mounted.TryAdd(card, holder))
                return null;
        var rows = new List<Dictionary<string, object?>>();
        var nodes = new List<Control?>();
        var labels = new List<string>();
        var identities = new HashSet<CardModel>(ReferenceEqualityComparer.Instance);
        foreach (var picked in offered)
        {
            if (picked == null || !deck.TryGetValue(picked, out int index) ||
                !eligible(picked) || !identities.Add(picked))
                return null;
            rows.Add(ShopDeckCard(picked, rows.Count, index));
            nodes.Add(mounted.GetValueOrDefault(picked));
            labels.Add(picked.Title);
        }
        return rows.Count == 0 ? null : (rows, nodes, labels);
    }

    // The read-only HUD never installs the upstream global selector patches.
    // The active screen owns the actual prompt and cancellability.
    internal static CardSelectorPrefs? ObservedSelectionPrefs(NCardGridSelectionScreen screen) =>
        screen.GetType().GetField("_prefs", BindingFlags.Instance | BindingFlags.NonPublic)
            ?.GetValue(screen) as CardSelectorPrefs?;

    private static void AddShopCardFields(Dictionary<string, object?> row, CardModel card)
    {
        row["id"] = card.Id.Entry;
        row["name"] = card.Title;
        row["upgrade_level"] = card.CurrentUpgradeLevel;
        row["enchantment"] = card.Enchantment?.Id.Entry;
        row["enchantment_amount"] = card.Enchantment?.Amount;
    }

    private static Dictionary<string, object?> ShopDeckCard(CardModel card, int index, int deckIndex)
    {
        var row = new Dictionary<string, object?>
        {
            ["index"] = index,
            ["deck_index"] = deckIndex,
            ["instance_id"] = SpireMindCurrent.HandInstance(card),
        };
        AddShopCardFields(row, card);
        return row;
    }

    private static SimScreenDecision ObservedMerchantScreen(string context, GodotObject screen,
        RunState run, Player player, bool witnessOnly, List<Dictionary<string, object?>> options,
        List<Dictionary<string, object?>> removals, List<Control?> nodes, List<string> labels,
        bool canCancel, int? removalPrice)
    {
        var state = new Dictionary<string, object>
        {
            ["type"] = context == "shop" ? "shop" : "card_select",
            ["shop_slots"] = options,
            ["removal_cards"] = removals,
            ["shop_gold"] = player.Gold,
            ["can_cancel_removal"] = canCancel,
            ["shop_witness"] = new
            {
                Floor = run.TotalFloor,
                Hp = player.Creature.CurrentHp,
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
        if (removalPrice is int price)
            state["removal_price"] = price;
        // The lease key contains the actually observed options. Polling does
        // not rebuild the act graph or serialize the complete run.
        string signature = SpireMindCurrent.ShopKey(context, state);
        state.Remove("shop_witness");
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

internal sealed partial class SimAdvisor
{
    internal void OnSpireMindObservedScreenChange()
    {
        if (SimRuntime.Mode == SimMode.Advisor && BridgeServer.Instance.IsClientConnected)
            ScheduleAdvice();
    }
}

// These callbacks are observations of the game's own manual input path.
// Refreshes are debounced and all screen reads still require an open surface.
[HarmonyPatch]
internal static class SpireMindMerchantChanges
{
    private static IEnumerable<System.Reflection.MethodBase> TargetMethods()
    {
        yield return AccessTools.Method(typeof(NMerchantInventory), "OnPurchaseCompleted");
        yield return AccessTools.Method(typeof(NMerchantInventory), "OnCardRemovalUsed");
        yield return AccessTools.Method(typeof(NMerchantInventory), "Close");
        yield return AccessTools.Method(typeof(NDeckCardSelectScreen), "OnCardClicked");
    }

    [HarmonyPostfix]
    private static void Postfix(object __instance)
    {
        try
        {
            if (__instance is NDeckCardSelectScreen grid &&
                SimScreenAdvice.ObservedSelectionPrefs(grid)?.Prompt.LocEntryKey !=
                    CardSelectorPrefs.RemoveSelectionPrompt.LocEntryKey)
                return;
            if (RunManager.Instance.DebugOnlyGetState()?.CurrentRoom?.RoomType == RoomType.Shop)
                SimAdvisor.Instance.OnSpireMindObservedScreenChange();
        }
        catch (Exception ex)
        {
            Logger.Log($"[SpireMind] Merchant observation invalidation failed: {ex.Message}");
        }
    }
}
