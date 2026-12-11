using System;
using System.Collections.Generic;
using System.Linq;
using System.Text.Json;
using System.Text.RegularExpressions;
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
    private static readonly JsonElement EventContracts =
        JsonSerializer.Deserialize<JsonElement>(SpireMindEventContracts.Json);
    private static readonly Regex EventParameter =
        new(@"(?<!\{)\{([A-Za-z][A-Za-z0-9_]*)", RegexOptions.CultureInvariant);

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
            ev.IsFinished || ev.Description?.LocEntryKey is not { Length: > 0 } page ||
            !page.StartsWith(ev.Id.Entry + ".pages.", StringComparison.Ordinal) ||
            !EventContracts.TryGetProperty(page, out var contract))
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
            if (!contract.GetProperty("options").TryGetProperty(key, out var expected) ||
                ReadEventTerms(key, option.Title, option.Description, expected) is not { } terms)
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

    private static HashSet<string> VisibleEventParameters(LocString text) =>
        EventParameter.Matches(text.GetRawText())
            .Select(match => match.Groups[1].Value).ToHashSet(StringComparer.Ordinal);

    // Check the bound templates for the actual locale. Only variables
    // rendered by this option's approved title or description cross the wire.
    private static Dictionary<string, object>? ReadEventTerms(
        string key, LocString title, LocString description, JsonElement expected)
    {
        if (!description.IsEmpty && description.LocEntryKey != key + ".description")
            return null;
        var titleParams = VisibleEventParameters(title);
        var bodyParams = VisibleEventParameters(description);
        var visible = titleParams.Concat(bodyParams).ToHashSet(StringComparer.Ordinal);
        if (!visible.SetEquals(expected.EnumerateObject().Select(property => property.Name)))
            return null;

        var terms = new Dictionary<string, object>();
        foreach (var parameter in expected.EnumerateObject())
        {
            object? Read(LocString template) =>
                template.Variables.TryGetValue(parameter.Name, out var value)
                    ? EventTerm(value, parameter.Value.GetString()) : null;
            var observed = Read(titleParams.Contains(parameter.Name) ? title : description);
            if (observed == null || titleParams.Contains(parameter.Name) &&
                bodyParams.Contains(parameter.Name) && !Equals(observed, Read(description)))
                return null;
            terms.Add(parameter.Name, observed);
        }
        return terms;
    }

    private static object? EventTerm(object raw, string? type)
    {
        if (type == "int")
        {
            var value = raw switch
            {
                DynamicVar v when v is not StringVar => v.IntValue,
                int n => n,
                _ => -1,
            };
            return value >= 0 ? value : null;
        }

        string? title = type switch
        {
            "BYRDONIS_EGG" => ModelDb.Card<ByrdonisEgg>().Title,
            "GLOWWATER_POTION" => ModelDb.Potion<GlowwaterPotion>().Title.GetFormattedText(),
            "FRESNEL_LENS" => ModelDb.Relic<FresnelLens>().Title.GetFormattedText(),
            _ => null,
        };
        string? observed = raw switch
        {
            StringVar variable => variable.StringValue,
            LocString loc => loc.GetFormattedText(),
            string text => text,
            _ => null,
        };
        return title != null && observed == title ? type : null;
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
