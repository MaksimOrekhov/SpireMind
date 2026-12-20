//! Static, versioned deck facts. Roles denote possible sources, not a forecast.
use super::Line;
use crate::model::BUILD;
use serde::Serialize;
use std::collections::BTreeMap;
use sts2_core::{
    Card, RelicId,
    card_effects::{card_exhausts_inst, card_sly_in, card_unplayable_inst},
    cards::{CardId, CardType},
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Role {
    Attack,
    Skill,
    Power,
    Damage,
    Block,
    Draw,
    Energy,
    Scaling,
    Exhaust,
    Discard,
    Sly,
    Shivs,
    Poison,
    Orbs,
    Focus,
    Stars,
    SpendStars,
    Forge,
    Souls,
    Summon,
    OstyAttack,
    Doom,
    MultiHit,
    Strength,
    CheapAttack,
    Unplayable,
}
use Role::*;

#[derive(Default, Serialize)]
pub(super) struct Profile {
    pub size: usize,
    pub upgraded: usize,
    pub fixed_cost: BTreeMap<i8, usize>,
    pub x_cost: usize,
    pub nonstandard: usize,
    pub roles: BTreeMap<Role, Vec<usize>>,
    pub links: Vec<Link>,
    pub directions: Vec<Line>,
}

#[derive(Serialize)]
pub(super) struct Link {
    pub mechanism: &'static str,
    pub source_index: usize,
    pub payoff_index: Option<usize>,
    pub relic: Option<&'static str>,
    pub summary: Line,
}

pub(super) fn cost(card: &Card) -> Option<i8> {
    (card.base_cost() >= 0 && !card.is_quest() && !card_unplayable_inst(card))
        .then_some(card.base_cost())
}

// The engine owns card stats, keyword overrides, enchantments and upgrade deltas.
// Supplements name verified handlers only. No weights or card preference order.
fn roles(c: &Card, mut add: impl FnMut(Role)) {
    use CardId::*;
    let id = c.card_id;
    if c.is_quest() || card_unplayable_inst(c) {
        add(Unplayable);
        return;
    }
    match c.card_type {
        CardType::Attack => {
            add(Attack);
            if cost(c).is_some_and(|v| v <= 1) {
                add(CheapAttack);
            }
        }
        CardType::Skill => add(Skill),
        CardType::Power => add(Power),
        _ => {}
    }
    if c.gains_block_for(BUILD) {
        add(Block);
    }
    if c.base_damage > 0 || matches!(id, BodySlam | SoulStorm | Barrage | Whirlwind | Skewer) {
        add(Damage);
    }
    if card_exhausts_inst(c)
        || matches!(
            id,
            TrueGrit | BurningPact | FiendFire | SecondWind | Brand | CorruptionCard
        )
    {
        add(Exhaust);
    }
    if card_sly_in(id, BUILD) {
        add(Sly);
    }
    if id.is_osty_attack() {
        add(OstyAttack);
    }
    if sts2_core::card_printed_star_cost(id, BUILD) > 0 || id == Stardust {
        add(SpendStars);
    }
    if matches!(
        id,
        BattleTrance
            | BurningPact
            | Offering
            | PommelStrike
            | ShrugItOff
            | DarkEmbraceCard
            | Acrobatics
            | Adrenaline
            | Backflip
            | CalculatedGamble
            | DaggerThrow
            | EscapePlan
            | Expertise
            | Prepared
            | Reflex
            | ToolsOfTheTrade
            | CompileDriver
            | Coolheaded
            | Ftl
            | Overclock
            | Reboot
            | Scrape
            | Skim
            | SweepingBeam
            | MachineLearningCard
            | BigBang
            | Glimmer
            | Glow
            | PhotonCut
            | Prophesize
            | SpoilsOfBattle
            | Fetch
            | Neurosurge
            | Parse
            | Scourge
            | Finesse
            | FlashOfSteel
            | MasterOfStrategy
    ) {
        add(Draw);
    }
    if matches!(
        id,
        Bloodletting
            | Offering
            | ForgottenRitual
            | Adrenaline
            | Tactician
            | ChargeBattery
            | DoubleEnergy
            | EnergySurge
            | Sunder
            | Turbo
            | Fusion
            | MeteorStrike
            | Alignment
            | BorrowedTime
            | Invoke
            | Neurosurge
            | Wisp
    ) {
        add(Energy);
    }
    if matches!(
        id,
        Inflame
            | DemonFormCard
            | RuptureCard
            | Footwork
            | AfterimageCard
            | NoxiousFumesCard
            | AccuracyCard
            | Defragment
            | EchoFormCard
            | Claw
            | MachineLearningCard
            | Genesis
            | Haunt
            | DarkEmbraceCard
            | FeelNoPainCard
            | BarricadeCard
            | JuggernautCard
            | Rampage
    ) {
        add(Scaling);
    }
    if matches!(id, Inflame | DemonFormCard) {
        add(Strength);
    }
    if matches!(
        id,
        TwinStrike | SwordBoomerang | DaggerSpray | Whirlwind | Skewer | Barrage | RipAndTear
    ) {
        add(MultiHit);
    }
    if matches!(
        id,
        Survivor
            | Acrobatics
            | CalculatedGamble
            | DaggerThrow
            | HiddenDaggers
            | Prepared
            | StormOfSteel
            | ToolsOfTheTrade
    ) {
        add(Discard);
    }
    if matches!(
        id,
        BladeDance | CloakAndDagger | HiddenDaggers | InfiniteBladesCard | StormOfSteel
    ) {
        add(Shivs);
    }
    if matches!(
        id,
        DeadlyPoison | PoisonedStab | NoxiousFumesCard | Snakebite | BouncingFlask | EnvenomCard
    ) {
        add(Poison);
    }
    // Plasma is deliberately excluded. Focus does not boost its energy.
    if matches!(
        id,
        Zap | BallLightning
            | Chill
            | ColdSnap
            | Coolheaded
            | Glacier
            | DarknessCard
            | Rainbow
            | Tempest
    ) {
        add(Orbs);
    }
    if matches!(id, Defragment | BiasedCognitionCard) {
        add(Focus);
    }
    if matches!(
        id,
        Venerate
            | Genesis
            | SolarStrike
            | GatherLight
            | Glow
            | ShiningStrike
            | RoyalGamble
            | HiddenCache
    ) {
        add(Stars);
    }
    if matches!(
        id,
        BeatIntoShape
            | Bulwark
            | Conqueror
            | RefineBlade
            | SeekingEdge
            | SpoilsOfBattle
            | SummonForth
            | TheSmith
            | WroughtInWar
    ) {
        add(Forge);
    }
    if matches!(
        id,
        CaptureSpirit | Dirge | GlimpseBeyond | GraveWarden | Reave | Severance
    ) {
        add(Souls);
    }
    if matches!(
        id,
        Afterlife | Bodyguard | Dirge | LegionOfBone | PullAggro | Reanimate | Spur | Invoke
    ) {
        add(Summon);
    }
    if matches!(id, NegativePulse | Deathbringer | EndOfDays | Scourge) {
        add(Doom);
    }
}

impl Profile {
    pub fn count(&self, role: Role) -> usize {
        self.roles.get(&role).map_or(0, Vec::len)
    }
    pub fn build(cards: &[Card], relics: &[RelicId]) -> Self {
        let mut p = Self {
            size: cards.len(),
            ..Self::default()
        };
        for (i, c) in cards.iter().enumerate() {
            p.upgraded += usize::from(c.upgraded);
            if let Some(n) = cost(c) {
                *p.fixed_cost.entry(n).or_default() += 1;
            } else if super::super::native_current::game_costs_x(c) && !card_unplayable_inst(c) {
                p.x_cost += 1;
            } else {
                p.nonstandard += 1;
            }
            roles(c, |role| p.roles.entry(role).or_default().push(i));
        }
        p.interactions(cards, relics);
        p
    }

    fn interactions(&mut self, cards: &[Card], relics: &[RelicId]) {
        use CardId::*;
        let mut link = |key,
                        source: Role,
                        target: RoleOrCards,
                        relic: Option<RelicId>,
                        summary: Line,
                        missing: Line| {
            let payoff = match target {
                RoleOrCards::Role(role) => self.roles.get(&role).and_then(|v| v.first()).copied(),
                RoleOrCards::Cards(ids) => cards.iter().position(|c| ids.contains(&c.card_id)),
            };
            let relic = relic.filter(|r| relics.contains(r));
            if payoff.is_none() && relic.is_none() {
                return;
            }
            if let Some(i) = self.roles.get(&source).and_then(|indexes| {
                indexes
                    .iter()
                    .copied()
                    .find(|i| Some(*i) != payoff || relic.is_some())
            }) {
                self.links.push(Link {
                    mechanism: key,
                    source_index: i,
                    payoff_index: payoff.filter(|j| *j != i),
                    relic: relic.map(|r| r.to_python_name()),
                    summary,
                });
            } else if !self.roles.contains_key(&source) {
                self.directions.push(missing);
            }
        };
        use RoleOrCards::{Cards as C, Role as R};
        link(
            "exhaust",
            Exhaust,
            C(&[FeelNoPainCard, DarkEmbraceCard]),
            Some(RelicId::CharonsAshes),
            Line::new("Исчерпание запускает эффекты", "Exhaust triggers payoffs"),
            Line::new("Ищите источник исчерпания", "Look for an Exhaust source"),
        );
        link(
            "strength",
            MultiHit,
            R(Strength),
            Some(RelicId::Vajra),
            Line::new("Сила усиливает каждый удар", "Strength boosts each hit"),
            Line::new(
                "Сила выгодна для серий ударов",
                "Multi-hit attacks use Strength well",
            ),
        );
        link(
            "block",
            Block,
            C(&[BodySlam, JuggernautCard]),
            None,
            Line::new("Блок помогает наносить урон", "Block can fuel damage"),
            Line::new("Нужны источники блока", "Look for Block sources"),
        );
        link(
            "discard",
            Discard,
            R(Sly),
            Some(RelicId::Tingsha),
            Line::new("Сброс запускает эффекты", "Discard triggers payoffs"),
            Line::new("Ищите управляемый сброс", "Consider targeted discard"),
        );
        link(
            "shiv",
            Shivs,
            C(&[AccuracyCard]),
            None,
            Line::new("Клинки получают бонус урона", "Shivs gain extra damage"),
            Line::new("Ищите источники клинков", "Look for Shiv generators"),
        );
        link(
            "poison",
            Poison,
            C(&[Accelerant]),
            None,
            Line::new("Яд срабатывает чаще", "Poison triggers more often"),
            Line::new("Нужен источник яда", "Look for a Poison source"),
        );
        link(
            "focus",
            Orbs,
            R(Focus),
            Some(RelicId::DataDisk),
            Line::new("Фокус усиливает сферы", "Focus improves orb output"),
            Line::new(
                "К фокусу подойдут лёд или молния",
                "Focus works with Frost or Lightning",
            ),
        );
        link(
            "stars",
            Stars,
            R(SpendStars),
            None,
            Line::new("Есть приток и расход звёзд", "Star generation and spending"),
            Line::new("Проверьте приток звёзд", "Check Star supply"),
        );
        link(
            "forge",
            Forge,
            C(&[SummonForth, Conqueror]),
            None,
            Line::new("Ковка усиливает клинок", "Forge improves the Blade"),
            Line::new("Рассмотрите ковку", "Consider Forge"),
        );
        link(
            "osty",
            Summon,
            R(OstyAttack),
            None,
            Line::new(
                "Призыв поддерживает атаки Ости",
                "Summoning supports Osty attacks",
            ),
            Line::new("Проверьте поддержку Ости", "Check Osty support"),
        );
        link(
            "souls",
            Souls,
            C(&[Haunt, SoulStorm]),
            None,
            Line::new("Души помогают наносить урон", "Souls can fuel damage"),
            Line::new("Ищите источники душ", "Look for Soul generators"),
        );
        link(
            "doom",
            Doom,
            C(&[NoEscape]),
            None,
            Line::new(
                "Накопление рока усиливает эффект",
                "Accumulated Doom fuels No Escape",
            ),
            Line::new("Рассмотрите накопление рока", "Consider more Doom sources"),
        );
    }
}
enum RoleOrCards {
    Role(Role),
    Cards(&'static [CardId]),
}
