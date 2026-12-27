"""Stage an instrumented copy of the HUD observer for controlled Windows measurements."""

import argparse
from pathlib import Path

from prepare_observer import prepare
from setup import ROOT


def instrument(output):
    mod = output / "spire-mentor-mod"

    def replace(file, old, new):
        path = mod / f"{file}.cs"
        source = path.read_text(encoding="utf-8")
        if source.count(old) != 1:
            raise ValueError(f"Expected one diagnostic anchor in {path.name}: {old}")
        path.write_text(source.replace(old, new), encoding="utf-8")

    def scope(file, declaration, name):
        anchor = f"{declaration}\n    {{"
        replace(file, anchor, f'{anchor}\n        using var profile = SpireMindProfile.Measure("{name}");')

    for file, declaration, name in (
        ("SpireMindHud", "private void TickSpireMindHud()", "hud_tick"),
        ("SpireMindHud", "internal bool DrawSpireMindHud(SpireMindHudPacket packet, Player player, SimScreenDecision? decision)", "hud_redraw"),
        ("SimHighlights", "private void OnFrame()", "highlight_frame"),
        ("SimHighlights", "private void PlaceRing(Ring r, NPlayerHand? handUi, bool visible)", "place_ring"),
        ("SimHighlights", "private static void EnsureCardGlow(Ring r, NCard card, bool visible)", "card_glow"),
        ("SimHighlights", "private void UpdateReticle(NPlayerHand? handUi, bool visible)", "reticle"),
        ("SimHighlights", "private void TickTargetHover()", "target_hover"),
        ("SimHud", "private void RepositionPanels()", "panel_layout"),
        ("SimAdvisor", "private void PollScreen()", "screen_poll"),
        ("SimAdvisor", "private void ScheduleObservedAdvice(bool parkedChoice)", "schedule_advice"),
        ("SimAdvisor", "private void ReportNewHumanActions(bool advisorOn)", "history"),
        ("SimAdvisor", "private void ConfirmObserver(SimScreenDecision? screen)", "lease"),
        ("SimAdvisor", "private static string? CurrentCombatObserverKey()", "observer_key"),
        ("SimCombatHandler", "internal static Dictionary<string, object>? BuildCombatState(Player player, bool nativeCurrent = false, bool stamp = true)", "extract_board"),
        ("SpireMindCurrent", "internal static JsonObject Combat(Dictionary<string, object> state)", "project_board"),
        ("SpireMindCurrent", "internal static string Key(JsonObject frame)", "hash_board"),
        ("BridgeServer", "private bool TryWriteLine(string stateJson, long? generation = null)", "tcp_main_write"),
    ):
        scope(file, declaration, name)

    replace("SpireMindHud", "using var profile = SpireMindProfile.Measure(\"hud_tick\");",
            """using var profile = SpireMindProfile.Measure("hud_tick");
        if (SpireMindProfile.Tick(_hudCurrent?.Packet.StateId, _hudConnected))
            _hudDirty = true;""")
    replace("SpireMindHud", "if (_hudHidden)\n                return;",
            "if (_hudHidden || SpireMindProfile.Hidden)\n            {\n                SimHud.Instance.ClearSpireMindHud();\n                return;\n            }")
    replace("SpireMindHud", "private void RecordSpireMindDraw()\n    {",
            "private void RecordSpireMindDraw()\n    {\n        SpireMindProfile.Frame();")
    replace("SpireMindHud", "if (row.MapPoint != null)", "if (SpireMindProfile.Highlights && row.MapPoint != null)")
    replace("SpireMindHud", "if (rows.Count > 0 && rows[0].Mark is { } best)",
            "if (SpireMindProfile.Highlights && rows.Count > 0 && rows[0].Mark is { } best)")
    replace("SpireMindHud", "_advicePanel!.Visible = true;\n        ShrinkAdvicePanelToFit();\n        _spireMindPainted = true;\n        return true;",
            "_advicePanel!.Visible = SpireMindProfile.Panel;\n        ShrinkAdvicePanelToFit();\n        _spireMindPainted = true;\n        return true;")
    replace("SpireMindHud", "if (delivery.Packet.ReceivedQpc != null", "if (SpireMindProfile.Panel && delivery.Packet.ReceivedQpc != null")
    # Preserve hover lookup costs. The diagnostic must never synthesize game input.
    replace("SimTargetHover", """        if (under.IsFocused)
        {
            // OnFocus returns early while IsFocused is set: clear it first.
            under.Hitbox.EmitSignal(Control.SignalName.MouseExited);
        }
        under.Hitbox.EmitSignal(Control.SignalName.MouseEntered);
        _rescued = under;""", "")
    replace("SimTargetHover", "            c.Hitbox.EmitSignal(Control.SignalName.MouseExited);", "")
    (mod / "SpireMindProfile.cs").write_bytes((ROOT / "patches/SpireMindProfile.cs").read_bytes())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    prepare(args.output, native_current=True, hud=True)
    instrument(args.output)
