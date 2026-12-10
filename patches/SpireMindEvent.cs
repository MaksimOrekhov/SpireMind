using System;
using System.Collections.Generic;
using System.Linq;
using Godot;
using HarmonyLib;
using MegaCrit.Sts2.Core.AutoSlay.Helpers;
using MegaCrit.Sts2.Core.Context;
using MegaCrit.Sts2.Core.Events;
using MegaCrit.Sts2.Core.Localization;
using MegaCrit.Sts2.Core.Localization.DynamicVars;
using MegaCrit.Sts2.Core.Models;
using MegaCrit.Sts2.Core.Models.Cards;
using MegaCrit.Sts2.Core.Models.Potions;
using MegaCrit.Sts2.Core.Models.Relics;
using MegaCrit.Sts2.Core.Nodes.Events;
using MegaCrit.Sts2.Core.Nodes.Rooms;
using MegaCrit.Sts2.Core.Rooms;
using MegaCrit.Sts2.Core.Runs;

namespace SpireMentor;

internal static partial class SimScreenAdvice
{
    private static SimScreenDecision? DescribeObservedEvent(bool witnessOnly)
    {
        RunState? run = RunManager.Instance.DebugOnlyGetState();
        if (Engine.GetMainLoop() is not SceneTree tree || SimMp.IsMultiplayer ||
            run?.CurrentRoom is not EventRoom live || LocalContext.GetMe(run) is not { } player ||
            run.CurrentMapPointHistoryEntry is not { } history ||
            tree.Root.GetNodeOrNull<NEventRoom>(EventRoomPath) is not { } room ||
            !GodotObject.IsInstanceValid(room) || !room.IsVisibleInTree())
            return null;
        var ev = live.LocalMutableEvent;
        if (!ReferenceEquals(EventRoomEventField?.GetValue(room), ev) ||
            ev.Id.Entry is not ("BYRDONIS_NEST" or "DROWNING_BEACON" or "THE_LANTERN_KEY") ||
            ev.IsFinished || ev.Description?.LocEntryKey is not { Length: > 0 } page)
            return null;

        var options = new List<Dictionary<string, object?>>();
        var nodes = new List<Control?>();
        var labels = new List<string>();
        var current = ev.CurrentOptions.ToList();
        foreach (var button in UiHelper.FindAll<NEventOptionButton>(room))
        {
            if (!GodotObject.IsInstanceValid(button) || !button.IsVisibleInTree() ||
                !ReferenceEquals(button.Event, ev) || button.Option.IsProceed)
                continue;
            var option = button.Option;
            int slot = current.FindIndex(x => ReferenceEquals(x, option));
            if (slot < 0 || option.WasChosen ||
                !option.Title.LocEntryKey.EndsWith(".title", StringComparison.Ordinal))
                return null;
            string key = option.Title.LocEntryKey[..^6];
            if (ReadEventTerms(key, option.Description) is not { } terms)
                return null;
            string label = option.Title.GetFormattedText();
            options.Add(new()
            {
                ["index"] = nodes.Count,
                ["slot"] = slot,
                ["key"] = key,
                ["name"] = label,
                ["instance_id"] = SpireMindCurrent.HandInstance(option),
                ["enabled"] = button.IsEnabled && !option.IsLocked,
                ["lethal"] = option.WillKillPlayer?.Invoke(player) ?? false,
                ["terms"] = terms,
            });
            nodes.Add(button);
            labels.Add(label);
        }
        if (options.Count == 0 || options.Count != current.Count)
            return null;
        var state = new Dictionary<string, object>
        {
            ["type"] = "event",
            ["event_id"] = ev.Id.Entry,
            ["event_page"] = page,
            ["event_options"] = options,
            // Only localization keys of completed choices. Never read or
            // export the history entries' arbitrary variable dictionaries.
            ["event_trail"] = history.GetEntry(player.NetId).EventChoices
                .Select(pick => pick.Title.LocEntryKey).ToArray(),
        };
        string signature = SpireMindCurrent.EventKey(state, new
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
        });
        if (!witnessOnly)
            SimStateExtractor.ApplyEnvelope(state, run, player, nativeCurrent: true);
        return new SimScreenDecision
        {
            AdviceFor = "event",
            State = state,
            Signature = signature,
            Screen = room,
            ScreenName = nameof(NEventRoom),
            OptionCount = nodes.Count,
            OptionNodes = nodes,
            OptionLabels = labels,
        };
    }

    // Export only parameters that occur in the corresponding pinned option
    // description. Resolve an item to its registry identity only after its
    // bound value matches the localized title actually displayed.
    private static Dictionary<string, object>? ReadEventTerms(string key, LocString description)
    {
        if (description.LocEntryKey != key + ".description")
            return null;
        var terms = new Dictionary<string, object>();
        bool observed = key switch
        {
            "BYRDONIS_NEST.pages.INITIAL.options.EAT" => Number("MaxHp"),
            "BYRDONIS_NEST.pages.INITIAL.options.TAKE" =>
                Item("Card", ModelDb.Card<ByrdonisEgg>().Title, ModelDb.Card<ByrdonisEgg>().Id.Entry),
            "DROWNING_BEACON.pages.INITIAL.options.BOTTLE" =>
                Item("Potion", ModelDb.Potion<GlowwaterPotion>().Title.GetFormattedText(), ModelDb.Potion<GlowwaterPotion>().Id.Entry),
            "DROWNING_BEACON.pages.INITIAL.options.CLIMB" => Number("HpLoss") &&
                Item("Relic", ModelDb.Relic<FresnelLens>().Title.GetFormattedText(), ModelDb.Relic<FresnelLens>().Id.Entry),
            "THE_LANTERN_KEY.pages.INITIAL.options.RETURN_THE_KEY" => Number("Gold"),
            "THE_LANTERN_KEY.pages.INITIAL.options.KEEP_THE_KEY" or
            "THE_LANTERN_KEY.pages.KEEP_THE_KEY.options.FIGHT" => true,
            _ => false,
        };
        return observed ? terms : null;

        bool Number(string name)
        {
            if (!description.Variables.TryGetValue(name, out object? raw))
                return false;
            var value = raw switch
            {
                DynamicVar v when v is not StringVar => v.IntValue,
                int n => n,
                _ => -1,
            };
            if (value < 0)
                return false;
            terms[name] = value;
            return true;
        }

        bool Item(string name, string title, string id)
        {
            if (!description.Variables.TryGetValue(name, out object? raw))
                return false;
            string? observedTitle = raw switch
            {
                StringVar variable => variable.StringValue,
                LocString loc => loc.GetFormattedText(),
                string text => text,
                _ => null,
            };
            if (observedTitle != title)
                return false;
            terms[name] = id;
            return true;
        }
    }
}

[HarmonyPatch(typeof(NEventRoom), nameof(NEventRoom.OptionButtonClicked))]
internal static class SpireMindEventChanges
{
    [HarmonyPostfix]
    private static void Postfix(EventOption option)
    {
        if (!option.IsLocked)
            SimAdvisor.Instance.OnSpireMindObservedScreenChange();
    }
}
