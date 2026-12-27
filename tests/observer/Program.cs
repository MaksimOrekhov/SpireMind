using System.Text.Json;
using SpireMentor;

static void Check(bool condition, string name)
{
    if (!condition)
        throw new InvalidOperationException(name);
}

static JsonElement Read(string json) => JsonSerializer.Deserialize<JsonElement>(json);

Check(SpireMindLease.OptedIn(Read("""{"capabilities":{"spiremind_lease":1}}""")), "explicit lease opt-in");
Check(!SpireMindLease.OptedIn(Read("""{"capabilities":{"spiremind_lease":2}}""")), "unknown protocol");
Check(!SpireMindLease.OptedIn(Read("""{"capabilities":{"spiremind_lease":"1"}}""")), "invalid protocol");
Check(!SpireMindLease.OptedIn(Read("""{"action":"ping"}""")), "ordinary heartbeat");
Check(SpireMindCurrent.ResolvedSingle(1, 1, true), "auto-committed discard");
Check(!SpireMindCurrent.ResolvedSingle(1, 1, false), "new or cancelled discard");
Check(!SpireMindCurrent.ResolvedSingle(2, 2, true), "partial Prepared+");
Check(!SpireMindCurrent.ResolvedSingle(0, 1, true), "optional choice");
var screen = new object();
var lease = new SpireMindLease(3, "a8", 20, 9, screen, "map:rows");
for (int i = 1; i <= 24; i++)
{
    var frame = Read(lease.Confirm(3, 9, screen, "map:rows") ?? throw new Exception("missing pulse"));
    Check(frame.GetProperty("type").GetString() == "spiremind_confirm", "message type");
    Check(frame.GetProperty("request_id").GetString() == "a8", "request identity");
    Check(frame.GetProperty("state_id").GetInt32() == 20, "state identity");
    Check(frame.GetProperty("lease_seq").GetInt32() == i, "monotonic sequence");
}
Check(lease.Confirm(4, 9, screen, "map:rows") is null, "connection changed");
Check(lease.Confirm(3, 10, screen, "map:rows") is null, "board changed");
Check(lease.Confirm(3, 9, new object(), "map:rows") is null, "screen replaced");
Check(lease.Confirm(3, 9, screen, "map:other") is null, "visible options changed");
Check(lease.Confirm(3, 9, null, null) is null, "screen closed or hidden");
var withdrawal = Read(lease.Withdraw());
Check(withdrawal.GetProperty("type").GetString() == "spiremind_withdraw", "withdrawal");
Check(withdrawal.GetProperty("state_id").GetInt32() == 20, "withdrawn identity");
Check(lease.Confirm(3, 9, screen, "map:rows") is null, "withdrawal cannot be revived");
var combat = new SpireMindLease(3, "a9", 21, 12, null, "combat_action");
Check(combat.Confirm(3, 12, null, "combat_action") is not null, "settled combat");
Check(combat.Confirm(3, 13, null, "combat_action") is null, "combat epoch changed with the screen still open");
Check(combat.Confirm(3, 12, null, null) is null, "combat actions disabled");
Console.WriteLine("Observer lease checks passed");

const string input = """
    {"type":"advice_request","state_id":42,"request_id":"a42","seed":"hidden",
     "rng":{"run_seed":17},"run_state":{"gold":5,"future_rewards":["hidden"]},
     "player":{"energy":3,"powers":[{"id":"CRIMSON_MANTLE","vars":{"SelfDamage":2,"rng":99}}]},
     "hand":[{"id":"BASH","combat_vars":{"return_if_played_round":2,"future_result":99}}],
     "draw_pile":{"count":2,"cards":[{"id":"BASH","uid":17,"stable_idx":1},{"id":"ANGER","uid":28,"stable_idx":2}],"pinned_top":[17]},
     "enemies":[{"id":"NIBBIT","next_move_id":"CURRENT","forecast":["hidden"],
                 "ai":{"performed":true,"forced_next":"hidden","log":["hidden"]},
                 "intents":[{"intent_type":"Attack","damage":5,"forecast":"hidden"}]}]}
    """;
var frameA = SpireMindCurrent.Combat(JsonSerializer.Deserialize<Dictionary<string, object>>(input)!);
var withCaps = JsonSerializer.Deserialize<Dictionary<string, object>>(input)!;
withCaps["capabilities"] = new { spiremind_plan = 1, future_data = 1 };
var projected = SpireMindCurrent.Combat(withCaps);
Check(projected["capabilities"]?["spiremind_plan"]?.GetValue<int>() == 1 &&
      projected["capabilities"]?["future_data"] == null &&
      SpireMindCurrent.Key(frameA) == SpireMindCurrent.Key(projected), "combat plan negotiation survives projection");
var frameB = SpireMindCurrent.Combat(JsonSerializer.Deserialize<Dictionary<string, object>>(
    input.Replace("hidden", "changed").Replace("a42", "a43").Replace(":42", ":43")
        .Replace("""{"id":"BASH","uid":17,"stable_idx":1},{"id":"ANGER","uid":28,"stable_idx":2}""",
                 """{"id":"ANGER","uid":111,"stable_idx":1},{"id":"BASH","uid":222,"stable_idx":2}"""))!);
Check(frameA["native_current"]!.GetValue<int>() == 1, "native contract version");
Check(frameA["enemies"]![0]!["current_move"]!.GetValue<string>() == "CURRENT", "current rolled move preserved");
Check(frameA["enemies"]![0]!["completed_move_flags"]!["performed"]!.GetValue<bool>(), "completed move flag preserved");
Check(frameA["player"]!["powers"]![0]!["vars"]!["SelfDamage"]!.GetValue<int>() == 2, "current counter preserved");
Check(frameA["hand"]![0]!["combat_vars"]!["return_if_played_round"]!.GetValue<int>() == 2, "current card parameter preserved");
var firstCard = new object();
var secondCard = new object();
Check(SpireMindCurrent.HandInstance(firstCard) == SpireMindCurrent.HandInstance(firstCard), "same card instance");
Check(SpireMindCurrent.HandInstance(firstCard) != SpireMindCurrent.HandInstance(secondCard), "different card instances");
Check(SpireMindCurrent.IsSettled(0), "empty play pile is settled");
Check(!SpireMindCurrent.IsSettled(1) && !SpireMindCurrent.IsSettled(null), "resolving or unobserved play pile cannot request or confirm advice");
string admitted = frameA.ToJsonString();
const string canonicalCombat = """
    {"type":"advice_request","state_id":42,"request_id":"a42","run_state":{"gold":5},"player":{"energy":3,"powers":[{"id":"CRIMSON_MANTLE","vars":{"SelfDamage":2}}]},"hand":[{"id":"BASH","combat_vars":{"return_if_played_round":2}}],"draw_pile":{"count":2,"cards":[{"id":"ANGER"},{"id":"BASH"}]},"enemies":[{"id":"NIBBIT","intents":[{"intent_type":"Attack","damage":5}],"current_move":"CURRENT","completed_move_flags":{"performed":true}}],"native_current":1}
    """;
Check(admitted == canonicalCombat, "streamed combat projection preserves canonical wire bytes");
var allchar = SpireMindCurrent.Combat(JsonSerializer.Deserialize<Dictionary<string, object>>("""
    {"type":"advice_request","state_id":43,"request_id":"a43",
     "run_state":{"character":"REGENT"},"player":{"stars":4,"next_stars":9,"energy_spent_this_turn":2,"finished_card_plays_this_combat":7,
      "future_energy_spent":99,"powers":[{"id":"VOID_FORM","vars":{"VoidFormCardsPlayedThisTurn":2,"future":3}}]},
     "hand":[{"id":"FALLING_STAR","star_cost":0,"persistent_star_cost":2}],
     "orbs":[{"id":"FROST_ORB","passive_value":2,"evoke_value":5},{"id":"LIGHTNING_ORB","passive_value":3,"evoke_value":8}],
     "orb_capacity":3,"enemies":[{"id":"GREMLIN_MERC","powers":[{"id":"THIEVERY","amount":20,"vars":{"Gold":7,"future":999}}]}],
     "pets":[{"id":"OSTY","hp":2,"max_hp":5,"block":1,"is_alive":true}],
     "draw_pile":{"cards":[{"id":"HIDDEN_DAGGERS","sly":true,"sly_this_turn":true,"future_result":99}]}}
    """)!);
Check(allchar["player"]!["stars"]!.GetValue<int>() == 4 && allchar["player"]!["next_stars"] is null, "only current stars");
Check(allchar["player"]!["energy_spent_this_turn"]!.GetValue<int>() == 2
    && allchar["player"]!["finished_card_plays_this_combat"]!.GetValue<int>() == 7
    && allchar["player"]!["future_energy_spent"] is null, "only card history totals");
Check(allchar["player"]!["powers"]![0]!["vars"]!["VoidFormCardsPlayedThisTurn"]!.GetValue<int>() == 2
    && allchar["player"]!["powers"]![0]!["vars"]!["future"] is null, "only current Void Form play tally");
Check(allchar["enemies"]![0]!["powers"]![0]!["vars"]!["Gold"]!.GetValue<int>() == 7
    && allchar["enemies"]![0]!["powers"]![0]!["vars"]!["future"] is null, "only gold already stolen");
Check(allchar["hand"]![0]!["persistent_star_cost"]!.GetValue<int>() == 2, "persistent star cost");
Check(allchar["orbs"]![0]!["id"]!.GetValue<string>() == "FROST_ORB" && allchar["orb_capacity"]!.GetValue<int>() == 3, "ordered orb belt");
Check(allchar["pets"]![0]!["max_hp"]!.GetValue<int>() == 5, "Osty current state");
Check(allchar["draw_pile"]!["cards"]![0]!["sly"]!.GetValue<bool>() && !allchar.ToJsonString().Contains("future_result"), "Sly without future draw metadata");
var swipeFrame = JsonSerializer.Deserialize<Dictionary<string, object>>("""
    {"enemies":[{"id":"THIEVING_HOPPER","stolen_cards":[{
      "id":"STRIKE_SILENT","upgraded":true,"future_target":2,
      "deck_version":{"id":"STRIKE_SILENT","upgrade_level":0,"upgraded":false,
                      "enchantment":"SHARP","enchantment_amount":2,"rng":173,"draw_index":3}}]}]}
    """)!;
var swipe = SpireMindCurrent.Combat(swipeFrame);
var stolen = swipe["enemies"]![0]!["stolen_cards"]![0]!;
Check(stolen["upgraded"]!.GetValue<bool>() && !stolen["deck_version"]!["upgraded"]!.GetValue<bool>()
    && stolen["deck_version"]!["enchantment_amount"]!.GetValue<int>() == 2, "held copy and its permanent deck version are distinct");
Check(stolen["future_target"] is null && stolen["deck_version"]!["rng"] is null
    && stolen["deck_version"]!["draw_index"] is null, "stolen card projection excludes nested hidden fields");
string swipeKey = SpireMindCurrent.Key(swipe);
swipe["enemies"]![0]!["stolen_cards"]!.AsArray().Clear();
Check(SpireMindCurrent.Key(swipe) != swipeKey, "a change in held cards retires the recommendation");
foreach (string forbidden in new[] { "hidden", "rng", "uid", "stable_idx", "pinned_top", "future_result", "forced_next", "forecast" })
    Check(!admitted.Contains(forbidden), $"native frame excludes {forbidden}");
string key = SpireMindCurrent.Key(frameA);
var escaped = (System.Text.Json.Nodes.JsonObject)frameA.DeepClone();
escaped["act_name"] = "Карта <&>";
escaped["room_type"] = null;
var withoutCorrelation = (System.Text.Json.Nodes.JsonObject)escaped.DeepClone();
foreach (string field in new[] { "state_id", "request_id", "capabilities" })
    withoutCorrelation.Remove(field);
string referenceHash = Convert.ToHexString(System.Security.Cryptography.SHA256.HashData(
    System.Text.Encoding.UTF8.GetBytes(withoutCorrelation.ToJsonString())));
Check(SpireMindCurrent.Key(escaped) == referenceHash, "streamed key matches canonical JSON with escaping and nulls");
Check(escaped["request_id"]!.GetValue<string>() == "a42", "key does not mutate producer frame");
Check(SpireMindCurrent.Key(frameB) == key, "future changes and new correlation do not alter confirmation");
var nativeLease = new SpireMindLease(4, "a42", 42, 18, null, key);
for (int i = 0; i < 22; i++)
    Check(nativeLease.Confirm(4, 18, null, SpireMindCurrent.Key(frameB)) is not null, "unchanged native combat pulse");
frameB["player"]!["powers"]![0]!["vars"]!["SelfDamage"] = 3;
Check(nativeLease.Confirm(4, 18, null, SpireMindCurrent.Key(frameB)) is null, "changed current counter invalidates advice");
Console.WriteLine("Native current-state producer checks passed");

var mapNodes = new List<Dictionary<string, object?>>
{
    new() { ["index"] = 0, ["row"] = 4, ["col"] = 2, ["type"] = "Monster" },
    new() { ["index"] = 1, ["row"] = 4, ["col"] = 3, ["type"] = "Elite" },
};
var mapWitness = new Dictionary<string, object> { ["floor"] = 4, ["nodes"] = mapNodes };
var fullMap = new Dictionary<string, object>(mapWitness)
{
    ["map"] = new object(),
    ["run_state"] = new object(),
    ["state_id"] = 12L,
};
const string mapSignature = "map:4:2,4|3,4";
string? mapKey = SpireMindCurrent.ScreenKey("map_select", mapSignature, fullMap);
Check(mapKey != null && SpireMindCurrent.ScreenKey("map_select", mapSignature, mapWitness) == mapKey,
    "map probe and full inference request use the same confirmation key");
mapNodes[1]["type"] = "RestSite";
Check(SpireMindCurrent.ScreenKey("map_select", mapSignature, mapWitness) != mapKey,
    "map probe retires advice when a visible destination changes");
Check(SpireMindCurrent.ScreenKey("map_select", mapSignature, new()) is null,
    "map probe remains fail-closed without visible choices");

var shopSlot = new Dictionary<string, object?>
{
    ["index"] = 1, ["kind"] = "buy_card", ["id"] = "BASH", ["price"] = 36,
    ["instance_id"] = 9L, ["stocked"] = true, ["enabled"] = true,
};
var shopState = new Dictionary<string, object>
{
    ["shop_slots"] = new[] { shopSlot },
    ["removal_cards"] = Array.Empty<object>(),
    ["shop_gold"] = 70,
};
string shopKey = SpireMindCurrent.ShopKey("shop", shopState);
var shopLease = new SpireMindLease(4, "a42", 42, 18, null, shopKey);
Check(shopLease.Confirm(4, 18, null, SpireMindCurrent.ScreenKey("shop", shopKey, shopState)) != null,
    "unchanged merchant can renew its lease");
foreach ((string field, object changed) in new[] {
    ("price", (object)37), ("stocked", false), ("enabled", false), ("instance_id", 10L), ("id", "ANGER"),
})
{
    object? previous = shopSlot[field];
    shopSlot[field] = changed;
    Check(SpireMindCurrent.ShopKey("shop", shopState) != shopKey, $"merchant invalidates on {field}");
    shopSlot[field] = previous;
}
shopState["shop_gold"] = 34;
Check(SpireMindCurrent.ShopKey("shop", shopState) != shopKey, "merchant invalidates on gold");
Check(SpireMindCurrent.ScreenKey("shop", shopKey, new()) == null, "closed merchant cannot confirm");
Check(SpireMindCurrent.ShopKey("shop_removal", shopState) != shopKey, "removal has its own lease");

var restOption = new Dictionary<string, object?>
{
    ["index"] = 1, ["option_index"] = 0, ["id"] = "HEAL", ["instance_id"] = 120L,
};
var restState = new Dictionary<string, object>
{
    ["rest_options"] = new[] { restOption },
    ["rest_cards"] = Array.Empty<object>(),
    ["rest_taken"] = Array.Empty<string>(),
    ["rest_can_leave"] = false,
};
string restKey = SpireMindCurrent.RestKey("rest_site", restState);
var restLease = new SpireMindLease(4, "a43", 43, 19, null, restKey);
Check(restLease.Confirm(4, 19, null, SpireMindCurrent.ScreenKey("rest_site", restKey, restState)) != null,
    "unchanged campfire can renew its lease");
restState["rest_taken"] = new[] { "HEAL" };
Check(SpireMindCurrent.RestKey("rest_site", restState) != restKey, "healing retires the old campfire suggestion");
restState["rest_taken"] = Array.Empty<string>();
restState["rest_can_leave"] = true;
Check(SpireMindCurrent.RestKey("rest_site", restState) != restKey, "proceed changes the campfire position");
Check(SpireMindCurrent.ScreenKey("rest_upgrade", restKey, new()) is null, "closed upgrade grid cannot confirm");
var combatChoiceScreen = new Dictionary<string, object> { ["cards"] = new[] { 12, 16 }, ["current"] = new { Energy = 1 } };
bool Mittens(string source = "TOASTY_MITTENS", string kind = "relic", string prompt = "TO_EXHAUST",
    int min = 1, int max = 1, bool cancel = false) =>
    SpireMindCurrent.MittensPrompt("FromHand", "TO_EXHAUST", source, kind, false, prompt, min, max, cancel);
Check(Mittens() && !Mittens("BURNING_PACT") && !Mittens(kind: "card") && !Mittens(prompt: "TO_DISCARD")
    && !Mittens(min: 0) && !Mittens(max: 2) && !Mittens(cancel: true), "Mittens needs its own mandatory exhaust prompt");
Check(SpireMindCurrent.CombatChoiceKey(0, combatChoiceScreen, "first") !=
    SpireMindCurrent.CombatChoiceKey(0, combatChoiceScreen, "second"), "turn-start board changes retire the pick");
string combatChoiceKey = SpireMindCurrent.CombatChoiceKey(100, combatChoiceScreen);
Check(SpireMindCurrent.ScreenKey("combat_choice", combatChoiceKey, combatChoiceScreen) == combatChoiceKey,
    "combat choice confirms only the witnessed position");
Check(combatChoiceKey != SpireMindCurrent.CombatChoiceKey(101, combatChoiceScreen),
    "an identical offer from a new play retires the old choice");
foreach (var field in new[] { "selected", "source", "can_confirm", "choice_screen", "max_select", "min_select" })
{
    combatChoiceScreen[field] = 1;
    Check(combatChoiceKey != SpireMindCurrent.CombatChoiceKey(100, combatChoiceScreen), "stale " + field);
    combatChoiceScreen.Remove(field);
}
combatChoiceScreen["cards"] = new[] { 16 };
Check(combatChoiceKey != SpireMindCurrent.CombatChoiceKey(100, combatChoiceScreen), "a changed offer retires the old choice");
Check(SpireMindCurrent.ScreenKey("combat_choice", combatChoiceKey, new()) is null, "closed combat choice cannot confirm");
var rewardOffer = new Dictionary<string, object> { ["offer_kind"] = "relic", ["offer_source"] = "boss",
    ["run_offers"] = new[] { 21, 22, 23 } };
var grantPick = new Dictionary<string, object> { ["instance_id"] = 23, ["picked"] = false };
var grantScreen = new Dictionary<string, object> { ["offer_kind"] = "gorge",
    ["offer_source"] = "ROOM_FULL_OF_CHEESE", ["run_offers"] = new[] { grantPick } };
string beforeGrant = SpireMindCurrent.RunOfferKey(grantScreen, new { Floor = 14 });
grantPick["picked"] = true;
Check(beforeGrant != SpireMindCurrent.RunOfferKey(grantScreen, new { Floor = 14 }),
    "choosing a grant card invalidates the first recommendation even before the deck changes");
combatChoiceScreen["source"] = new { kind = "potion", id = "TOUCH_OF_INSANITY", slot = 1 };
var pendingPotionKey = SpireMindCurrent.CombatChoiceKey(100, combatChoiceScreen);
combatChoiceScreen["source"] = new { kind = "potion", id = "TOUCH_OF_INSANITY", slot = 0 };
Check(pendingPotionKey != SpireMindCurrent.CombatChoiceKey(100, combatChoiceScreen),
    "a different potion slot must retire the hand highlight");
string runOfferKey = SpireMindCurrent.RunOfferKey(rewardOffer, new { Floor = 14 });
Check(SpireMindCurrent.ScreenKey("run_offer", runOfferKey, rewardOffer) == runOfferKey,
    "native offer can confirm by witness");
rewardOffer["ancient_id"] = "DARV";
string darvKey = SpireMindCurrent.RunOfferKey(rewardOffer, new { Floor = 14 });
rewardOffer["ancient_id"] = "PAEL";
Check(SpireMindCurrent.RunOfferKey(rewardOffer, new { Floor = 14 }) != darvKey,
    "Ancient identity invalidates the previous HUD lease");
rewardOffer.Remove("ancient_id");
rewardOffer["run_offers"] = new[] { 22, 21, 23 };
Check(SpireMindCurrent.RunOfferKey(rewardOffer, new { Floor = 14 }) != runOfferKey,
    "offer order change invalidates the native offer");
Check(SpireMindCurrent.ScreenKey("run_offer", runOfferKey, new()) is null, "closed native offer cannot confirm");

var eventState = new Dictionary<string, object>
{
    ["event_id"] = "THE_LANTERN_KEY",
    ["event_page"] = "INITIAL",
    ["event_options"] = new[] { new { Gold = 100 } },
    ["event_trail"] = Array.Empty<string>(),
};
string eventKey = SpireMindCurrent.EventKey(eventState, new { Gold = 70 });
var eventLease = new SpireMindLease(4, "a44", 44, 20, null, eventKey);
Check(eventLease.Confirm(4, 20, null, SpireMindCurrent.ScreenKey("event", eventKey, eventState)) != null,
    "unchanged event can renew its lease");
Check(eventLease.Confirm(5, 20, null, eventKey) is null, "event reconnect invalidates");
Check(eventLease.Confirm(4, 20, null, SpireMindCurrent.EventKey(eventState, new { Gold = 69 })) is null,
    "event resources invalidate");
var originalOptions = eventState["event_options"];
eventState["event_options"] = new[] { new { Gold = 101 } };
Check(eventLease.Confirm(4, 20, null, SpireMindCurrent.EventKey(eventState, new { Gold = 70 })) is null,
    "changed event cost invalidates");
eventState["event_options"] = originalOptions;
Check(SpireMindCurrent.EventKey(eventState, new { Buttons = new ulong[] { 11, 12 } }) !=
    SpireMindCurrent.EventKey(eventState, new { Buttons = new ulong[] { 11, 13 } }),
    "replaced event button invalidates even with identical text");
eventState["event_page"] = "KEEP_THE_KEY";
Check(SpireMindCurrent.EventKey(eventState, new { Gold = 70 }) != eventKey, "event page retires old advice");
Check(SpireMindCurrent.ScreenKey("event", eventKey, new()) is null, "closed event cannot confirm");

const string hud = """
    {"action":"spiremind_hud","version":1,"request_id":"a4","state_id":11,"status":"ok",
     "context":"combat","receive_to_result_ms":35,"forward_ms":8,
     "suggestions":[{"display_kind":"card","hand_index":0,"instance_id":10,"card_id":"BASH",
                     "enemy_index":1,"combat_id":3,"policy_probability":0.8},
                    {"display_kind":"end_turn","policy_probability":0.2}]}
    """;
var result = SpireMindHudPacket.Parse(Read(hud)) ?? throw new Exception("missing HUD result");
const string plan = """
    {"action":"spiremind_hud","version":1,"request_id":"a4","state_id":11,"status":"plan","context":"combat",
     "plan":{"version":1,"boundary":"end_turn","energy_spent":1,"energy_left":0,"potions_used":1,
       "hp":54,"block":8,"enemy_hp":12,"steps":[
       {"display_kind":"card","hand_index":0,"instance_id":10,"card_id":"BASH","enemy_index":1,"combat_id":3},
       {"display_kind":"potion","slot":2,"potion_id":"WEAK_POTION","enemy_index":1,"combat_id":3}]}}
    """;
var lethal = plan.Replace("end_turn", "victory").Replace("\"enemy_hp\":12", "\"enemy_hp\":0,\"lethal\":true,\"hp_loss\":0");
Check(SpireMindHudPacket.Parse(Read(lethal))?.Plan?.Lethal == true, "lethal packet");
foreach (var malformed in new[] { lethal.Replace("victory", "unknown"), lethal.Replace("hp_loss", "missing"),
        lethal.Replace("\"hp_loss\":0", "\"hp_loss\":-1"), lethal.Replace("\"enemy_hp\":0", "\"enemy_hp\":1") })
    Check(SpireMindHudPacket.Parse(Read(malformed)) == null, "unproven victory");
var preview = SpireMindHudPacket.Parse(Read(plan)) ?? throw new Exception("plan was dropped");
Check(preview.Suggestions == null && preview.Plan?.Steps.Length == 2 &&
      preview.Matches(7, 7, "a4", 11) && !preview.Matches(7, 8, "a4", 11) &&
      !preview.Matches(7, 7, "a5", 11) && !preview.Matches(7, 7, "a4", 12), "plan scoped to request");
foreach (var bad in new[] {
    plan.Replace("end_turn", "execute"),
    plan.Replace("\"hp\":54,", ""),
    plan.Replace("\"instance_id\":10,", ""),
    plan.Replace("\"slot\":2,", ""),
    plan.Replace("\"combat_id\":3", "\"combat_id\":null"),
    plan.Replace("\"potions_used\":1", "\"potions_used\":0"),
    plan.Replace("\"version\":1", "\"version\":2"),
    plan.Replace("\"plan\":", "\"takeover\":true,\"plan\":"),
    plan.Replace("\"status\":\"plan\"", "\"status\":\"clear\""),
    plan.Replace("\"display_kind\":\"card\"", "\"display_kind\":\"card\",\"policy_probability\":0.4")
})
    Check(SpireMindHudPacket.Parse(Read(bad)) == null, "reject malformed or actionable plan");
Check(result.Matches(7, 7, "a4", 11), "HUD result is correlated");
Check(!result.Matches(7, 8, "a4", 11), "old connection discarded");
Check(!result.Matches(7, 7, "a5", 12), "old state discarded");
Check(SpireMindHudPacket.Parse(Read(hud.Replace("\"instance_id\":10,", ""))) is null, "card identity required");
Check(SpireMindHudPacket.Parse(Read(hud.Replace("\"combat_id\":3,", ""))) is null, "target identity required");
Check(SpireMindHudPacket.Parse(Read(hud.Replace("0.8", "1.8"))) is null, "policy probability range");
Check(SpireMindHudPacket.Parse(Read(hud.Replace("\"version\":1", "\"version\":2"))) is null, "unknown HUD version");

foreach ((string context, string item) in new[]
{
    ("combat", """{"display_kind":"potion","slot":2,"potion_id":"BLOCK_POTION"}"""),
    ("combat", """{"display_kind":"end_turn"}"""),
    ("map", """{"display_kind":"move","row":3,"col":2}"""),
    ("card_reward", """{"display_kind":"reward_card","offer_index":1,"card_id":"BASH"}"""),
    ("card_reward", """{"display_kind":"skip"}"""),
    ("shop", """{"display_kind":"shop_leave"}"""),
    ("shop", """{"display_kind":"shop_offer","offer_index":1,"instance_id":9,"shop_kind":"buy_card","item_id":"BASH","price":36}"""),
    ("shop", """{"display_kind":"shop_offer","offer_index":4,"instance_id":12,"shop_kind":"remove_card","deck_instance_id":88,"price":75}"""),
    ("shop_removal", """{"display_kind":"shop_remove_pick","offer_index":0,"instance_id":88,"card_id":"BASH","price":75}"""),
    ("rest_site", """{"display_kind":"rest_option","offer_index":1,"instance_id":120,"item_id":"HEAL"}"""),
    ("rest_site", """{"display_kind":"rest_leave"}"""),
    ("rest_upgrade", """{"display_kind":"rest_upgrade_pick","offer_index":1,"instance_id":13,"card_id":"BASH"}"""),
    ("combat_choice", """{"display_kind":"combat_choice_pick","offer_index":1,"instance_id":13,"card_id":"BASH"}"""),
    ("combat_choice", """{"display_kind":"combat_choice_confirm"}"""),
    ("run_offer", """{"display_kind":"run_offer","offer_index":1,"instance_id":22,"item_id":"ANCHOR"}"""),
    ("event", """{"display_kind":"event_option","offer_index":0,"instance_id":12,"item_id":"THE_LANTERN_KEY.pages.KEEP_THE_KEY.options.FIGHT"}"""),
})
{
    var forced = Read($$"""
        {"action":"spiremind_hud","version":1,"request_id":"a5","state_id":12,"status":"forced",
         "context":"{{context}}","receive_to_result_ms":4,"suggestions":[{{item}}]}
        """);
    Check(SpireMindHudPacket.Parse(forced)?.Suggestions?[0].PolicyProbability is null &&
          SpireMindHudPacket.Parse(forced) is not null, "unscored forced HUD option");
}
Check(SpireMindHudPacket.ReadOnlyVerb(Read(hud)) == "spiremind_hud", "display route");
Check(SpireMindHudPacket.ReadOnlyVerb(Read("""{"action":"ping"}""")) == "ping", "heartbeat route");
Check(SpireMindHudPacket.ReadOnlyVerb(Read("""
    {"action":"advice","capabilities":{"spiremind_lease":1,"spiremind_hud":1},
     "advice":{"hand_back":"SpireMind read-only"}}
    """)) == "advice", "observer ACK route");
Check(SpireMindHudPacket.ReadOnlyVerb(Read("""
    {"action":"advice","capabilities":{"spiremind_lease":1},"advice":{"hand_back":"x","best":{"action":"play"}}}
    """)) == "", "legacy executable advice is rejected");
foreach (string verb in new[] { "restore", "rewind", "snapshot_restore", "combat_undo", "coach", "play",
                               "choose", "potion", "end_turn", "autoplay", "autopilot", "autobattle", "restart",
                               "buy_card", "buy_relic", "buy_potion", "remove_card", "leave_shop", "open_inventory",
                               "rest_option", "smith_card", "rest_leave", "upgrade_deck_card", "confirm_deck_selection",
                               "event_choice", "event_option" })
    Check(SpireMindHudPacket.ReadOnlyVerb(Read($$"""{"action":"{{verb}}"}""")) == "", $"read-only route blocks {verb}");
var clear = SpireMindHudPacket.Parse(Read("""
    {"action":"spiremind_hud","version":1,"request_id":"a4","state_id":11,"status":"clear"}
    """)) ?? throw new Exception("missing clear");
Check(!clear.Matches(7, 7, "a5", 12), "late clear cannot affect next result");
Console.WriteLine("HUD message and read-only route checks passed");

// Optional cross-language replay of display-only JSONL produced on loopback.
if (args is ["--plans", string path])
{
    int accepted = 0;
    foreach (string line in File.ReadLines(path))
    {
        var frame = Read(line);
        Check(SpireMindHudPacket.ReadOnlyVerb(frame) == "spiremind_hud" &&
            SpireMindHudPacket.Parse(frame) is { Status: "plan", Plan: not null },
            "Rust plan rejected by the C# contract");
        ++accepted;
    }
    Check(accepted > 0, "empty plan file");
    Console.WriteLine($"Parsed {accepted} simulator preview packets");
}
