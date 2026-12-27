using Godot;
using MegaCrit.Sts2.Core.AutoSlay.Helpers;
using MegaCrit.Sts2.Core.Combat;
using MegaCrit.Sts2.Core.Context;
using MegaCrit.Sts2.Core.Entities.Cards;
using MegaCrit.Sts2.Core.Entities.Creatures;
using MegaCrit.Sts2.Core.Entities.Players;
using MegaCrit.Sts2.Core.Helpers;
using MegaCrit.Sts2.Core.Nodes.Cards.Holders;
using MegaCrit.Sts2.Core.Nodes.Combat;
using MegaCrit.Sts2.Core.Nodes.Rooms;
using MegaCrit.Sts2.Core.Nodes.Screens.Map;
using MegaCrit.Sts2.Core.Runs;
using System.Globalization;
using Stopwatch = System.Diagnostics.Stopwatch;

namespace SpireMentor;

internal sealed partial class SimAdvisor
{
    private sealed record HudDelivery(long Connection, SpireMindHudPacket Packet);
    private HudDelivery? _hudPending;
    private HudDelivery? _hudCurrent;
    private HudDelivery? _planPending;
    private SpireMindTurn? _preview;
    private SpireMindLease? _hudLease;
    private ulong _hudConfirmedAt;
    private bool _hudHidden;
    private bool _hudDirty = true;
    private bool _hudConnected;
    private HudDelivery? _hudAwaitingDraw;
    private HudDelivery? _hudMeasuredDraw;
    private HudDelivery? _lethalAwaitingDraw;
    private HudDelivery? _lethalMeasured;
    private HudFrameSample? _hudFrameSample;
    private Control? _hudGridNode;

    private sealed class HudFrameSample(HudDelivery delivery, bool hidden)
    {
        public HudDelivery Delivery { get; } = delivery;
        public bool Hidden { get; } = hidden;
        public long Started = Stopwatch.GetTimestamp();
        public long Last;
        public readonly List<double> Intervals = new(480);
    }

    // Socket thread: one immutable frame, no nodes, game models or main-thread work queue.
    internal void ReceiveSpireMindHud(long connection, SpireMindHudPacket packet)
    {
        var delivery = new HudDelivery(connection, packet);
        // Keep the baseline mailbox intact even if both arrive before a frame.
        if (packet.Status == "plan")
        {
            Interlocked.Exchange(ref _planPending, delivery);
            return;
        }
        while (true)
        {
            HudDelivery? old = Volatile.Read(ref _hudPending);
            if (old != null && (old.Connection > connection ||
                old.Connection == connection && (old.Packet.StateId > packet.StateId ||
                    old.Packet.StateId == packet.StateId && old.Packet.Status == "clear")))
                return;
            if (Interlocked.CompareExchange(ref _hudPending, delivery, old) == old)
                return;
        }
    }

    internal void ToggleSpireMindHud()
    {
        _hudHidden = !_hudHidden;
        _hudDirty = true;
        SimHud.Instance.ClearSpireMindHud();
        _hudFrameSample = _hudCurrent is { Packet.Status: "ok" or "forced" } current
            ? new HudFrameSample(current, _hudHidden) : null;
    }

    private void RetireSpireMindHud()
    {
        _hudLease = null;
        _preview = null;
        Interlocked.Exchange(ref _planPending, null);
        _hudCurrent = null;
        _hudAwaitingDraw = null;
        _hudMeasuredDraw = null;
        _hudFrameSample = null;
        _hudGridNode = null;
        _hudDirty = true;
        SimHud.Instance.ClearSpireMindHud();
    }

    private void ConfirmSpireMindHud(SimScreenDecision? screen)
    {
        _hudConfirmedAt = Time.GetTicksMsec();
        if (_hudCurrent?.Packet is not { Context: "shop_removal" or "rest_upgrade" or "combat_choice" or "run_offer",
                Suggestions.Length: > 0 } packet || screen == null ||
            packet.Suggestions[0].OfferIndex is not int index || index >= screen.OptionNodes.Count)
            return;
        Control? node = screen.OptionNodes[index];
        if (ReferenceEquals(node, _hudGridNode))
            return;
        _hudGridNode = node;
        _hudDirty = true;
    }

    private void TickSpireMindHud()
    {
        try
        {
            var bridge = BridgeServer.Instance;
            long connection = bridge.ClientGeneration;
            bool connected = connection != 0;
            if (connected != _hudConnected)
            {
                _hudConnected = connected;
                _hudDirty = true;
            }
            var pending = Volatile.Read(ref _hudPending) != null
                ? Interlocked.Exchange(ref _hudPending, null)
                : null;
            if (pending != null && HudMatches(pending, connection))
            {
                if (pending.Packet.Status == "clear")
                    RetireSpireMindHud();
                else
                {
                    _preview = null;
                    _hudCurrent = pending;
                    _hudDirty = true;
                }
            }
            bool append = false;
            if (Volatile.Read(ref _planPending) != null &&
                Interlocked.Exchange(ref _planPending, null) is { } preview &&
                _preview == null && _hudCurrent is { Packet.Context: "combat", Packet.Status: "ok" or "forced" } baseline &&
                HudMatches(baseline, connection) && HudMatches(preview, connection))
            {
                _preview = preview.Packet.Plan;
                append = true;
            }
            if (!_hudDirty && _hudCurrent == null)
                return;
            if (_hudHidden)
                return;
            RunState? run = RunManager.Instance.DebugOnlyGetState();
            Player? player = LocalContext.GetMe(run);
            if (run == null || player == null || SimMp.PlayerCount != 1 ||
                SimRuntime.Mode != SimMode.Advisor || Engine.GetMainLoop() is not SceneTree { Paused: false })
            {
                SimHud.Instance.ClearSpireMindHud();
                _hudDirty = true;
                return;
            }
            if (_hudCurrent is { } delivery)
            {
                if (!HudMatches(delivery, connection) || !connected ||
                    Time.GetTicksMsec() - _hudConfirmedAt >= 1500 ||
                    !SpireMindSurfaceActive(delivery.Packet.Context))
                {
                    _hudCurrent = null;
                    _hudDirty = true;
                }
                else if (_hudDirty || append)
                {
                    SimScreenDecision? decision = SimScreenAdvice.Describe(mapWitnessOnly: true);
                    object? screen = decision?.Screen;
                    string? key = decision != null ? ObserverKey(decision) : CurrentCombatObserverKey();
                    if (_hudLease!.DisplayMatches(connection, _positionEpoch, screen, key) &&
                        (!_hudDirty || SimHud.Instance.DrawSpireMindHud(delivery.Packet, player, decision)))
                    {
                        if (_preview != null && decision == null &&
                            SimHud.Instance.AppendSpireMindPlan(_preview, player) &&
                            !ReferenceEquals(delivery, _lethalMeasured))
                            _lethalAwaitingDraw = delivery;
                        if (!_hudDirty)
                            return;
                        _hudDirty = false;
                        if (delivery.Packet.ReceivedQpc != null && !ReferenceEquals(delivery, _hudMeasuredDraw))
                            _hudAwaitingDraw = delivery;
                        return;
                    }
                    _hudCurrent = null;
                    _hudDirty = true;
                }
                else
                {
                    return;
                }
            }
            if (_hudDirty)
            {
                SimHud.Instance.ShowSpireMindStatus(connected);
                _hudDirty = false;
            }
        }
        catch (Exception ex)
        {
            RetireSpireMindHud();
            Logger.Log($"[SpireMind] HUD frame discarded: {ex.Message}");
        }
    }

    // Godot signals this after updating all viewports, not when the Label is queued.
    private void RecordSpireMindDraw()
    {
        if (_lethalAwaitingDraw is { } proof)
        {
            _lethalAwaitingDraw = null;
            if (!_hudHidden && !_hudDirty && _preview is { Lethal: true } && ReferenceEquals(proof, _hudCurrent))
            {
                _lethalMeasured = proof;
                Logger.Log($"[SpireMind] lethal_drawn state={proof.Packet.StateId}");
            }
        }
        if (_hudAwaitingDraw == null && _hudFrameSample == null)
            return;
        long now = Stopwatch.GetTimestamp();
        if (_hudAwaitingDraw is { } draw)
        {
            _hudAwaitingDraw = null;
            if (!_hudHidden && ReferenceEquals(draw, _hudCurrent) &&
                draw.Packet.ReceivedQpc is long start && now >= start)
            {
                _hudMeasuredDraw = draw;
                double latency = (now - start) * 1000.0 / Stopwatch.Frequency;
                Logger.Log(FormattableString.Invariant(
                    $"[SpireMind] hud_drawn state={draw.Packet.StateId} context={draw.Packet.Context} receive_to_render_ms={latency:F3}"));
            }
        }
        if (_hudFrameSample is not { } sample)
            return;
        if (!ReferenceEquals(sample.Delivery, _hudCurrent) || sample.Hidden != _hudHidden)
        {
            _hudFrameSample = null;
            return;
        }
        if (!DisplayServer.WindowIsFocused())
        {
            _hudFrameSample = null;
            Logger.Log("[SpireMind] HUD frame sample excluded after focus loss.");
            return;
        }
        if (sample.Last != 0)
            sample.Intervals.Add((now - sample.Last) * 1000.0 / Stopwatch.Frequency);
        sample.Last = now;
        if (now - sample.Started < 5 * Stopwatch.Frequency && sample.Intervals.Count < 2400)
            return;
        _hudFrameSample = null;
        if (sample.Intervals.Count < 10)
            return;
        double fps = 1000.0 / sample.Intervals.Average();
        sample.Intervals.Sort();
        double p95 = sample.Intervals[(int)Math.Ceiling(sample.Intervals.Count * 0.95) - 1];
        Logger.Log(FormattableString.Invariant(
            $"[SpireMind] hud_frame_sample state={sample.Delivery.Packet.StateId} visibility={(sample.Hidden ? "hidden" : "shown")} frames={sample.Intervals.Count} fps={fps:F2} p95_ms={p95:F3}"));
    }

    private bool HudMatches(HudDelivery delivery, long connection) =>
        _hudLease is { } lease && ReferenceEquals(lease, _observerLease) && lease.Connection == connection &&
        delivery.Packet.Matches(delivery.Connection, connection, lease.RequestId, lease.StateId);

    private bool SpireMindSurfaceActive(string? context) => context switch
    {
        "combat" => !SimRoomNodes.MapOpen() && !SimRoomNodes.OverlayUp() &&
            NPlayerHand.Instance?.CurrentMode is not (NPlayerHand.Mode.UpgradeSelect or NPlayerHand.Mode.SimpleSelect) &&
            CombatManager.Instance.IsInProgress && !CombatManager.Instance.PlayerActionsDisabled,
        "map" => _hudLease?.Screen is NMapScreen { IsOpen: true, IsTravelEnabled: true, IsTraveling: false } map &&
            GodotObject.IsInstanceValid(map) && map.IsVisibleInTree(),
        "card_reward" => !SimRoomNodes.MapOpen() && _hudLease?.Screen is CanvasItem reward &&
            GodotObject.IsInstanceValid(reward) && reward.IsVisibleInTree() &&
            SimScreenAdvice.SpireMindRewardIsTop(reward),
        "shop" => !SimRoomNodes.MapOpen() && !SimRoomNodes.OverlayUp() &&
            _hudLease?.Screen is NMerchantRoom room && GodotObject.IsInstanceValid(room) &&
            room.IsVisibleInTree() && room.Inventory.IsOpen,
        "shop_removal" or "rest_upgrade" => !SimRoomNodes.MapOpen() && _hudLease?.Screen is CanvasItem removal &&
            GodotObject.IsInstanceValid(removal) && removal.IsVisibleInTree() &&
            SimScreenAdvice.SpireMindRewardIsTop(removal),
        "combat_choice" => !SimRoomNodes.MapOpen() && (_hudLease?.Screen switch
        {
            NPlayerHand hand => !SimRoomNodes.OverlayUp() && SimScreenAdvice.IsSpireMindCombatChoiceActive(hand),
            CanvasItem grid => GodotObject.IsInstanceValid(grid) && grid.IsVisibleInTree() &&
                SimScreenAdvice.SpireMindRewardIsTop(grid) && SpireMindCombatChoicePlay.Current() != null,
            _ => false,
        }),
        "rest_site" => !SimRoomNodes.MapOpen() && !SimRoomNodes.OverlayUp() &&
            _hudLease?.Screen is NRestSiteRoom rest && GodotObject.IsInstanceValid(rest) &&
            rest.IsVisibleInTree(),
        "event" => !SimRoomNodes.MapOpen() && !SimRoomNodes.OverlayUp() &&
            _hudLease?.Screen is NEventRoom ev && GodotObject.IsInstanceValid(ev) &&
            ev.IsVisibleInTree(),
        "run_offer" => !SimRoomNodes.MapOpen() && _hudLease?.Screen is CanvasItem offer &&
            GodotObject.IsInstanceValid(offer) && offer.IsVisibleInTree() &&
            (offer is NEventRoom or MegaCrit.Sts2.Core.Nodes.Rooms.NTreasureRoom ? !SimRoomNodes.OverlayUp() : SimScreenAdvice.SpireMindRewardIsTop(offer)),
        _ => false,
    };
}

internal sealed partial class SimHud
{
    private bool _spireMindPainted;
    private readonly List<Label> _spireMindLines = new(5);
    private int _spireMindLineCount;
    private static readonly Color SpireMindGold = new(1f, 0.87f, 0.51f);
    private static readonly Color SpireMindMuted = new(0.75f, 0.82f, 0.88f);

    private static string SpireMindText(string english, string russian) =>
        TranslationServer.GetLocale().StartsWith("ru", StringComparison.OrdinalIgnoreCase) ? russian : english;

    internal void ClearSpireMindHud()
    {
        if (!_spireMindPainted)
            return;
        _spireMindPainted = false;
        if (_advicePanel is { } panel && GodotObject.IsInstanceValid(panel))
            panel.Visible = false;
        for (int i = 0; i < _spireMindLineCount; i++)
        {
            Label line = _spireMindLines[i];
            if (GodotObject.IsInstanceValid(line))
                line.Visible = false;
        }
        _spireMindLineCount = 0;
        ClearMapMarkers();
        SimHighlights.Instance.Clear();
    }

    internal void ShowSpireMindStatus(bool connected)
    {
        ClearSpireMindHud();
        if (!EnsureLayer())
            return;
        AddSpireMindLine(connected
            ? SpireMindText("Instinct · Connected", "Instinct · Подключено")
            : SpireMindText("SpireMind · Waiting for client", "SpireMind · Ожидание клиента"), SpireMindMuted);
        _advicePanel!.Visible = true;
        ShrinkAdvicePanelToFit();
        _spireMindPainted = true;
    }

    internal bool DrawSpireMindHud(SpireMindHudPacket packet, Player player, SimScreenDecision? decision)
    {
        ClearSpireMindHud();
        if (!EnsureLayer())
            return false;
        var mapPoints = decision?.Screen is NMapScreen map ? UiHelper.FindAll<NMapPoint>(map) : null;
        var rows = new List<(string Label, Mark? Mark, Control? MapPoint, double? Probability)>();
        foreach (var item in packet.Suggestions!)
        {
            if (!TrySpireMindRow(item, player, decision, mapPoints, out string label, out Mark? mark, out Control? mapPoint))
                return false;
            rows.Add((label, mark, mapPoint, item.PolicyProbability));
        }
        double? inference = packet.ForwardMs;
        string header = SpireMindText("Instinct · Connected", "Instinct · Подключено");
        if (inference is double ms)
            header += $" · {ms:0.0} " + SpireMindText("ms inference", "мс инференс");
        AddSpireMindLine(header, SpireMindMuted);
        if (packet.Status == "blocked")
        {
            AddSpireMindLine(SpireMindText("Advice unavailable", "Совет недоступен") +
                $" ({packet.Reason})", SpireMindMuted);
        }
        for (int i = 0; i < rows.Count; i++)
        {
            var row = rows[i];
            string probability = row.Probability?.ToString("0.#%", CultureInfo.CurrentCulture) ?? "";
            string text = probability.Length == 0 ? row.Label : $"{row.Label}   {probability}";
            AddSpireMindLine((i == 0 ? "★ " : "   ") + text, i == 0 ? SpireMindGold : SpireMindMuted);
            if (row.MapPoint != null)
                AddMapMarker(row.MapPoint, i == 0 ? $"★ {probability}" : probability,
                    i == 0 ? SpireMindGold : SpireMindMuted, i == 0 ? 6 : 4, -52f);
        }
        if (packet.Status == "ok")
            AddSpireMindLine(SpireMindText("Model choice probability", "Вероятность выбора модели"), SpireMindMuted, 12);
        if (rows.Count > 0 && rows[0].Mark is { } best)
            SimHighlights.Instance.Show(new[] { best }, player, decision, showTarget: true);
        _advicePanel!.Visible = true;
        ShrinkAdvicePanelToFit();
        _spireMindPainted = true;
        return true;
    }

    // A second section only. Never change the highlight, best action or latency.
    internal bool AppendSpireMindPlan(SpireMindTurn plan, Player player)
    {
        if (!_spireMindPainted)
            return false;
        int original = _spireMindLineCount;
        try
        {
            var labels = new List<string>(plan.Steps.Length);
            Mark? first = null;
            foreach (var step in plan.Steps)
            {
                if (!TrySpireMindRow(step, player, null, null, out var label, out var mark, out _,
                        future: plan.Lethal && labels.Count > 0) || mark == null)
                    return false;
                first ??= mark;
                string position = step.HandIndex is int index ? $"#{index + 1}"
                    : SpireMindText("Slot ", "Слот ") + (step.Slot!.Value + 1);
                string target = step.EnemyIndex is int enemy ? $" [{enemy + 1}]" : "";
                labels.Add($"{position} {label}{target}");
            }
            if (plan.Lethal && first is { } next)
            {
                var green = new Color(0.45f, 1f, 0.63f);
                AddSpireMindLine(SpireMindText("GUARANTEED LETHAL", "ГАРАНТИРОВАННАЯ ПОБЕДА"), green, 15, true);
                for (int i = 0; i < labels.Count; ++i)
                    AddSpireMindLine($"{i + 1}. {labels[i]}", i == 0 ? green : SpireMindMuted, 14, true);
                AddSpireMindLine(SpireMindText("HP loss ", "Потеря HP ") + plan.HpLoss + "  ·  " +
                    SpireMindText("Potions ", "Зелья ") + plan.PotionsUsed,
                    plan.PotionsUsed > 0 ? SpireMindGold : green, 14, true);
                ShrinkAdvicePanelToFit();
                SimHighlights.Instance.Clear();
                SimHighlights.Instance.Show(new[] { next }, player, null, showTarget: true);
                return true;
            }
            var tint = new Color(0.52f, 0.88f, 0.86f);
            AddSpireMindLine(plan.Boundary == "victory"
                ? SpireMindText("Victory in simulation only", "Победа в симуляции")
                : SpireMindText("Simulation · possible line", "Симуляция · вариант хода"), tint, 14);
            for (int i = 0; i < labels.Count; ++i)
                AddSpireMindLine($"{i + 1}. {labels[i]}", SpireMindMuted, 14);
            AddSpireMindLine(SpireMindText("Energy spent", "Энергия потрачена") +
                $" {plan.EnergySpent}  ·  " + SpireMindText("Potions", "Зелья") + $" {plan.PotionsUsed}", tint, 13);
            AddSpireMindLine($"HP {plan.Hp}  ·  " + SpireMindText("Block", "Блок") +
                $" {plan.Block}  ·  " + SpireMindText("Enemy HP", "HP врагов") + $" {plan.EnemyHp}", tint, 13);
            if (plan.Boundary != "victory")
                AddSpireMindLine(plan.Boundary switch
                {
                    "end_turn" => SpireMindText("End turn · before enemy actions", "Конец хода · до ответа врагов"),
                    "choice" => SpireMindText("Next choice unknown", "Дальше нужен выбор"),
                    "unknown" => SpireMindText("Draw or chance ahead", "Дальше добор или случайность"),
                    "unmapped" => SpireMindText("New observation needed", "Нужен новый кадр"),
                    _ => SpireMindText("Partial line · search limit", "Часть хода · предел поиска")
                }, SpireMindMuted, 13);
            ShrinkAdvicePanelToFit();
        }
        catch (Exception ex)
        {
            while (_spireMindLineCount > original)
            {
                int i = --_spireMindLineCount;
                if (i < _spireMindLines.Count && GodotObject.IsInstanceValid(_spireMindLines[i]))
                    _spireMindLines[i].Visible = false;
            }
            Logger.Log($"[SpireMind] Preview discarded: {ex.Message}");
        }
        return false;
    }

    private void AddSpireMindLine(string text, Color color, int size = 16, bool wrap = false)
    {
        int index = _spireMindLineCount++;
        Label? line = index < _spireMindLines.Count ? _spireMindLines[index] : null;
        if (line == null || !GodotObject.IsInstanceValid(line) || line.GetParent() != _adviceRows)
        {
            line = SmallLabel(text, color);
            line.MouseFilter = Control.MouseFilterEnum.Ignore;
            line.FocusMode = Control.FocusModeEnum.None;
            _adviceRows!.AddChild(line);
            if (index == _spireMindLines.Count)
                _spireMindLines.Add(line);
            else
                _spireMindLines[index] = line;
        }
        line.AutowrapMode = wrap ? TextServer.AutowrapMode.WordSmart : TextServer.AutowrapMode.Off;
        line.TextOverrunBehavior = wrap ? TextServer.OverrunBehavior.NoTrimming : TextServer.OverrunBehavior.TrimEllipsis;
        line.ClipText = !wrap;
        line.Text = text;
        line.AddThemeColorOverride("font_color", color);
        line.AddThemeFontSizeOverride("font_size", size);
        line.Visible = true;
    }

    private static bool TrySpireMindRow(SpireMindSuggestion item, Player player, SimScreenDecision? screen,
        IReadOnlyList<NMapPoint>? mapPoints, out string label, out Mark? mark, out Control? mapPoint, bool future = false)
    {
        label = "";
        mark = null;
        mapPoint = null;
        Creature? target = null;
        if (item.EnemyIndex is int enemyIndex)
        {
            var enemies = CombatManager.Instance.DebugOnlyGetState()?.Enemies;
            if (enemies == null || enemyIndex >= enemies.Count ||
                enemies[enemyIndex].CombatId != item.CombatId || !enemies[enemyIndex].IsAlive)
                return false;
            target = enemies[enemyIndex];
        }
        MarkKind kind;
        int key;
        switch (item.DisplayKind)
        {
            case "card" when screen == null && item.HandIndex is int handIndex:
                var hand = PileType.Hand.GetPile(player).Cards;
                if (handIndex >= hand.Count || SpireMindCurrent.HandInstance(hand[handIndex]) != item.InstanceId ||
                    hand[handIndex].Id.Entry != item.CardId || !future && !hand[handIndex].CanPlay(out _, out _))
                    return false;
                label = hand[handIndex].Title;
                kind = MarkKind.Card;
                key = handIndex;
                break;
            case "potion" when screen == null && item.Slot is int slot:
                if (slot >= player.PotionSlots.Count || player.PotionSlots[slot] is not { } potion ||
                    potion.Id.Entry != item.PotionId)
                    return false;
                label = potion.Title.GetFormattedText();
                kind = MarkKind.Potion;
                key = slot;
                break;
            case "end_turn" when screen == null:
                label = SpireMindText("End turn", "Завершить ход");
                kind = MarkKind.EndTurn;
                key = 0;
                break;
            case "reward_card" when screen?.AdviceFor == "card_reward" && item.OfferIndex is int offer:
                if (offer >= screen.OptionLabels.Count || offer >= screen.OptionNodes.Count ||
                    screen.OptionNodes[offer] is not { } reward || !GodotObject.IsInstanceValid(reward) ||
                    !reward.IsVisibleInTree() || !SpireMindOptions(screen, "cards").Any(card =>
                        Convert.ToInt32(card["index"], CultureInfo.InvariantCulture) == offer &&
                        Equals(card["id"], item.CardId)))
                    return false;
                label = screen.OptionLabels[offer];
                kind = MarkKind.ScreenOption;
                key = offer;
                break;
            case "skip" when screen?.AdviceFor == "card_reward":
                if (screen.State.GetValueOrDefault("can_skip") is not true ||
                    screen.SkipNode is not { } skip || !GodotObject.IsInstanceValid(skip) || !skip.IsVisibleInTree())
                    return false;
                label = SpireMindText("Skip reward", "Пропустить награду");
                kind = MarkKind.Skip;
                key = 0;
                break;
            case "move" when screen?.AdviceFor == "map_select" && mapPoints != null:
                var node = SpireMindOptions(screen, "nodes").FirstOrDefault(n =>
                    Convert.ToInt32(n["row"], CultureInfo.InvariantCulture) == item.Row &&
                    Convert.ToInt32(n["col"], CultureInfo.InvariantCulture) == item.Col);
                if (node == null)
                    return false;
                mapPoint = mapPoints.FirstOrDefault(p => GodotObject.IsInstanceValid(p) &&
                    p.IsVisibleInTree() && p.Point.coord.row == item.Row && p.Point.coord.col == item.Col);
                if (mapPoint == null)
                    return false;
                label = SpireMindText("Map node", "Узел карты") + $" ({item.Col}, {item.Row})";
                return true;
            case "shop_leave" when screen?.AdviceFor == "shop":
                key = 0;
                if (!VisibleSpireMindOption(screen, key))
                    return false;
                label = SpireMindText("Finish shopping", "Закончить покупки");
                kind = MarkKind.ScreenOption;
                break;
            case "shop_offer" when screen?.AdviceFor == "shop" && item.OfferIndex is int stockIndex:
                var stock = SpireMindOptions(screen, "shop_slots").FirstOrDefault(row =>
                    Equals(row["index"], stockIndex) && Equals(row["kind"], item.ShopKind) &&
                    Equals(row["instance_id"], item.InstanceId) && Equals(row["price"], item.Price) &&
                    row["enabled"] is true);
                if (stock == null || !VisibleSpireMindOption(screen, stockIndex))
                    return false;
                if (item.ShopKind == "remove_card")
                {
                    var removal = SpireMindOptions(screen, "removal_cards").FirstOrDefault(row =>
                        Equals(row["instance_id"], item.DeckInstanceId));
                    if (removal == null)
                        return false;
                    label = SpireMindText("Remove ", "Удалить ") + removal["name"];
                }
                else
                {
                    if (!Equals(stock["id"], item.ItemId))
                        return false;
                    label = SpireMindText("Buy ", "Купить ") + stock["name"];
                }
                label += $" · {item.Price} " + SpireMindText("gold", "золота");
                key = stockIndex;
                kind = MarkKind.ScreenOption;
                break;
            case "shop_remove_pick" when screen?.AdviceFor == "shop_removal" && item.OfferIndex is int pick:
                var cardRow = SpireMindOptions(screen, "removal_cards").FirstOrDefault(row =>
                    Equals(row["index"], pick) && Equals(row["id"], item.CardId) &&
                    Equals(row["instance_id"], item.InstanceId));
                if (cardRow == null ||
                    !Equals(screen.State.GetValueOrDefault("removal_price"), item.Price))
                    return false;
                label = SpireMindText("Remove ", "Удалить ") + cardRow["name"];
                if (!VisibleSpireMindOption(screen, pick))
                    return true;
                key = pick;
                kind = MarkKind.ScreenOption;
                break;
            case "rest_leave" when screen?.AdviceFor == "rest_site":
                key = 0;
                if (!VisibleSpireMindOption(screen, key))
                    return false;
                label = SpireMindText("Continue", "Продолжить");
                kind = MarkKind.ScreenOption;
                break;
            case "rest_option" when screen?.AdviceFor == "rest_site" && item.OfferIndex is int restOption:
                var option = SpireMindOptions(screen, "rest_options").FirstOrDefault(row =>
                    Equals(row["index"], restOption) && Equals(row["id"], item.ItemId) &&
                    Equals(row["instance_id"], item.InstanceId));
                if (option == null || !VisibleSpireMindOption(screen, restOption))
                    return false;
                label = $"{option["name"]}";
                key = restOption;
                kind = MarkKind.ScreenOption;
                break;
            case "rest_upgrade_pick" when screen?.AdviceFor == "rest_upgrade" && item.OfferIndex is int upgrade:
                var upgradeCard = SpireMindOptions(screen, "rest_cards").FirstOrDefault(row =>
                    Equals(row["index"], upgrade) && Equals(row["id"], item.CardId) &&
                    Equals(row["instance_id"], item.InstanceId));
                if (upgradeCard == null)
                    return false;
                label = SpireMindText("Upgrade ", "Улучшить ") + upgradeCard["name"];
                if (!VisibleSpireMindOption(screen, upgrade))
                    return true;
                key = upgrade;
                kind = MarkKind.ScreenOption;
                break;
            case "event_option" when screen?.AdviceFor == "event" && item.OfferIndex is int eventIndex:
                var eventOption = SpireMindOptions(screen, "event_options").FirstOrDefault(row =>
                    Equals(row["index"], eventIndex) && Equals(row["key"], item.ItemId) &&
                    Equals(row["instance_id"], item.InstanceId) && row["enabled"] is true);
                if (eventOption == null || !VisibleSpireMindOption(screen, eventIndex))
                    return false;
                label = $"{eventOption["name"]}";
                key = eventIndex;
                kind = MarkKind.ScreenOption;
                break;
            case "combat_choice_pick" when screen?.AdviceFor == "combat_choice" &&
                    item.OfferIndex is int choiceIndex:
                var pickRow = SpireMindOptions(screen, "cards").FirstOrDefault(row =>
                    Equals(row["index"], choiceIndex) && Equals(row["id"], item.CardId) &&
                    Equals(row["instance_id"], item.InstanceId));
                if (pickRow == null)
                    return false;
                string verb = (screen.State["choice_kind"] as string) switch
                {
                    "upgrade" => SpireMindText("Upgrade ", "Улучшить "),
                    "exhaust" => SpireMindText("Exhaust ", "Сжечь "),
                    "discard" => SpireMindText("Discard ", "Сбросить "),
                    "return" => SpireMindText("Return to hand: ", "Вернуть в руку "),
                    "put_back" => SpireMindText("Put on top: ", "Положить наверх "),
                    "draw" or "draw_type" => SpireMindText("Take ", "Взять "),
                    "cycle" => SpireMindText("Redraw ", "Заменить "),
                    "free" => SpireMindText("Make free: ", "Обнулить стоимость "),
                    "return_free" => SpireMindText("Return free: ", "Вернуть бесплатно "),
                    "clone" => SpireMindText("Copy ", "Скопировать "),
                    "soul" or "dive" or "strike" or "sacrifice" => SpireMindText("Transform ", "Превратить "),
                    "generated" or "generated_free" => SpireMindText("Choose ", "Выбрать "),
                    "retain" => SpireMindText("Retain ", "Сохранить "),
                    _ => "",
                };
                label = verb + pickRow["name"];
                if (!VisibleSpireMindOption(screen, choiceIndex))
                    return true;
                var choiceCard = screen.OptionNodes[choiceIndex] switch
                {
                    NHandCardHolder holder => holder.CardNode?.Model,
                    NGridCardHolder holder => holder.CardModel,
                    _ => null,
                };
                if (choiceCard == null || SpireMindCurrent.HandInstance(choiceCard) != item.InstanceId)
                    return false;
                key = choiceIndex;
                kind = MarkKind.ScreenOption;
                break;
            case "combat_choice_confirm" when screen?.AdviceFor == "combat_choice":
                if (screen.State.GetValueOrDefault("can_confirm") is not true ||
                    screen.SkipNode is not { } confirmPick || !GodotObject.IsInstanceValid(confirmPick) ||
                    !confirmPick.IsVisibleInTree())
                    return false;
                label = Equals(screen.State["selected_count"], 0)
                    ? SpireMindText("Skip selection", "Пропустить выбор")
                    : SpireMindText("Confirm selection", "Подтвердить выбор");
                kind = MarkKind.Skip;
                key = 0;
                break;
            case "run_offer" when screen?.AdviceFor == "run_offer" && item.OfferIndex is int offerIndex:
                var offerRow = SpireMindOptions(screen, "run_offers").FirstOrDefault(row =>
                    Equals(row["index"], offerIndex) && Equals(row["instance_id"], item.InstanceId));
                if (offerRow == null || !Equals(offerRow["id"], item.ItemId))
                    return false;
                label = (string)offerRow["name"]!;
                if (screen.State["offer_kind"] as string == "potion_swap")
                {
                    if (item.Slot is not int offerSlot)
                        return true;
                    if (!Equals(offerRow.GetValueOrDefault("slot"), offerSlot) ||
                        offerSlot >= player.PotionSlots.Count ||
                        player.PotionSlots[offerSlot]?.Id.Entry != item.ItemId)
                        return false;
                    key = offerSlot;
                    kind = MarkKind.Potion;
                    break;
                }
                if (!VisibleSpireMindOption(screen, offerIndex))
                    return screen.State["offer_source"] as string is "ancient_grid" or "SELF_HELP_BOOK" or "SYMBIOTE";
                key = offerIndex;
                kind = MarkKind.ScreenOption;
                break;
            default:
                return false;
        }
        if (target != null)
            label += $" → {target.Name}";
        mark = new Mark(kind, key, MarkTier.Best, 1, item.EnemyIndex, null, label, null, null);
        return true;
    }

    private static bool VisibleSpireMindOption(SimScreenDecision screen, int index) =>
        index >= 0 && index < screen.OptionNodes.Count && screen.OptionNodes[index] is { } node &&
        GodotObject.IsInstanceValid(node) && node.IsVisibleInTree();

    private static IEnumerable<Dictionary<string, object?>> SpireMindOptions(SimScreenDecision screen, string key) =>
        screen.State.GetValueOrDefault(key) as IEnumerable<Dictionary<string, object?>> ??
        Enumerable.Empty<Dictionary<string, object?>>();
}
