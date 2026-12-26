using System;
using System.Collections.Generic;
using System.Linq;
using Godot;
using MegaCrit.Sts2.Core.CardSelection;
using MegaCrit.Sts2.Core.AutoSlay.Helpers;
using MegaCrit.Sts2.Core.Context;
using MegaCrit.Sts2.Core.Entities.Players;
using MegaCrit.Sts2.Core.Nodes.Cards;
using MegaCrit.Sts2.Core.Nodes.Events;
using MegaCrit.Sts2.Core.Nodes.Relics;
using MegaCrit.Sts2.Core.Nodes.Rewards;
using MegaCrit.Sts2.Core.Nodes.Rooms;
using MegaCrit.Sts2.Core.Nodes.Screens;
using MegaCrit.Sts2.Core.Nodes.Screens.CardSelection;
using MegaCrit.Sts2.Core.Nodes.Screens.TreasureRoomRelic;
using MegaCrit.Sts2.Core.Rewards;
using MegaCrit.Sts2.Core.Rooms;
using MegaCrit.Sts2.Core.Runs;

namespace SpireMentor;

internal static partial class SimScreenAdvice
{
    private static SimScreenDecision? DescribeObservedRelicOffer(NChooseARelicSelection screen, bool witnessOnly)
    {
        RunState? run = RunManager.Instance.DebugOnlyGetState();
        if (run?.CurrentRoom?.RoomType != RoomType.Boss || LocalContext.GetMe(run) is not { } player)
            return null;
        var offers = UiHelper.FindAll<NRelicBasicHolder>(screen)
            .Where(holder => GodotObject.IsInstanceValid(holder) && holder.IsVisibleInTree())
            .Select(holder => (Holder: holder, Relic: SafeRelicModel(holder.Relic)))
            .Where(row => row.Relic != null).ToArray();
        if (offers.Length == 0 || offers.Any(row => !row.Holder.IsEnabled))
            return null;
        var rows = offers.Select((row, i) => OfferRow(i, row.Relic!, row.Relic!.Title.GetFormattedText(),
            row.Relic.Id.Entry)).ToList();
        return BuildRunOffer(screen, run, player, "relic", "boss", rows,
            offers.Select(row => (Control?)row.Holder).ToList(), witnessOnly);
    }

    private static SimScreenDecision? DescribeObservedBundleOffer(NChooseABundleSelectionScreen screen, bool witnessOnly)
    {
        RunState? run = RunManager.Instance.DebugOnlyGetState();
        if (run == null || LocalContext.GetMe(run) is not { } player)
            return null;
        var bundles = UiHelper.FindAll<NCardBundle>(screen)
            .Where(bundle => GodotObject.IsInstanceValid(bundle) && bundle.IsVisibleInTree()).ToArray();
        if (bundles.Length == 0 || bundles.Any(bundle => !bundle.Hitbox.IsEnabled))
            return null;
        var rows = bundles.Select((bundle, i) =>
        {
            var cards = bundle.Bundle.ToArray();
            var row = OfferRow(i, bundle, string.Join(" + ", cards.Select(c => c.Title)), null);
            row["cards"] = cards.Select(card => new
            {
                id = card.Id.Entry, upgrade_level = card.CurrentUpgradeLevel, enchantment = card.Enchantment?.Id.Entry,
            }).ToArray();
            return row;
        }).ToList();
        return BuildRunOffer(screen, run, player, "bundle", "bundle", rows,
            bundles.Select(bundle => (Control?)bundle).ToList(), witnessOnly);
    }

    private static SimScreenDecision? DescribeObservedPotionOffer(NRewardsScreen screen, bool witnessOnly)
    {
        var run = RunManager.Instance.DebugOnlyGetState();
        if (run == null || LocalContext.GetMe(run) is not { } player || player.PotionSlots.Any(p => p == null))
            return null;
        var blocked = FullBeltPotionRewards(screen, player).Where(button => button.IsVisibleInTree()).ToArray();
        if (blocked is not [var button] || button.Reward is not PotionReward { Potion: { } incoming })
            return null;
        bool ru = TranslationServer.GetLocale().StartsWith("ru", StringComparison.OrdinalIgnoreCase);
        string incomingName = SafePotionTitle(incoming);
        var rows = new List<Dictionary<string, object?>>
        {
            OfferRow(0, incoming, ru ? "Оставить зелья в поясе" : "Keep the current potions", null),
        };
        var nodes = new List<Control?> { null };
        for (int slot = 0; slot < player.PotionSlots.Count; slot++)
        {
            var outgoing = player.PotionSlots[slot]!;
            var row = OfferRow(slot + 1, outgoing,
                (ru ? "Заменить " : "Replace ") + SafePotionTitle(outgoing) + " → " + incomingName, outgoing.Id.Entry);
            row["slot"] = slot;
            rows.Add(row);
            nodes.Add(null);
        }
        return BuildRunOffer(screen, run, player, "potion_swap", "reward", rows, nodes, witnessOnly,
            incoming.Id.Entry, button.Reward);
    }

    private static SimScreenDecision? DescribeObservedAncientOffer(bool witnessOnly)
    {
        var run = RunManager.Instance.DebugOnlyGetState();
        if (SimMp.IsMultiplayer || run?.CurrentRoom is not EventRoom live || LocalContext.GetMe(run) is not { } player ||
            Engine.GetMainLoop() is not SceneTree tree ||
            tree.Root.GetNodeOrNull<NEventRoom>(EventRoomPath) is not { } room || !room.IsVisibleInTree() ||
            UiHelper.FindFirst<NAncientEventLayout>(room) is not { } ancient || !ancient.IsVisibleInTree() ||
            live.LocalMutableEvent is not { IsFinished: false } ev ||
            !ReferenceEquals(EventRoomEventField?.GetValue(room), ev))
            return null;
        var options = ev.CurrentOptions.ToArray();
        if (options.Length == 0 || options.All(option => option.IsProceed || option.WasChosen))
            return null;
        var buttons = UiHelper.FindAll<NEventOptionButton>(room)
            .Where(button => GodotObject.IsInstanceValid(button) && button.IsVisibleInTree() &&
                ReferenceEquals(button.Event, ev)).ToArray();
        if (buttons.Length != options.Length)
            return null;
        var rows = new List<Dictionary<string, object?>>();
        var nodes = new List<Control?>();
        foreach (var option in options)
        {
            var button = buttons.SingleOrDefault(b => ReferenceEquals(b.Option, option));
            if (button == null)
                return null;
            var row = OfferRow(rows.Count, option, option.Title.GetFormattedText(), option.Relic?.Id.Entry);
            row["enabled"] = button.IsEnabled && !option.IsLocked && !option.IsProceed && !option.WasChosen;
            row["lethal"] = option.WillKillPlayer?.Invoke(player) == true;
            rows.Add(row);
            nodes.Add(button);
        }
        bool neow = ev.Id.Entry == "NEOW";
        return BuildRunOffer(room, run, player, neow ? "neow" : "relic", neow ? "NEOW" : "ancient",
            rows, nodes, witnessOnly, offerIdentity: ev, ancientId: ev.Id.Entry);
    }

    private static SimScreenDecision? DescribeAncientGrid(NCardGridSelectionScreen screen, bool witnessOnly)
    {
        var run = RunManager.Instance.DebugOnlyGetState();
        if (SimMp.IsMultiplayer || run?.CurrentRoom is not EventRoom room ||
            room.LocalMutableEvent is not MegaCrit.Sts2.Core.Models.AncientEventModel ev ||
            LocalContext.GetMe(run) is not { } player || !screen.IsVisibleInTree())
            return null;
        string kind = "unsupported_grid";
        if (ObservedSelectionPrefs(screen) is { } prefs && !prefs.Cancelable &&
            prefs.MinSelect == 1 && prefs.MaxSelect == 1 && SelectedCount(screen) == 0)
        {
            if (screen is NDeckCardSelectScreen &&
                prefs.Prompt.LocEntryKey == CardSelectorPrefs.RemoveSelectionPrompt.LocEntryKey)
                kind = "ancient_remove";
            if (screen is NDeckUpgradeSelectScreen &&
                prefs.Prompt.LocEntryKey == CardSelectorPrefs.UpgradeSelectionPrompt.LocEntryKey)
                kind = "ancient_upgrade";
        }
        var choices = ObservedDeckChoices(screen, player, card => kind switch
        {
            "ancient_remove" => card.IsRemovable,
            "ancient_upgrade" => card.IsUpgradable,
            _ => true,
        });
        if (choices is not { } grid)
            return null;
        foreach (var row in grid.Rows)
            row["enabled"] = true;
        return BuildRunOffer(screen, run, player, kind, "ancient_grid", grid.Rows, grid.Nodes,
            witnessOnly, offerIdentity: screen, ancientId: ev.Id.Entry);
    }

    private static Dictionary<string, object?> OfferRow(int index, object instance, string name, string? id) =>
        new() { ["index"] = index, ["name"] = name, ["id"] = id, ["enabled"] = true,
            ["instance_id"] = SpireMindCurrent.HandInstance(instance) };

    private static SimScreenDecision BuildRunOffer(CanvasItem screen, RunState run, Player player, string kind,
        string source, List<Dictionary<string, object?>> rows, List<Control?> nodes, bool witnessOnly,
        string? potion = null, object? offerIdentity = null, string? ancientId = null)
    {
        var state = new Dictionary<string, object>
        {
            ["type"] = "run_offer",
            ["offer_kind"] = kind,
            ["offer_source"] = source,
            ["run_offers"] = rows,
        };
        if (ancientId != null)
            state["ancient_id"] = ancientId;
        if (potion != null)
            state["offered_potion"] = potion;
        string signature = SpireMindCurrent.RunOfferKey(state, new
        {
            Identity = offerIdentity == null ? 0 : SpireMindCurrent.HandInstance(offerIdentity),
            Act = run.CurrentActIndex,
            Location = run.CurrentMapCoord?.row,
            Floor = run.TotalFloor,
            Hp = player.Creature.CurrentHp,
            MaxHp = player.Creature.MaxHp,
            Gold = player.Gold,
            Potions = player.PotionSlots.Select(p => p == null ? 0 : SpireMindCurrent.HandInstance(p)).ToArray(),
            Relics = player.Relics.Select(r => r.Id.Entry).ToArray(),
            Deck = player.Deck.Cards.Select(card => new
            {
                Id = SpireMindCurrent.HandInstance(card),
                card.CurrentUpgradeLevel,
                Enchantment = card.Enchantment?.Id.Entry,
                Amount = card.Enchantment?.Amount,
            }).ToArray(),
        });
        if (!witnessOnly)
        {
            SimStateExtractor.ApplyEnvelope(state, run, player, nativeCurrent: true);
            var map = SimStateExtractor.SerializeMapGraph(run);
            // GetAllMapPoints can omit the separate entrance. Before the
            // first move, let Rust verify the actual start and its edges.
            if (ancientId != null && run.CurrentMapCoord == null &&
                run.Map.StartingMapPoint is { } start &&
                map.GetValueOrDefault("nodes") is List<Dictionary<string, object?>> points &&
                !points.Any(point => Equals(point["row"], start.coord.row)))
            {
                points.Add(new()
                {
                    ["row"] = start.coord.row, ["col"] = start.coord.col,
                    ["type"] = start.PointType.ToString(),
                    ["children"] = start.Children.Select(child =>
                        new { col = child.coord.col, row = child.coord.row }).ToArray(),
                });
            }
            state["map"] = map;
        }
        return new SimScreenDecision
        {
            AdviceFor = "run_offer",
            State = state,
            Screen = screen,
            ScreenName = screen.GetType().Name,
            Signature = signature,
            OptionCount = nodes.Count,
            OptionLabels = rows.Select(row => (string)row["name"]!).ToList(),
            OptionNodes = nodes,
        };
    }
}
