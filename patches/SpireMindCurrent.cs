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
    private static readonly JsonElement Schema = JsonSerializer.Deserialize<JsonElement>(SpireMindCurrentSchema.Json);
    private static readonly ConditionalWeakTable<object, CardHandle> HandHandles = new();
    private static long _nextHandle;

    private sealed record CardHandle(long Id);

    // Assign on first appearance in the hand, never while traversing a draw pile.
    internal static long HandInstance(object card) =>
        HandHandles.GetValue(card, _ => new CardHandle(Interlocked.Increment(ref _nextHandle))).Id;

    internal static bool IsSettled(int? resolvingCards) => resolvingCards == 0;

    internal static JsonObject Combat(Dictionary<string, object> state)
    {
        JsonElement source = JsonSerializer.SerializeToElement(state);
        // Native combat always carries an enemy list, including an empty list.
        if (source.GetProperty("enemies").ValueKind != JsonValueKind.Array)
            throw new JsonException("Invalid native current-state enemies");
        JsonObject frame = Project(source, Schema.GetProperty("frame"), root: true)!.AsObject();
        frame["native_current"] = Version;
        return frame;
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

    private static JsonNode? Project(JsonElement value, JsonElement shape, bool root = false, bool enemy = false)
    {
        if (value.ValueKind is JsonValueKind.Null or JsonValueKind.Undefined)
            return null;
        if (shape.ValueKind == JsonValueKind.String)
        {
            string name = shape.GetString()!;
            switch (name)
            {
                case "s" when value.ValueKind == JsonValueKind.String:
                case "i" when value.ValueKind == JsonValueKind.Number && value.TryGetInt64(out _):
                case "b" when value.ValueKind is JsonValueKind.True or JsonValueKind.False:
                    return JsonValue.Create(value);
                case "s": case "i": case "b":
                    throw new JsonException("Invalid native current-state scalar");
                default:
                    return Project(value, Schema.GetProperty(name), enemy: enemy);
            }
        }
        if (shape.ValueKind == JsonValueKind.Array)
        {
            IEnumerable<JsonNode?> entries = value.EnumerateArray().Select(row =>
                Project(row, shape[0], enemy: enemy) ?? throw new JsonException("Null current-state list entry"));
            if (shape.GetArrayLength() == 2)
                entries = entries.OrderBy(row => row!.ToJsonString(), StringComparer.Ordinal);
            return new JsonArray(entries.ToArray());
        }
        var result = new JsonObject();
        foreach (JsonProperty field in shape.EnumerateObject())
        {
            // In the pinned release NextMove is the move already telegraphed.
            // The schema still admits only the flags of completed moves.
            if (enemy && field.Name == "current_move")
            {
                value.TryGetProperty("next_move_id", out JsonElement nextMove);
                result.Add(field.Name, Project(nextMove, field.Value));
            }
            else if (enemy && field.Name == "completed_move_flags" &&
                     value.TryGetProperty("ai", out JsonElement ai) && ai.ValueKind == JsonValueKind.Object)
            {
                result.Add(field.Name, Project(ai, field.Value));
            }
            else if (value.TryGetProperty(field.Name, out JsonElement item))
            {
                result.Add(field.Name, Project(item, field.Value, enemy: root && field.Name == "enemies"));
            }
        }
        return result;
    }
}
