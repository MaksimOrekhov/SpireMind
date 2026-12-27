using System;
using System.Buffers;
using System.Collections.Generic;
using System.Linq;
using System.Runtime.CompilerServices;
using System.Security.Cryptography;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Threading;

namespace SpireMentor;

// The generated schema is also compiled into the Rust receiver. A new
// field needs an explicit declaration even when upstream adds it to a DTO.
internal static class SpireMindCurrent
{
    internal const int Version = 1;
    internal static bool ResolvedSingle(int min, int max, bool picked) =>
        min == 1 && max == 1 && picked;
    private static readonly JsonElement Schema = JsonSerializer.Deserialize<JsonElement>(SpireMindCurrentSchema.Json);
    private static readonly ConditionalWeakTable<object, CardHandle> HandHandles = new();
    private static readonly string[] MapKeyFields = { "index", "row", "col", "type" };
    private static readonly string[] RewardKeyFields =
        { "index", "id", "upgrade_level", "upgraded", "cost", "enchantment", "enchantment_amount" };
    private static long _nextHandle;

    private sealed record CardHandle(long Id);

    // Assign on first appearance in the hand, never while traversing a draw pile.
    internal static long HandInstance(object card) =>
        HandHandles.GetValue(card, _ => new CardHandle(Interlocked.Increment(ref _nextHandle))).Id;

    internal static bool IsSettled(int? resolvingCards) => resolvingCards == 0;

    internal static string ShopKey(string context, Dictionary<string, object> state) =>
        Convert.ToHexString(SHA256.HashData(JsonSerializer.SerializeToUtf8Bytes(new
        {
            Context = context,
            Gold = state.GetValueOrDefault("shop_gold"),
            Slots = state.GetValueOrDefault("shop_slots"),
            Cards = state.GetValueOrDefault("removal_cards"),
            CanCancel = state.GetValueOrDefault("can_cancel_removal"),
            RemovalPrice = state.GetValueOrDefault("removal_price"),
            Run = state.GetValueOrDefault("shop_witness"),
        })));

    internal static string RestKey(string context, Dictionary<string, object> state) =>
        Convert.ToHexString(SHA256.HashData(JsonSerializer.SerializeToUtf8Bytes(new
        {
            Context = context,
            Options = state.GetValueOrDefault("rest_options"),
            Cards = state.GetValueOrDefault("rest_cards"),
            Taken = state.GetValueOrDefault("rest_taken"),
            CanLeave = state.GetValueOrDefault("rest_can_leave"),
            CanCancel = state.GetValueOrDefault("rest_can_cancel"),
            Run = state.GetValueOrDefault("rest_witness"),
        })));

    internal static string? ScreenKey(string context, string signature, Dictionary<string, object> state)
    {
        if (context is "shop" or "shop_removal")
            return state.ContainsKey("shop_slots") && signature.Length == 64 ? signature : null;
        if (context is "rest_site" or "rest_upgrade")
            return state.ContainsKey("rest_options") && signature.Length == 64 ? signature : null;
        if (context == "event")
            return state.ContainsKey("event_options") && signature.Length == 64 ? signature : null;
        if (context == "combat_choice")
            return state.ContainsKey("cards") && signature.Length == 64 ? signature : null;
        if (context == "run_offer")
            return state.ContainsKey("run_offers") && signature.Length == 64 ? signature : null;
        (string field, string[] keys) = context switch
        {
            "map_select" => ("nodes", MapKeyFields),
            "card_reward" => ("cards", RewardKeyFields),
            _ => ("", Array.Empty<string>()),
        };
        if (keys.Length == 0 || !state.TryGetValue(field, out object? value) ||
            value is not IEnumerable<Dictionary<string, object?>> options)
            return null;
        return JsonSerializer.Serialize(new
        {
            AdviceFor = context,
            SignatureOrDefault = signature,
            Floor = state.GetValueOrDefault("floor"),
            CanSkip = state.GetValueOrDefault("can_skip"),
            Options = options.Select(option => keys.Select(key => option.GetValueOrDefault(key)).ToArray()),
        });
    }

    internal static string EventKey(Dictionary<string, object> state, object run) =>
        Convert.ToHexString(SHA256.HashData(JsonSerializer.SerializeToUtf8Bytes(new
        {
            Id = state.GetValueOrDefault("event_id"),
            Page = state.GetValueOrDefault("event_page"),
            Options = state.GetValueOrDefault("event_options"),
            Trail = state.GetValueOrDefault("event_trail"),
            Run = run,
        })));

    internal static bool MittensPrompt(string? method, string? prompt, string? source, string? kind,
        bool? cancelable, string activePrompt, int min, int max, bool activeCancelable) =>
        method == "FromHand" && prompt == "TO_EXHAUST" && source == "TOASTY_MITTENS" &&
        kind == "relic" && cancelable == false && activePrompt == prompt &&
        min == 1 && max == 1 && !activeCancelable;

    internal static string CombatChoiceKey(long before, Dictionary<string, object> state, string? turnStart = null) =>
        Convert.ToHexString(SHA256.HashData(JsonSerializer.SerializeToUtf8Bytes(new
        {
            Before = before,
            TurnStart = turnStart,
            Screen = state.GetValueOrDefault("choice_screen"),
            Source = state.GetValueOrDefault("source"),
            Min = state.GetValueOrDefault("min_select"),
            Max = state.GetValueOrDefault("max_select"),
            Failure = state.GetValueOrDefault("choice_failure"),
            Cards = state["cards"],
            Current = state["current"],
            Selected = state.GetValueOrDefault("selected"),
            CanConfirm = state.GetValueOrDefault("can_confirm"),
        })));

    internal static string RunOfferKey(Dictionary<string, object> state, object run) =>
        Convert.ToHexString(SHA256.HashData(JsonSerializer.SerializeToUtf8Bytes(new
        {
            Kind = state["offer_kind"],
            Source = state["offer_source"],
            Ancient = state.GetValueOrDefault("ancient_id"),
            Rows = state["run_offers"],
            Potion = state.GetValueOrDefault("offered_potion"),
            Run = run,
        })));

    internal static JsonObject Combat(Dictionary<string, object> state)
    {
        JsonElement source = JsonSerializer.SerializeToElement(state);
        // Native combat always carries an enemy list, including an empty list.
        if (source.GetProperty("enemies").ValueKind != JsonValueKind.Array)
            throw new JsonException("Invalid native current-state enemies");
        var bytes = new ArrayBufferWriter<byte>();
        using (var writer = new Utf8JsonWriter(bytes))
            Project(writer, source, Schema.GetProperty("frame"), root: true);
        return JsonNode.Parse(bytes.WrittenSpan)!.AsObject();
    }

    internal static string Key(JsonObject frame)
    {
        var bytes = new ArrayBufferWriter<byte>();
        using (var writer = new Utf8JsonWriter(bytes))
        {
            writer.WriteStartObject();
            foreach (var (name, value) in frame)
            {
                if (name is "state_id" or "request_id" or "capabilities")
                    continue;
                writer.WritePropertyName(name);
                if (value is null)
                    writer.WriteNullValue();
                else
                    value.WriteTo(writer);
            }
            writer.WriteEndObject();
        }
        return Convert.ToHexString(SHA256.HashData(bytes.WrittenSpan));
    }

    internal static string Screen(Dictionary<string, object> state)
    {
        foreach (string field in new[] { "seed", "rng", "coop_rng", "combat_log" })
            state.Remove(field);
        if (state.Remove("combat"))
            state.TryAdd("surface", "embedded_combat");
        return JsonSerializer.Serialize(state);
    }

    private static void Project(Utf8JsonWriter output, JsonElement value, JsonElement shape,
        bool root = false, bool enemy = false)
    {
        if (value.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined)
        {
            output.WriteNullValue();
            return;
        }
        if (shape.ValueKind == JsonValueKind.String)
        {
            string name = shape.GetString()!;
            switch (name)
            {
                case "s" when value.ValueKind == JsonValueKind.String:
                case "i" when value.ValueKind == JsonValueKind.Number && value.TryGetInt64(out _):
                case "b" when value.ValueKind is JsonValueKind.True or JsonValueKind.False:
                    value.WriteTo(output);
                    return;
                case "s": case "i": case "b":
                    throw new JsonException("Invalid native current-state scalar");
                default:
                    Project(output, value, Schema.GetProperty(name), enemy: enemy);
                    return;
            }
        }
        if (shape.ValueKind == JsonValueKind.Array)
        {
            output.WriteStartArray();
            if (shape.GetArrayLength() == 2)
                WriteSortedBag(output, value, shape[0]);
            else
                foreach (JsonElement row in value.EnumerateArray())
                    WriteListEntry(output, row, shape[0], enemy);
            output.WriteEndArray();
            return;
        }
        output.WriteStartObject();
        foreach (JsonProperty field in shape.EnumerateObject())
        {
            // In the pinned release NextMove is the move already telegraphed.
            // The schema still admits only the flags of completed moves.
            if (enemy && field.Name == "current_move")
            {
                value.TryGetProperty("next_move_id", out JsonElement nextMove);
                output.WritePropertyName(field.Name);
                Project(output, nextMove, field.Value);
            }
            else if (enemy && field.Name == "completed_move_flags" &&
                     value.TryGetProperty("ai", out JsonElement ai) && ai.ValueKind == JsonValueKind.Object)
            {
                output.WritePropertyName(field.Name);
                Project(output, ai, field.Value);
            }
            else if (value.TryGetProperty(field.Name, out JsonElement item))
            {
                output.WritePropertyName(field.Name);
                Project(output, item, field.Value, enemy: root && field.Name == "enemies");
            }
        }
        if (root)
            output.WriteNumber("native_current", Version);
        output.WriteEndObject();
    }

    private static void WriteListEntry(Utf8JsonWriter output, JsonElement row, JsonElement shape, bool enemy)
    {
        if (row.ValueKind == JsonValueKind.Null)
            throw new JsonException("Null current-state list entry");
        Project(output, row, shape, enemy: enemy);
    }

    private static void WriteSortedBag(Utf8JsonWriter output, JsonElement value, JsonElement rowShape)
    {
        // Preserve the contract's ordinal order of projected JSON strings.
        var entries = new List<string>(value.GetArrayLength());
        var bytes = new ArrayBufferWriter<byte>();
        using var rowWriter = new Utf8JsonWriter(bytes);
        foreach (JsonElement row in value.EnumerateArray())
        {
            WriteListEntry(rowWriter, row, rowShape, enemy: false);
            rowWriter.Flush();
            entries.Add(System.Text.Encoding.UTF8.GetString(bytes.WrittenSpan));
            bytes.Clear();
            rowWriter.Reset();
        }
        entries.Sort(StringComparer.Ordinal);
        foreach (string entry in entries)
            output.WriteRawValue(entry);
    }
}
