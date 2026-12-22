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
using MegaCrit.Sts2.Core.Entities.Players;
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
        var slots = new HashSet<int>();
        var plurals = new List<(string Name, int Value)>();
        foreach (var button in UiHelper.FindAll<NEventOptionButton>(room))
        {
            if (!GodotObject.IsInstanceValid(button) || !button.IsVisibleInTree() ||
                !ReferenceEquals(button.Event, ev) || button.Option.IsProceed)
                continue;
            var option = button.Option;
            int slot = current.FindIndex(x => ReferenceEquals(x, option));
            if (slot < 0 || !slots.Add(slot) || option.WasChosen ||
                !option.Title.LocEntryKey.EndsWith(".title", StringComparison.Ordinal))
                return null;
            string key = option.Title.LocEntryKey[..^6];
            if (!contract.GetProperty("options").TryGetProperty(key, out var expected) ||
                ReadEventTerms(key, option.Title, option.Description, expected, player, plurals) is not { } terms)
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
        foreach (var (name, value) in plurals)
            if (!options.Any(row => row["terms"] is Dictionary<string, object> terms &&
                terms.TryGetValue(name, out var other) && Equals(other, value)))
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
            Buttons = nodes.Select(node => node!.GetInstanceId()).ToArray(),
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
        string key, LocString title, LocString description, JsonElement expected,
        Player player, List<(string Name, int Value)> plurals)
    {
        if (!description.IsEmpty && description.LocEntryKey != key + ".description")
            return null;
        var titleParams = VisibleEventParameters(title);
        var bodyParams = VisibleEventParameters(description);
        var visible = titleParams.Concat(bodyParams).ToHashSet(StringComparer.Ordinal);
        // The Russian templates also use a sibling option's count to
        // select a grammatical form. Require its visible numeric witness.
        string? plural = key switch
        {
            "CRYSTAL_SPHERE.pages.INITIAL.options.UNCOVER_FUTURE" => "PaymentPlanCount",
            "SELF_HELP_BOOK.pages.INITIAL.options.READ_PASSAGE" or
            "SELF_HELP_BOOK.pages.INITIAL.options.READ_THE_BACK" => "Enchantment3Amount",
            _ => null,
        };
        if (plural != null && visible.Remove(plural))
        {
            if (titleParams.Contains(plural) || !description.Variables.TryGetValue(plural, out var raw) ||
                EventTerm(raw, "int", player) is not int count)
                return null;
            plurals.Add((plural, count));
        }

        if (!visible.SetEquals(expected.EnumerateObject().Select(property => property.Name)
            .Where(name => name != "TitleRarity")))
            return null;

        var terms = new Dictionary<string, object>();
        foreach (var parameter in expected.EnumerateObject())
        {
            // The payment and reward can have different rarity.
            if (parameter.Name is "TitleRarity" || parameter.Value.GetString() == "card_rarity")
            {
                var source = parameter.Name == "TitleRarity" ? title : description;
                if (!titleParams.Contains("Rarity") || !bodyParams.Contains("Rarity") ||
                    !source.Variables.TryGetValue("Rarity", out var rarity) ||
                    EventTerm(rarity, parameter.Value.GetString(), player) is not string word)
                    return null;
                terms.Add(parameter.Name, word);
                continue;
            }

            object? Read(LocString template) =>
                template.Variables.TryGetValue(parameter.Name, out var value)
                    ? EventTerm(value, parameter.Value.GetString(), player) : null;
            var observed = Read(titleParams.Contains(parameter.Name) ? title : description);
            if (observed == null || titleParams.Contains(parameter.Name) &&
                bodyParams.Contains(parameter.Name) && !Equals(observed, Read(description)))
                return null;
            terms.Add(parameter.Name, observed);
        }
        return terms;
    }

    // Build the title index once per language, only when a public
    // relic exchange is actually on screen. Ambiguous names fail closed.
    private static string? _eventLanguage;
    private static ILookup<string, string>? _eventRelics;

    private static object? EventTerm(object raw, string? type, Player player)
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

        if (type == "solo")
            return raw is false ? type : null;

        string? title = type switch
        {
            "tea:BONE_TEA" => ModelDb.Relic<BoneTea>().DynamicDescription.GetFormattedText(),
            "tea:EMBER_TEA" => ModelDb.Relic<EmberTea>().DynamicDescription.GetFormattedText(),
            "tea:TEA_OF_DISCOURTESY" => ModelDb.Relic<TeaOfDiscourtesy>().DynamicDescription.GetFormattedText(),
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
        if (string.IsNullOrEmpty(observed) || type == null)
            return null;
        static string? Unique(IEnumerable<string> ids)
        {
            var matches = ids.Take(2).ToArray();
            return matches.Length == 1 ? matches[0] : null;
        }
        if (type == "potion")
            return Unique(player.PotionSlots.Where(p => p?.Title.GetFormattedText() == observed)
                .Select(p => p!.Id.Entry));
        if (type == "unique_card")
            return Unique(player.Deck.Cards.Where(c => c.Title == observed).Select(c => c.Id.Entry));
        if (type == "offer_relic")
        {
            string language = LocManager.Instance.Language;
            if (_eventRelics == null || _eventLanguage != language)
            {
                _eventRelics = ModelDb.AllRelics.ToLookup(r => r.Title.GetFormattedText(), r => r.Id.Entry);
                _eventLanguage = language;
            }
            return Unique(_eventRelics[observed].Distinct());
        }
        if (type == "relic")
            return Unique(player.Relics.Where(r => r.Title.GetFormattedText() == observed)
                .Select(r => r.Id.Entry));
        if (type is "card_rarity" or "potion_rarity" or "card_type")
        {
            string[] words = type == "card_type" ? ["ATTACK", "POWER", "SKILL"] :
                ["COMMON", "UNCOMMON", "RARE", "EVENT"];
            return Unique(words.Where(word =>
                new LocString("gameplay_ui", $"{type.ToUpperInvariant()}.{word}").GetFormattedText() == observed));
        }
        var pair = type.Split(':');
        if (pair.Length == 2 && pair[0] is "cards" or "relics" or "enchantments")
            title = new LocString(pair[0], pair[1] + ".title").GetFormattedText();
        return title != null && observed == title ? pair[^1] : null;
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
