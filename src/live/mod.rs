mod advisor_experiment;
pub(crate) mod allchar;
mod combat_choice;
pub(crate) mod compatibility;
mod diagnostics;
mod engine;
mod event;
mod hud;
mod native_current;
mod observation;
pub(crate) mod planning;
mod powers;
mod relics;
mod rest;
mod rewards;
mod session;
mod shop;
mod sim_observation;
#[cfg(test)]
mod tests;
mod transport;

use std::{
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Failure, Result, model};

use observation::Observation;
use session::{Ack, Event, Position, Session};
use transport::{Frames, MAX_FRAME, Receive};

const READ_POLL: Duration = Duration::from_millis(50);
const RECONNECT: Duration = Duration::from_millis(500);

fn supported_ascension(level: u64) -> bool {
    level <= 10
}

struct Job {
    position: Position,
    received: Instant,
    observation: Observation,
}

#[derive(Default)]
struct Latest {
    position: Option<Position>,
    received: Option<Instant>,
    display: bool,
    confirmed: bool,
    pending: Option<Job>,
    completed: Option<(Instant, Value)>,
    hud_enabled: bool,
    hud_result: Option<Value>,
    turn: Option<planning::TurnSlot>,
    observation_blocked: bool,
    hud_receive_tick: Option<i64>,
}

impl Latest {
    fn new_position(&mut self, p: Position, t: Instant) {
        *self = Self {
            position: Some(p),
            received: Some(t),
            ..Self::default()
        };
    }
    fn valid(&self, p: Position, now: Instant, ttl: Duration) -> bool {
        self.position == Some(p)
            && self
                .received
                .is_some_and(|t| now.saturating_duration_since(t) < ttl)
    }

    fn confirm(&mut self, p: Position, at: Instant, ttl: Duration) -> bool {
        if !self.valid(p, at, ttl) {
            return false;
        }
        self.received = Some(at);
        self.confirmed = true;
        true
    }
}

fn observation_id(obs: &Observation) -> String {
    let mut board = obs.board.clone();
    let fields = board.as_object_mut().expect("sanitized observation object");
    fields.remove("state_id");
    fields.remove("request_id");
    format!("{:x}", Sha256::digest(board.to_string().as_bytes()))
}

struct Terminal {
    json: bool,
}

impl Terminal {
    fn emit(&self, event: &Value) {
        if event["status"] == "confirmed" && !self.json {
            return;
        }
        let mut out = io::stdout().lock();
        if self.json {
            static STARTED: OnceLock<Instant> = OnceLock::new();
            let mut event = event.clone();
            event["elapsed_ms"] = json!(STARTED.get_or_init(Instant::now).elapsed().as_millis());
            let _ = writeln!(out, "{event}");
        } else {
            let status = event["status"].as_str().unwrap_or("unknown");
            let _ = writeln!(out, "\x1b[2J\x1b[HSpireMind | {status}");
            if let Some(p) = event.get("position") {
                let _ = writeln!(
                    out,
                    "State {} / session {} | {} | {} | {} A{}",
                    p["state_id"],
                    p["session"],
                    event["context"].as_str().unwrap_or(""),
                    event["game_version"].as_str().unwrap_or(""),
                    event["character"].as_str().unwrap_or("?"),
                    event["ascension"]
                );
            }
            if let Some(reason) = event["error"]["message"]
                .as_str()
                .or_else(|| event["reason"].as_str())
            {
                let _ = writeln!(out, "{reason}");
            }
            let actions = event["legal_actions"].as_array();
            let row =
                |id: &Value| actions.and_then(|a| id.as_u64().and_then(|i| a.get(i as usize)));
            if let Some(id) = event.get("forced_action_id")
                && let Some(a) = row(id)
            {
                let _ = writeln!(out, "Only legal action: {}", label(&a["action"]));
            }
            if let Some(ranked) = event["recommendations"].as_array() {
                for (i, recommendation) in ranked.iter().take(5).enumerate() {
                    if let Some(a) = row(&recommendation["representative_action_id"]) {
                        let score =
                            recommendation["policy_probability"].as_f64().unwrap_or(0.0) * 100.0;
                        let _ = writeln!(
                            out,
                            "{}. {}  ({score:.1}% policy)",
                            i + 1,
                            label(&a["action"])
                        );
                    }
                }
            }
            if let Some(ms) = event["receive_to_result_ms"].as_f64() {
                let forward = event["forward_ms"]
                    .as_f64()
                    .map_or_else(|| "—".to_owned(), |v| format!("{v:.2} ms"));
                let _ = writeln!(out, "\nReceive to result {ms:.2} ms | forward {forward}");
            }
        }
        let _ = out.flush();
    }
}

fn label(a: &Value) -> String {
    let visible = match a["kind"].as_str() {
        Some("play") => {
            let mut text = format!(
                "{} (hand {}, cost {})",
                a["card"]["name"].as_str().unwrap_or("?"),
                a["card"]["hand_index"],
                a["card"]["effective_cost"]
            );
            if let Some(name) = a["target"]["name"].as_str() {
                text.push_str(&format!(" → {name} (enemy {})", a["target"]["enemy_index"]));
            }
            text
        }
        Some("reward_card") => format!(
            "{} (offer {})",
            a["name"].as_str().unwrap_or("?"),
            a["offer_index"]
        ),
        Some("potion") => format!(
            "{} (potion {})",
            a["name"].as_str().unwrap_or("?"),
            a["slot"]
        ),
        Some("move") => format!(
            "{} (row {}, col {})",
            a["room_type"].as_str().unwrap_or("?"),
            a["row"],
            a["col"]
        ),
        Some("end_turn") => "End turn".to_owned(),
        Some("shop_leave") => "Finish shopping".to_owned(),
        Some("shop_offer") if a["shop_kind"] == "remove_card" => format!(
            "Remove {} ({} gold)",
            a["removal_card"]["name"].as_str().unwrap_or("?"),
            a["price"]
        ),
        Some("shop_offer") => format!(
            "Buy {} ({} gold)",
            a["name"].as_str().unwrap_or("?"),
            a["price"]
        ),
        Some("shop_remove_pick") => format!(
            "Remove {} (offer {})",
            a["name"].as_str().unwrap_or("?"),
            a["offer_index"]
        ),
        Some("rest_option") => a["name"].as_str().unwrap_or("?").to_owned(),
        Some("event_option") => a["name"].as_str().unwrap_or("?").to_owned(),
        Some("run_offer") => a["name"].as_str().unwrap_or("?").to_owned(),
        Some("rest_upgrade_pick") => format!("Upgrade {}", a["name"].as_str().unwrap_or("?")),
        Some("combat_choice_pick") => format!(
            "{} {}",
            match a["choice_kind"].as_str() {
                Some("upgrade") => "Upgrade",
                Some("exhaust") => "Exhaust",
                Some("discard") => "Discard",
                Some("return") => "Return to hand",
                Some("put_back") => "Put on top",
                Some("retain") => "Retain",
                _ => "Choose",
            },
            a["name"].as_str().unwrap_or("?")
        ),
        Some("combat_choice_confirm") if a["selected_count"] == 0 => "Skip selection".to_owned(),
        Some("combat_choice_confirm") => "Confirm selected cards".to_owned(),
        Some("rest_leave") => "Continue".to_owned(),
        Some("skip") => "Skip".to_owned(),
        _ => "Unknown action".to_owned(),
    };
    visible.chars().filter(|c| !c.is_control()).collect()
}

fn decorate(mut event: Value, obs: &Observation, p: Position, source: &str) -> Value {
    event["schema_version"] = json!(1);
    event["source"] = json!(source);
    event["position"] = json!(p);
    event["context"] = json!(obs.context);
    event["game_version"] = obs.board["game_version"].clone();
    event["mod_version"] = obs.board["mod_version"].clone();
    event["character"] = obs.board["run_state"]["character"].clone();
    event["ascension"] = obs.board["run_state"]["ascension"].clone();
    if let Ok(character) = model::observed_character(&obs.board["run_state"]) {
        event["model"] = json!(model::Checkpoint::for_character(character).pin());
    }
    event["upstream_revision"] = json!(model::REVISION);
    event["observation"] = json!(if obs.board.get("native_current").is_some() {
        native_current::PROFILE
    } else if obs.context == crate::contract::Context::Combat {
        model::OBSERVED_COMBAT
    } else {
        model::OBSERVATION
    });
    event
}

fn blocked(e: Failure) -> Value {
    json!({"schema_version":1,"status":"blocked","error":e})
}

fn persist(dir: &Path, job: &Job) -> io::Result<()> {
    let path = dir.join(format!(
        "advisor-{}-{}-{}.json",
        std::process::id(),
        job.position.session,
        job.position.state_id
    ));
    let mut file = OpenOptions::new().create_new(true).write(true).open(path)?;
    serde_json::to_writer(&mut file, &job.observation.board)?;
    file.write_all(b"\n")
}

struct Live {
    native_current: bool,
    latest: Mutex<Latest>,
    cache: Mutex<Option<CachedAdvice>>,
    ancient_failures: Mutex<diagnostics::AncientFailures>,
    blocked_corpus: Mutex<Option<diagnostics::Corpus>>,
    wake: Condvar,
    plan_wake: Option<Condvar>,
    trace_lethal: bool,
    terminal: Terminal,
    ttl: Duration,
}

struct CachedAdvice {
    session: u64,
    observation_id: String,
    result: Value,
}

impl Live {
    fn worker(&self, mut models: model::LiveModels, capture: Option<PathBuf>) {
        loop {
            let job = {
                let state = self.latest.lock().unwrap();
                let mut guard = self
                    .wake
                    .wait_while(state, |s| s.pending.is_none())
                    .unwrap();
                guard.pending.take().unwrap()
            };
            let id = observation_id(&job.observation);
            let cached = self
                .cache
                .lock()
                .unwrap()
                .as_ref()
                .filter(|entry| entry.session == job.position.session && entry.observation_id == id)
                .map(|entry| entry.result.clone());
            let (value, reused) = match cached {
                Some(advice) => (advice, true),
                None => (
                    advise(&mut models, &job.observation).unwrap_or_else(blocked),
                    false,
                ),
            };
            let mut result = decorate(value, &job.observation, job.position, "advisor_tcp");
            result["observation_id"] = json!(id);
            if result["error"].is_object()
                && !self
                    .ancient_failures
                    .lock()
                    .unwrap()
                    .annotate(&job.observation.board, &mut result)
            {
                result["duplicate_diagnostic"] = json!(true);
            }
            if let Some(code) = result["error"]["code"].as_str()
                && result["duplicate_diagnostic"] != true
            {
                self.record_block(
                    &job.observation.board,
                    job.position,
                    "engine",
                    code,
                    Some(&id),
                );
            }
            result["reused"] = json!(reused);
            let plan = if self.plan_wake.is_some()
                && job.observation.context == crate::contract::Context::Combat
            {
                planning::preview_input(&result)
            } else {
                None
            };
            {
                let mut guard = self.latest.lock().unwrap();
                let now = Instant::now();
                if guard.valid(job.position, now, self.ttl) {
                    guard.completed = Some((job.received, result));
                    self.publish(&mut guard, now);
                }
            }
            if let Some(dir) = capture.as_deref()
                && persist(dir, &job).is_err()
            {
                eprintln!("SpireMind: could not save sanitized observation");
            }
            if let Some(input) = plan {
                let mut l = self.latest.lock().unwrap();
                if l.valid(job.position, Instant::now(), self.ttl)
                    && let Some(slot) = l.turn.as_mut()
                {
                    slot.enqueue(job, input);
                    self.plan_wake.as_ref().unwrap().notify_one();
                }
            }
        }
    }

    fn record_block(
        &self,
        raw: &Value,
        p: Position,
        phase: &'static str,
        code: &str,
        id: Option<&str>,
    ) {
        if let Some(corpus) = self.blocked_corpus.lock().unwrap().as_mut()
            && corpus
                .write(|| diagnostics::record(raw, p, phase, code, id))
                .is_err()
        {
            eprintln!("SpireMind: could not save redacted blocker diagnostics");
        }
    }

    fn publish(&self, latest: &mut Latest, now: Instant) {
        if latest.confirmed
            && latest
                .position
                .is_some_and(|p| latest.valid(p, now, self.ttl))
            && let Some((received, mut result)) = latest.completed.take()
        {
            if result["reused"] == false
                && matches!(result["status"].as_str(), Some("ok" | "forced"))
            {
                let mut reusable = result.clone();
                reusable.as_object_mut().unwrap().remove("forward_ms");
                *self.cache.lock().unwrap() = Some(CachedAdvice {
                    session: latest.position.unwrap().session,
                    observation_id: result["observation_id"].as_str().unwrap().to_owned(),
                    result: reusable,
                });
            }
            result["receive_to_result_ms"] =
                json!(now.duration_since(received).as_secs_f64() * 1000.0);
            if latest.hud_enabled {
                latest.hud_result = hud::result(latest.position.unwrap(), &result);
                if let Some((frame, tick)) = latest.hud_result.as_mut().zip(latest.hud_receive_tick)
                {
                    frame["received_qpc"] = json!(tick);
                }
            }
            if result["duplicate_diagnostic"] != true {
                self.terminal.emit(&result);
            }
            latest.display = true;
        }
    }

    fn clear(&self, latest: &mut Latest, reason: &'static str) {
        if let Some(position) = latest.position {
            let observation_blocked = latest.observation_blocked;
            *latest = Latest::default();
            if !observation_blocked {
                self.terminal.emit(
                    &json!({"schema_version":1,"status":"stale","reason":reason,"position":position}),
                );
            }
        }
    }

    fn expire(&self) -> bool {
        let mut l = self.latest.lock().unwrap();
        if l.position.is_some() && l.received.is_some_and(|t| t.elapsed() >= self.ttl) {
            let reconnect = !l.observation_blocked;
            self.clear(&mut l, "observation_ttl");
            return reconnect;
        }
        false
    }

    fn begin(&self, p: Position, t: Instant, hud_enabled: bool, hud_receive_tick: Option<i64>) {
        let mut l = self.latest.lock().unwrap();
        let previous = l.position.filter(|_| l.display);
        l.new_position(p, t);
        l.hud_enabled = hud_enabled;
        l.hud_receive_tick = hud_receive_tick;
        if previous.is_some() {
            self.terminal.emit(&json!({"schema_version":1,"status":"stale","reason":"new_observation","position":previous}));
        }
    }

    fn queue(&self, job: Job) {
        let mut l = self.latest.lock().unwrap();
        if l.valid(job.position, Instant::now(), self.ttl) {
            l.pending = Some(job);
            self.wake.notify_one();
        }
    }

    fn connection(&self, mut socket: TcpStream, id: u64, expected_build: &str) -> Result<()> {
        socket
            .set_read_timeout(Some(READ_POLL))
            .map_err(|_| link_error())?;
        socket
            .set_write_timeout(Some(Duration::from_millis(100)))
            .map_err(|_| link_error())?;
        socket.set_nodelay(true).map_err(|_| link_error())?;
        self.serve(&mut socket, id, expected_build)
    }

    fn serve(&self, socket: &mut (impl Read + Write), id: u64, expected_build: &str) -> Result<()> {
        self.terminal.emit(&json!({"schema_version":1,"status":"waiting","reason":"Connected. Waiting for Advisor observations."}));
        let mut frames = Frames::default();
        let mut session = Session::new(id);
        loop {
            if self.expire() {
                // A gap invalidates the lease. A fresh connection obtains a
                // fresh request instead of reviving the position from a late pulse.
                return Ok(());
            }
            // The reader owns the socket and is the only writer of both ACKs
            // and HUD messages. The evaluator can replace only one pending frame.
            {
                let mut latest = self.latest.lock().unwrap();
                if latest
                    .position
                    .is_some_and(|p| p.session == id && latest.valid(p, Instant::now(), self.ttl))
                    && latest.confirmed
                    && let Some(mut frame) = latest.hud_result.take()
                {
                    if latest.observation_blocked {
                        frame["receive_to_result_ms"] =
                            json!(latest.received.unwrap().elapsed().as_secs_f64() * 1000.0);
                    }
                    write_line(socket, &frame)?;
                    if let Some(slot) = latest.turn.as_mut() {
                        slot.sent = true;
                        self.plan_wake.as_ref().unwrap().notify_one();
                    }
                } else if latest.confirmed
                    && latest.position.is_some_and(|p| {
                        p.session == id && latest.valid(p, Instant::now(), self.ttl)
                    })
                    && let Some(frame) = latest
                        .turn
                        .as_mut()
                        .and_then(planning::TurnSlot::take_frame)
                {
                    write_line(socket, &frame)?;
                    if self.trace_lethal && frame["plan"]["lethal"] == true {
                        let position = latest.position;
                        drop(latest);
                        self.terminal.emit(
                            &json!({"schema_version":1,"status":"lethal_sent","position":position}),
                        );
                    }
                }
            }
            match frames.read(socket).map_err(|_| link_error())? {
                Receive::Idle => continue,
                Receive::Eof => return Ok(()),
                Receive::Frame(bytes, at) => {
                    let render_tick = hud::render_clock();
                    let raw: Value = serde_json::from_slice(&bytes)
                        .map_err(|_| observation::schema("JSONL frame"))?;
                    drop(bytes);
                    match session.accept(&raw)? {
                        Event::Ignore => {}
                        Event::Invalidate(reason) => {
                            let mut latest = self.latest.lock().unwrap();
                            if latest.hud_enabled
                                && let Some(p) = latest.position
                            {
                                write_line(socket, &hud::clear(p))?;
                            }
                            self.clear(&mut latest, reason);
                        }
                        Event::Withdraw(p) => {
                            let mut current = self.latest.lock().unwrap();
                            if current.position == Some(p) {
                                if current.hud_enabled {
                                    write_line(socket, &hud::clear(p))?;
                                }
                                self.clear(&mut current, "producer_withdraw");
                            }
                        }
                        Event::Confirm(p, seq) => {
                            let mut current = self.latest.lock().unwrap();
                            if current.confirm(p, at, self.ttl) {
                                if self.terminal.json {
                                    self.terminal.emit(&json!({"schema_version":1,"status":"confirmed","position":p,"lease_seq":seq}));
                                }
                                self.publish(&mut current, Instant::now());
                            }
                        }
                        Event::Observation(p) => {
                            let actual = observation::string(&raw, "game_version")?;
                            observation::live_build(actual)?;
                            if expected_build != actual
                                || raw["mod_version"] != observation::MOD
                                || raw["player_count"] != 1
                            {
                                return Err(Failure::new(
                                    "producer_mismatch",
                                    "Version, mod or player count differs from the admitted producer",
                                ));
                            }
                            if raw["capabilities"]["spiremind_lease"] != 1 {
                                return Err(Failure::new(
                                    "lease_not_supported",
                                    "Install the pinned SpireMind observer patch before using live",
                                ));
                            }
                            observation::confirm_power_capability(&raw)?;
                            let has_native = raw["capabilities"][native_current::CAPABILITY]
                                == native_current::VERSION;
                            if self.native_current != has_native {
                                return Err(Failure::new(
                                    "producer_profile",
                                    "The staged native-current mod and --native-current must be used together",
                                ));
                            }
                            let hud_enabled = self.native_current
                                && raw["capabilities"]["spiremind_hud"] == hud::VERSION;
                            let hud_receive_tick = render_tick.filter(|_| {
                                hud_enabled && raw["capabilities"]["spiremind_hud_metrics"] == 1
                            });
                            self.begin(p, at, hud_enabled, hud_receive_tick);
                            if hud_enabled
                                && self.plan_wake.is_some()
                                && raw["capabilities"]["spiremind_plan"] == 1
                            {
                                self.latest.lock().unwrap().turn =
                                    Some(planning::TurnSlot::default());
                            }
                            // A screen request remains in flight without this reply.
                            // The Ack has no best, options, gameplay fields or score.
                            write_line(socket, &Ack::for_position(p, hud_enabled))?;
                            let obs = if self.native_current {
                                session.observe_native(&raw, p)
                            } else {
                                session.observe(&raw, p)
                            };
                            match obs {
                                Ok(observation) => self.queue(Job {
                                    position: p,
                                    received: at,
                                    observation,
                                }),
                                Err(e) => {
                                    let context = observation::context(&raw).ok();
                                    let native_combat = self.native_current
                                        && context == Some(crate::contract::Context::Combat);
                                    let code = e.code;
                                    let mut event = blocked(e);
                                    let log = self
                                        .ancient_failures
                                        .lock()
                                        .unwrap()
                                        .annotate(&raw, &mut event);
                                    if !native_combat && log {
                                        self.record_block(
                                            &raw,
                                            p,
                                            "observation",
                                            code,
                                            event["observation_id"].as_str(),
                                        );
                                    }
                                    event["position"] = json!(p);
                                    event["context"] = json!(context);
                                    if native_combat {
                                        event["source"] = json!("advisor_tcp");
                                        event["observation"] = json!(native_current::PROFILE);
                                        if let Ok(board) = native_current::project_frame(&raw) {
                                            event["observation_id"] =
                                                json!(observation_id(&Observation {
                                                    board,
                                                    context: crate::contract::Context::Combat,
                                                }));
                                        }
                                    }
                                    if log {
                                        self.terminal.emit(&event);
                                    }
                                    // Unsupported/ill-formed screens may have no lease.
                                    let mut latest = self.latest.lock().unwrap();
                                    if hud_enabled && context.is_some() {
                                        latest.observation_blocked = true;
                                        latest.hud_result = hud::result(p, &event);
                                    } else {
                                        *latest = Latest::default();
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn write_line(socket: &mut impl Write, message: &impl serde::Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(message).expect("serializable Advisor reply");
    line.push(b'\n');
    socket.write_all(&line).map_err(|_| link_error())
}

fn link_error() -> Failure {
    Failure::new(
        "transport",
        "Advisor connection ended or exceeded a frame/IO limit",
    )
}

pub struct LiveProducer<'a> {
    pub build: &'a str,
    pub native_current: bool,
    pub hud_plan: bool,
    pub hud_lethal: bool,
}

pub fn run(
    models: model::LiveModels,
    port: u16,
    ttl_ms: u64,
    json_output: bool,
    capture: Option<PathBuf>,
    blocked_corpus: Option<PathBuf>,
    producer: LiveProducer<'_>,
) -> Result<()> {
    if let Some(path) = capture.as_deref() {
        fs::create_dir_all(path)
            .map_err(|_| Failure::new("capture_io", "Cannot create capture directory"))?;
    }
    let live = Arc::new(Live {
        native_current: producer.native_current,
        latest: Mutex::new(Latest::default()),
        cache: Mutex::new(None),
        ancient_failures: Mutex::default(),
        blocked_corpus: Mutex::new(
            blocked_corpus
                .map(diagnostics::Corpus::new)
                .transpose()
                .map_err(|_| {
                    Failure::new(
                        "capture_io",
                        "Blocked corpus must be a new writable directory",
                    )
                })?,
        ),
        wake: Condvar::new(),
        trace_lethal: capture.is_some()
            && producer.hud_lethal
            && (json_output || !io::stdout().is_terminal()),
        plan_wake: (producer.hud_plan || producer.hud_lethal).then(Condvar::new),
        terminal: Terminal {
            json: json_output || !io::stdout().is_terminal(),
        },
        ttl: Duration::from_millis(ttl_ms),
    });
    if producer.hud_plan || producer.hud_lethal {
        let planner = Arc::clone(&live);
        thread::Builder::new()
            .name("turn-preview".into())
            .spawn(move || {
                planning::display_worker(&planner, producer.hud_plan, producer.hud_lethal)
            })
            .map_err(|_| Failure::new("worker", "Cannot start preview worker"))?;
    }
    let worker = Arc::clone(&live);
    thread::Builder::new()
        .name("instinct-live".into())
        .spawn(move || worker.worker(models, capture))
        .map_err(|_| Failure::new("worker", "Cannot start inference worker"))?;
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    live.terminal.emit(&json!({"schema_version":1,"status":"waiting","reason":format!("Waiting for Spire Mentor on {address}")}));
    let mut session_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    loop {
        if let Ok(socket) = TcpStream::connect_timeout(&address, RECONNECT) {
            session_id += 1;
            let reason = live.connection(socket, session_id, producer.build).err();
            live.clear(&mut live.latest.lock().unwrap(), "disconnect");
            if let Some(error) = reason {
                if matches!(
                    error.code,
                    "lease_not_supported"
                        | "producer_mismatch"
                        | "incompatible_game_version"
                        | "producer_profile"
                ) {
                    return Err(error);
                }
                live.terminal.emit(&blocked(error));
            }
        }
        thread::sleep(RECONNECT);
    }
}

fn read_capture(path: &Path) -> Result<Value> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|f| f.take(MAX_FRAME as u64 + 1).read_to_end(&mut bytes))
        .map_err(|_| Failure::new("capture_io", "Cannot read capture file"))?;
    if bytes.len() > MAX_FRAME {
        return Err(observation::schema("bounded capture size"));
    }
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| observation::schema("capture JSON"))?;
    if value["kind"] == "blocked_diagnostic" {
        return Err(Failure::new(
            "diagnostic_not_replayable",
            "A blocked diagnostic is not a validated observation",
        ));
    }
    Ok(value)
}

pub use observation::live_build as check_version;

pub fn release_build(path: &Path) -> Result<String> {
    let value = read_capture(path)?;
    let version = observation::string(&value, "version")?;
    check_version(version)?;
    let commit = observation::string(&value, "commit")?;
    if !matches!(
        (version, commit),
        ("v0.111.0", "41cef1ea") | ("v0.111.1", "cc1f9462")
    ) {
        return Err(Failure::new(
            "incompatible_game_version",
            "Unverified release_info.json version and commit pair",
        ));
    }
    Ok(version.to_owned())
}

pub fn sanitize_file(input: &Path, output: &Path) -> Result<Value> {
    let raw = read_capture(input)?;
    let o = sanitize_capture(&raw)?;
    if o.board["map"].is_null() {
        return Err(Failure::new(
            "missing_visible_map",
            "Capture must contain a visible map",
        ));
    }
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(output)
        .map_err(|_| Failure::new("capture_io", "Cannot create new sanitized capture file"))?;
    serde_json::to_writer(&mut file, &o.board)
        .map_err(|_| Failure::new("capture_io", "Cannot save sanitized capture"))?;
    Ok(
        json!({"schema_version":1,"status":"sanitized","context":o.context,"state_id":o.board["state_id"]}),
    )
}

fn sanitize_capture(raw: &Value) -> Result<Observation> {
    if raw["advice_for"] == "combat_choice" {
        combat_choice::sanitize(raw)
    } else if raw.get("native_current").is_some() {
        native_current::sanitize(raw)
    } else {
        observation::sanitize(raw, observation::context(raw)?)
    }
}

fn advise(models: &mut model::LiveModels, obs: &Observation) -> Result<Value> {
    let character = model::observed_character(&obs.board["run_state"])?;
    let net = models.selected(character)?;
    if obs.context == crate::contract::Context::CombatChoice {
        combat_choice::advise(net, obs)
    } else {
        engine::advise(net, obs)
    }
}

pub fn replay(mut models: model::LiveModels, files: &[PathBuf]) -> Result<(Value, bool)> {
    let mut ok = true;
    let mut times = Vec::new();
    let mut results = Vec::new();
    for (index, path) in files.iter().enumerate() {
        let raw = read_capture(path)?;
        let at = Instant::now();
        let obs = sanitize_capture(&raw)?;
        let p = Position {
            session: 0,
            state_id: observation::number(&obs.board, "state_id", i64::MAX as u64)?,
            request_id: 0,
        };
        let mut value = decorate(
            advise(&mut models, &obs).unwrap_or_else(|e| {
                ok = false;
                blocked(e)
            }),
            &obs,
            p,
            "replay",
        );
        let ms = at.elapsed().as_secs_f64() * 1000.0;
        value["observation_id"] = json!(observation_id(&obs));
        if value["status"] == "ok" {
            times.push(ms);
        }
        value["replay_to_result_ms"] = json!(ms);
        value["replay_index"] = json!(index);
        results.push(value);
    }
    times.sort_by(f64::total_cmp);
    let percent = |p: usize| {
        if times.is_empty() {
            None
        } else {
            Some(times[(p * times.len()).div_ceil(100) - 1])
        }
    };
    Ok((
        json!({"schema_version":1,"source":"replay","status":if ok{"ok"}else{"partial"},"scored_latency":{"count":times.len(),"p50_ms":percent(50),"p95_ms":percent(95)},"observations":results}),
        ok,
    ))
}
