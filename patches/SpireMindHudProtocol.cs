using System.Text.Json;
using System.Text.Json.Serialization;

namespace SpireMentor;

// The display DTO has no executable action, callback, or upstream SimBestAction.
internal sealed record SpireMindSuggestion(
    string DisplayKind, int? HandIndex, long? InstanceId, string? CardId, int? EnemyIndex,
    long? CombatId, int? OfferIndex, int? Slot, string? PotionId, int? Row, int? Col,
    double? PolicyProbability, string? ShopKind = null, string? ItemId = null, int? Price = null,
    long? DeckInstanceId = null)
{
    public bool IsValid(string? context, bool forced) =>
        (forced ? PolicyProbability == null : PolicyProbability is >= 0 and <= 1) &&
        ((EnemyIndex == null && CombatId == null) ||
         (context == "combat" && (DisplayKind is "card" or "potion") && EnemyIndex >= 0 && CombatId >= 0)) &&
        (context, DisplayKind) switch
        {
            ("combat", "card") => HandIndex >= 0 && InstanceId > 0 && !string.IsNullOrEmpty(CardId),
            ("combat", "potion") => Slot >= 0 && !string.IsNullOrEmpty(PotionId),
            ("combat", "end_turn") or ("card_reward", "skip") => true,
            ("card_reward", "reward_card") => OfferIndex >= 0 && !string.IsNullOrEmpty(CardId),
            ("map", "move") => Row >= 0 && Col >= 0,
            ("shop", "shop_leave") => true,
            ("shop", "shop_offer") => OfferIndex > 0 && InstanceId > 0 && Price is >= 0 and <= 100000 &&
                (ShopKind == "remove_card"
                    ? DeckInstanceId > 0 && ItemId == null
                    : ShopKind is "buy_card" or "buy_relic" or "buy_potion" &&
                      !string.IsNullOrEmpty(ItemId) && DeckInstanceId == null),
            ("shop_removal", "shop_remove_pick") => OfferIndex >= 0 && InstanceId > 0 &&
                !string.IsNullOrEmpty(CardId) && Price is >= 0 and <= 100000,
            ("rest_site", "rest_leave") => true,
            ("rest_site", "rest_option") => OfferIndex > 0 && InstanceId > 0 &&
                !string.IsNullOrEmpty(ItemId),
            ("rest_upgrade", "rest_upgrade_pick") => OfferIndex >= 0 && InstanceId > 0 &&
                !string.IsNullOrEmpty(CardId),
            ("combat_choice", "combat_choice_pick") => OfferIndex >= 0 && InstanceId > 0 &&
                !string.IsNullOrEmpty(CardId),
            ("combat_choice", "combat_choice_confirm") => OfferIndex == null && InstanceId == null && Slot == null,
            ("run_offer", "run_offer") => OfferIndex >= 0 && InstanceId > 0 && (Slot == null || Slot >= 0),
            ("event", "event_option") => OfferIndex >= 0 && InstanceId > 0 &&
                !string.IsNullOrEmpty(ItemId),
            _ => false,
        };
}

// No free-form markup, gameplay commands, policy scores or probability of victory.
internal sealed record SpireMindTurn(
    int Version, SpireMindSuggestion[] Steps, string Boundary, int? EnergySpent,
    int? EnergyLeft, int? PotionsUsed, int? Hp, int? Block, long? EnemyHp)
{
    internal bool Valid() =>
        Version == 1 && Steps is { Length: >= 1 and <= 8 } &&
        (Steps.Length >= 2 || Boundary == "victory") &&
        Boundary is "end_turn" or "victory" or "unknown" or "choice" or "prefix" or "unmapped" or "depth" &&
        Hp > 0 && Block >= 0 && EnergySpent >= 0 && EnergyLeft >= 0 && EnemyHp >= 0 &&
        Steps.All(s => s != null && s.IsValid("combat", true) &&
            (s.DisplayKind == "card" && s.Slot == null && s.PotionId == null ||
             s.DisplayKind == "potion" && s.HandIndex == null && s.InstanceId == null && s.CardId == null)) &&
        PotionsUsed == Steps.Count(s => s.DisplayKind == "potion");
}

internal sealed record SpireMindLine(string Ru, string En)
{
    private static bool Plain(string text) => text is { Length: > 0 and <= 80 } &&
        !text.Any(c => char.IsControl(c) || c is '[' or ']' or '\u2028' or '\u2029');
    internal bool Valid() => Plain(Ru) && Plain(En);
}

internal sealed record SpireMindStrategy(int Version, SpireMindLine Facts,
    SpireMindLine? Strength, SpireMindLine? Impact, SpireMindLine[] Tips)
{
    // Unknown fields, including commands hidden inside a malformed value,
    // invalidate the packet. Only errors in known display data are optional.
    internal static bool DisplayFieldsOnly(JsonElement value, bool root = true)
    {
        if (value.ValueKind == JsonValueKind.Array)
            return value.EnumerateArray().All(item => DisplayFieldsOnly(item, false));
        if (value.ValueKind != JsonValueKind.Object)
            return true;
        var seen = new HashSet<string>(StringComparer.Ordinal);
        foreach (var field in value.EnumerateObject())
        {
            bool known = root
                ? field.Name is "version" or "facts" or "strength" or "impact" or "tips"
                : field.Name is "ru" or "en";
            if (!known || !seen.Add(field.Name) || !DisplayFieldsOnly(field.Value, false))
                return false;
        }
        return true;
    }

    internal bool Valid() => Version == 1 && Facts?.Valid() == true &&
        Strength?.Valid() != false && Impact?.Valid() != false &&
        Tips is { Length: <= 3 } && Tips.All(t => t?.Valid() == true);
}

internal sealed record SpireMindHudPacket(
    string Action, int Version, string RequestId, long StateId, string Status,
    string? Context, SpireMindSuggestion[]? Suggestions, double? ReceiveToResultMs,
    double? ForwardMs, string? Reason, long? ReceivedQpc, SpireMindTurn? Plan = null,
    [property: JsonPropertyName("strategy")] JsonElement? StrategyPayload = null)
{
    internal SpireMindStrategy? Strategy { get; private init; }
    internal const int WireVersion = 1;
    private static readonly JsonSerializerOptions Wire = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
        UnmappedMemberHandling = JsonUnmappedMemberHandling.Disallow,
    };

    internal bool Matches(long generation, long expectedGeneration, string request, long state) =>
        generation > 0 && generation == expectedGeneration && RequestId == request && StateId == state;

    internal static bool IsVersion(JsonElement root) =>
        root.TryGetProperty("capabilities", out var caps) && caps.ValueKind == JsonValueKind.Object &&
        caps.TryGetProperty("spiremind_hud", out var v) && v.ValueKind == JsonValueKind.Number &&
        v.TryGetInt32(out int version) && version == WireVersion;

    // The reader in this build can route exactly three messages. In particular,
    // no restore, workbench, coach, or action frame reaches the stock dispatch.
    internal static string ReadOnlyVerb(JsonElement? root)
    {
        if (root is not { } json || json.ValueKind != JsonValueKind.Object ||
            !json.TryGetProperty("action", out var value) || value.ValueKind != JsonValueKind.String)
            return "";
        return value.GetString() switch
        {
            "ping" => "ping",
            "spiremind_hud" => "spiremind_hud",
            "advice" when SpireMindLease.OptedIn(json) &&
                json.TryGetProperty("advice", out var ack) && ack.ValueKind == JsonValueKind.Object &&
                ack.EnumerateObject().All(entry => entry.Name == "hand_back" &&
                    entry.Value.ValueKind == JsonValueKind.String) &&
                ack.TryGetProperty("hand_back", out _) => "advice",
            _ => "",
        };
    }

    internal static SpireMindHudPacket? Parse(JsonElement json)
    {
        try
        {
            if (json.ValueKind != JsonValueKind.Object ||
                json.EnumerateObject().Count(p => p.NameEquals("strategy")) > 1)
                return null;
            var packet = json.Deserialize<SpireMindHudPacket>(Wire);
            if (packet == null || packet.Action != "spiremind_hud" || packet.Version != WireVersion ||
                packet.StateId <= 0 || packet.RequestId is not { Length: > 1 and <= 21 } id || id[0] != 'a' ||
                !long.TryParse(id[1..], out long request) || request <= 0 || id != $"a{request}")
                return null;
            if (packet.StrategyPayload is { } payload)
            {
                if (packet.Status is not ("ok" or "forced") || !SpireMindStrategy.DisplayFieldsOnly(payload))
                    return null;
                SpireMindStrategy? view = null;
                try
                {
                    if (payload.Deserialize<SpireMindStrategy>(Wire) is { } decoded && decoded.Valid())
                        view = decoded;
                }
                catch (JsonException)
                {
                    // Keep the original highlight and continue validating the base packet.
                }
                packet = packet with { StrategyPayload = null, Strategy = view };
            }
            if (packet.Status == "plan")
                return packet.Context == "combat" && packet.Suggestions == null &&
                    packet.ReceivedQpc == null && packet.Plan?.Valid() == true ? packet : null;
            if (packet.Plan != null)
                return null;
            if (packet.Status == "clear")
                return packet.Suggestions == null ? packet : null;
            if (packet.Context is not ("combat" or "card_reward" or "map" or "shop" or "shop_removal" or
                "rest_site" or "rest_upgrade" or "event" or "combat_choice" or "run_offer") ||
                packet.ReceiveToResultMs is not >= 0 || packet.ForwardMs is < 0 ||
                packet.Suggestions == null || packet.ReceivedQpc is <= 0)
                return null;
            return packet.Status switch
            {
                "blocked" when packet.Suggestions.Length == 0 &&
                    packet.Reason is { Length: > 0 and <= 64 } => packet,
                "forced" when packet.Suggestions.Length == 1 &&
                    packet.Suggestions[0]?.IsValid(packet.Context, true) == true => packet,
                "ok" when packet.Suggestions.Length is >= 1 and <= 3 &&
                    packet.Suggestions.All(item => item?.IsValid(packet.Context, false) == true) => packet,
                _ => null,
            };
        }
        catch (JsonException)
        {
            return null;
        }
    }
}
