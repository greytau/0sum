//! The game-agnostic engine (PHASE2 §9): the `Game` trait, replay-as-verify,
//! signed append, and `apply_chain` (issue #8's seam). No I/O lives here.

pub mod hw;
pub mod keys;
pub mod log;
pub mod slots;

use std::fmt::{self, Debug};
use std::ops::RangeInclusive;

use ed25519_dalek::{SigningKey, VerifyingKey};
use rand::rngs::StdRng;
use serde::de::DeserializeOwned;
use serde::Serialize;

use keys::Secrets;
use log::{Body, Entry, Genesis, Hex, Hex32, Register, Seat, Session, VERSION};

pub struct SessionInfo {
    pub session_id: String,
    pub seats: Vec<String>,
}

pub trait Game: 'static {
    const ID: &'static str;
    const DEFAULT_RULESET: &'static str;
    type Rules: Serialize + DeserializeOwned + Clone + PartialEq;
    type State: Clone;
    type Move: Clone + Debug + PartialEq;
    /// Must be `#[serde(deny_unknown_fields)]`: replay parses it strictly.
    type Event: Serialize + DeserializeOwned + Clone + Debug;
    /// Render format ids this game draws; matched by [`resolve_format`].
    const FORMATS: &'static [&'static str] = &["default"];

    /// How many seats a session may have.
    fn seats() -> RangeInclusive<usize> {
        2..=MAX_SEATS
    }

    /// The format used when neither `--format` nor `ZEROSUM_FORMAT` picks one.
    fn default_format(_tty: bool, _no_color: bool) -> &'static str {
        Self::FORMATS[0]
    }

    fn ruleset(name: &str) -> Result<Self::Rules, String>;
    fn rules_name(rules: &Self::Rules) -> &str;
    /// One line for new/register output.
    fn describe(rules: &Self::Rules) -> String;
    fn initial(rules: Self::Rules, info: &SessionInfo) -> Self::State;
    fn parse_moves(tokens: &[String]) -> Result<Vec<Self::Move>, String>;

    /// THE rules engine: validate `ev` by `author` against `state`, then apply
    /// it. Used identically by live play and by verify-replay. Err = illegal.
    fn fold(state: &mut Self::State, author: usize, ev: &Self::Event) -> Result<(), String>;

    /// Turn a player's intent into events (may consume ctx.rng / ctx.secrets).
    fn plan(
        state: &Self::State,
        me: usize,
        mv: &Self::Move,
        ctx: &mut Ctx,
    ) -> Result<Vec<Self::Event>, String>;

    /// Next protocol entry this seat owes right now.
    fn duty(_state: &Self::State, _me: usize, _ctx: &Ctx) -> Option<Self::Event> {
        None
    }

    /// `None` = nobody (protocol wait / game over).
    fn to_move(state: &Self::State) -> Option<usize>;

    /// May `me` make a human move now? The default is `to_move`'s answer;
    /// a game with a simultaneous phase overrides it.
    fn may_move(st: &Self::State, me: usize, names: &[String]) -> Result<(), String> {
        match Self::to_move(st) {
            Some(p) if p == me => Ok(()),
            Some(o) => Err(format!("it's {}'s turn, not yours", names[o])),
            None => Err(format!("waiting on {}", Self::waiting(st, names))),
        }
    }
    fn winner(state: &Self::State) -> Option<usize>;

    /// Who or what the table is waiting on when `to_move` is `None` mid-game.
    fn waiting(_state: &Self::State, _names: &[String]) -> String {
        "the other players".into()
    }

    fn narrate(
        before: &Self::State,
        author: usize,
        ev: &Self::Event,
        after: &Self::State,
        names: &[String],
    ) -> Vec<String>;
    fn render(
        state: &Self::State,
        names: &[String],
        me: Option<usize>,
        ctx: Option<&Ctx>,
    ) -> String;

    /// `render` in a resolved format. Display only: never touches the log.
    /// `header` is the other seats' real names when `names` is masked (R7),
    /// for a format whose header is the one place they may print.
    fn render_as(
        state: &Self::State,
        names: &[String],
        me: Option<usize>,
        ctx: Option<&Ctx>,
        _format: Format,
        _header: Option<&str>,
    ) -> String {
        Self::render(state, names, me, ctx)
    }

    /// The author's own event in words, for `your last move:` (A4).
    /// `None` = a protocol entry, not something a human chose.
    fn recap(before: &Self::State, ev: &Self::Event, names: &[String]) -> Option<String>;

    /// On a finished game, the line any `play` prints before showing the table
    /// and succeeding (Farkle, as in phase 1). `None` = a move on a finished
    /// game fails with "the game is over".
    fn game_over(_state: &Self::State, _names: &[String]) -> Option<String> {
        None
    }

    /// Where in the game `before` is, e.g. `round 2`, to place a recap.
    fn moment(_before: &Self::State) -> Option<String> {
        None
    }
}

/// A resolved render format (render formats R3): an id from the game's
/// `FORMATS`, and whether color escapes are allowed (`NO_COLOR` unset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub id: &'static str,
    pub color: bool,
}

/// What the seat's shell asked for. The engine resolves it; nothing is stored.
pub struct FormatPrefs<'a> {
    pub flag: Option<&'a str>,
    pub env: Option<&'a str>,
    pub tty: bool,
    pub no_color: bool,
}

/// Exact, ASCII case-insensitive, no trimming, no prefixes (H7). Returns the
/// game's own `&'static str`, never the caller's text.
pub fn match_format<G: Game>(id: &str) -> Option<&'static str> {
    G::FORMATS
        .iter()
        .copied()
        .find(|f| f.eq_ignore_ascii_case(id))
}

/// `--format` beats `ZEROSUM_FORMAT` beats the game's default. An unknown
/// flag is an error; an unknown env value silently falls back (a flag is a
/// request, the env a preference).
pub fn resolve_format<G: Game>(p: &FormatPrefs) -> Result<Format, String> {
    let id = match p.flag {
        Some(f) => match_format::<G>(f).ok_or_else(|| {
            format!(
                "{} has no `{}` format ({})",
                G::ID,
                escape(f),
                G::FORMATS.join(", ")
            )
        })?,
        None => p
            .env
            .and_then(match_format::<G>)
            .unwrap_or_else(|| G::default_format(p.tty, p.no_color)),
    };
    Ok(Format {
        id,
        color: !p.no_color,
    })
}

/// Everything a seat's run brings from outside: its secrets, its entropy, and
/// the clock (unix seconds, stamped as each appended entry's `ts`).
pub struct Ctx {
    pub secrets: Secrets,
    pub rng: StdRng,
    pub now: u64,
}

pub struct Table<G: Game> {
    pub session_id: String,
    pub rules: G::Rules,
    pub names: Vec<String>,
    pub seats: Vec<String>,
    pub keys: Vec<Option<VerifyingKey>>,
    pub state: G::State,
    pub head: Hex32,
    /// Per seat: the last thing that seat chose to do, in words.
    pub last_move: Vec<Option<String>>,
}

impl<G: Game> Table<G> {
    pub fn started(&self) -> bool {
        self.keys.iter().all(Option::is_some)
    }

    pub fn seat_of(&self, key: &VerifyingKey) -> Option<usize> {
        self.keys.iter().position(|k| k.as_ref() == Some(key))
    }

    /// `your last move: …` plus the head, printed on every invocation so a
    /// rolled-back log is visible to the human, not only to the mark (A4).
    pub fn recap_line(&self, seat: usize) -> String {
        match &self.last_move[seat] {
            Some(words) => format!("your last move: {words}"),
            None => "your last move: none yet".into(),
        }
    }

    fn note_move(&mut self, seat: usize, seq: u64, words: String, at: Option<String>) {
        let tag = match at {
            Some(at) => format!("{at}, seq {seq}"),
            None => format!("seq {seq}"),
        };
        self.last_move[seat] = Some(format!("{words} ({tag})"));
    }

    pub fn unregistered(&self) -> Vec<&str> {
        self.keys
            .iter()
            .zip(&self.names)
            .filter(|(k, _)| k.is_none())
            .map(|(_, n)| n.as_str())
            .collect()
    }
}

#[derive(Debug, PartialEq)]
pub struct Broken {
    pub seq: u64,
    pub reason: String,
}

/// File-derived text, made inert for a terminal (A6): every char through
/// `char::escape_debug`, newlines included, so file text can neither emit a
/// control sequence nor forge an output line. Quotes alone pass through:
/// they're harmless, and `doesn\'t` in every BROKEN line helps nobody.
pub fn escape(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\'' | '"' => c.to_string(),
            c => c.escape_debug().to_string(),
        })
        .collect()
}

impl fmt::Display for Broken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BROKEN at seq {}: {}", self.seq, escape(&self.reason))
    }
}

fn broken<T>(seq: u64, reason: impl Into<String>) -> Result<T, Broken> {
    Err(Broken {
        seq,
        reason: reason.into(),
    })
}

pub const MAX_SEATS: usize = 8;

/// `^[A-Za-z0-9][A-Za-z0-9 _.-]{0,23}$` (A6): names reach other players'
/// terminals, so they carry no escapes, quotes or shell metacharacters.
pub fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    (1..=24).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|&c| c.is_ascii_alphanumeric() || b" _.-".contains(&c))
}

/// `need exactly 2 players` or `need 2 to 8 players`.
pub fn seat_range_error(seats: &RangeInclusive<usize>) -> String {
    if seats.start() == seats.end() {
        format!("need exactly {} players", seats.start())
    } else {
        format!("need {} to {} players", seats.start(), seats.end())
    }
}

/// The game's seat range; names match [`valid_name`] and are unique
/// case-insensitively (register matches names case-insensitively, so
/// `Alice`/`alice` would deadlock a seat).
pub fn check_roster(names: &[String], seats: RangeInclusive<usize>) -> Result<(), String> {
    if !seats.contains(&names.len()) {
        return Err(seat_range_error(&seats));
    }
    for (i, n) in names.iter().enumerate() {
        if !valid_name(n) {
            return Err(format!(
                "player {} name `{n}` isn't allowed (1-24 of A-Z a-z 0-9 space _ . -, starting with a letter or digit)",
                i + 1
            ));
        }
        if names[..i].iter().any(|m| m.eq_ignore_ascii_case(n)) {
            return Err(format!(
                "two players are named `{n}` (names must differ ignoring case)"
            ));
        }
    }
    Ok(())
}

/// A fresh session holding only its (unsigned) genesis.
pub fn new_session<G: Game>(
    sid: &str,
    rules: &G::Rules,
    names: &[String],
    nonce: [u8; 16],
    ts: u64,
) -> Result<Session, String> {
    check_roster(names, G::seats())?;
    let genesis = Genesis {
        session_id: sid.to_string(),
        game: G::ID.to_string(),
        ruleset: serde_json::to_value(rules).map_err(|e| format!("serialize ruleset: {e}"))?,
        roster: names
            .iter()
            .enumerate()
            .map(|(i, n)| Seat {
                seat: format!("p{}", i + 1),
                name: n.clone(),
            })
            .collect(),
        nonce: Hex(nonce),
    };
    Ok(Session {
        version: VERSION,
        session_id: sid.to_string(),
        log: vec![Entry::genesis(ts, genesis)],
    })
}

/// The game id a session claims, read from its genesis.
pub fn genesis_game(s: &Session) -> Result<&str, Broken> {
    match s.log.first().map(|e| &e.body) {
        Some(Body::Genesis(g)) => Ok(&g.game),
        Some(_) => broken(0, "first entry isn't genesis"),
        None => broken(0, "empty log"),
    }
}

/// `head <seq>:<first 12 hex>` — the out-of-band rollback check (§12.2).
pub fn head_line(s: &Session) -> String {
    let last = s.log.last().expect("a loaded session has genesis");
    format!("head {}:{}", last.seq, &hex::encode(last.hash.0)[..12])
}

/// Full §3.4 replay. Every command runs this before acting.
pub fn replay<G: Game>(s: &Session) -> Result<Table<G>, Broken> {
    replay_inner(s, None)
}

/// Replay that also narrates every entry, for `verify`.
pub fn replay_narrated<G: Game>(s: &Session, out: &mut Vec<String>) -> Result<Table<G>, Broken> {
    replay_inner(s, Some(out))
}

fn check_envelope(i: u64, e: &Entry, prev: &Hex32) -> Result<(), Broken> {
    if e.seq != i {
        return broken(i, format!("seq is {}, expected {i}", e.seq));
    }
    if e.prev != *prev {
        return broken(i, "prev doesn't match the previous entry's hash");
    }
    if e.hash != e.recompute_hash() {
        return broken(i, "hash doesn't match the entry's contents");
    }
    Ok(())
}

fn replay_inner<G: Game>(
    s: &Session,
    mut out: Option<&mut Vec<String>>,
) -> Result<Table<G>, Broken> {
    if s.version != VERSION {
        return broken(0, format!("version {}, expected {VERSION}", s.version));
    }
    let first = s.log.first().ok_or(Broken {
        seq: 0,
        reason: "empty log".into(),
    })?;
    check_envelope(0, first, &Hex([0; 32]))?;
    let Body::Genesis(g) = &first.body else {
        return broken(0, "first entry isn't genesis");
    };
    if first.author.is_some() || first.sig.is_some() {
        return broken(0, "genesis must have no author and no signature");
    }
    if g.game != G::ID {
        return broken(0, format!("game is `{}`, not `{}`", g.game, G::ID));
    }
    if g.session_id != s.session_id {
        return broken(
            0,
            format!(
                "genesis session id {} doesn't match the file's {}",
                g.session_id, s.session_id
            ),
        );
    }
    let rules: G::Rules = serde_json::from_value(g.ruleset.clone())
        .or_else(|e| broken(0, format!("ruleset doesn't parse: {e}")))?;
    let builtin = G::ruleset(G::rules_name(&rules)).or_else(|e| broken(0, e))?;
    if rules != builtin {
        return broken(
            0,
            format!(
                "ruleset `{}` differs from the built-in one of that name",
                G::rules_name(&rules)
            ),
        );
    }
    let names: Vec<String> = g.roster.iter().map(|r| r.name.clone()).collect();
    let seats: Vec<String> = g.roster.iter().map(|r| r.seat.clone()).collect();
    check_roster(&names, G::seats()).or_else(|e| broken(0, e))?;
    let names: Vec<String> = names.iter().map(|n| escape(n)).collect();
    if seats
        .iter()
        .enumerate()
        .any(|(i, id)| *id != format!("p{}", i + 1))
    {
        return broken(0, "seat ids must be p1..pN in order");
    }
    let info = SessionInfo {
        session_id: s.session_id.clone(),
        seats: seats.clone(),
    };
    if let Some(out) = out.as_deref_mut() {
        let roster: Vec<String> = g
            .roster
            .iter()
            .map(|r| format!("{} {}", r.seat, escape(&r.name)))
            .collect();
        out.push(format!(
            "{:>4}  genesis: {}; seats: {}",
            0,
            G::describe(&rules),
            roster.join(", ")
        ));
    }
    let mut t = Table::<G> {
        session_id: s.session_id.clone(),
        state: G::initial(rules.clone(), &info),
        rules,
        keys: vec![None; seats.len()],
        last_move: vec![None; names.len()],
        names,
        seats,
        head: first.hash,
    };

    for (i, e) in s.log.iter().enumerate().skip(1) {
        let i = i as u64;
        check_envelope(i, e, &t.head)?;
        let author = e
            .author
            .as_deref()
            .ok_or(Broken {
                seq: i,
                reason: "entry has no author".into(),
            })?
            .to_string();
        match &e.body {
            Body::Genesis(_) => return broken(i, "a second genesis"),
            Body::Register(r) => {
                if r.seat != author {
                    return broken(i, "a seat can only register itself");
                }
                let seat = t.seats.iter().position(|id| *id == r.seat).ok_or(Broken {
                    seq: i,
                    reason: format!("no seat `{}`", r.seat),
                })?;
                if t.keys[seat].is_some() {
                    return broken(i, format!("seat {} registered twice", r.seat));
                }
                let key = VerifyingKey::from_bytes(&r.pubkey.0)
                    .or_else(|_| broken(i, "pubkey isn't a valid point"))?;
                if t.seat_of(&key).is_some() {
                    return broken(i, "pubkey already belongs to another seat");
                }
                e.verify_sig(&key).or_else(|r| broken(i, r))?;
                t.keys[seat] = Some(key);
                t.note_move(seat, i, "registered".into(), None);
                if let Some(out) = out.as_deref_mut() {
                    out.push(format!(
                        "{i:>4}  {} registered (key {})",
                        t.names[seat],
                        &hex::encode(r.pubkey.0)[..12]
                    ));
                }
            }
            Body::Game(v) => {
                if !t.started() {
                    return broken(i, "game move before every seat registered");
                }
                let seat = t.seats.iter().position(|id| *id == author).ok_or(Broken {
                    seq: i,
                    reason: format!("no seat `{author}`"),
                })?;
                let key = t.keys[seat].expect("started implies registered");
                e.verify_sig(&key).or_else(|r| broken(i, r))?;
                let ev: G::Event = serde_json::from_value(v.clone())
                    .or_else(|e| broken(i, format!("event doesn't parse: {e}")))?;
                let before = out.is_some().then(|| t.state.clone());
                let recap = G::recap(&t.state, &ev, &t.names).map(|w| (w, G::moment(&t.state)));
                G::fold(&mut t.state, seat, &ev).or_else(|r| broken(i, r))?;
                if let Some((words, at)) = recap {
                    t.note_move(seat, i, words, at);
                }
                if let (Some(out), Some(before)) = (out.as_deref_mut(), before) {
                    for line in G::narrate(&before, seat, &ev, &t.state, &t.names) {
                        out.push(format!("{i:>4}  {line}"));
                    }
                }
            }
        }
        t.head = e.hash;
    }
    Ok(t)
}

/// Sign and append a `register` for `seat`.
pub fn append_register<G: Game>(
    s: &mut Session,
    t: &mut Table<G>,
    seat: usize,
    sk: &SigningKey,
    ts: u64,
) -> Result<(), String> {
    let key = sk.verifying_key();
    if t.keys[seat].is_some() {
        return Err(format!("`{}` has already registered", t.names[seat]));
    }
    if t.seat_of(&key).is_some() {
        return Err("that key already belongs to another seat".into());
    }
    let body = Body::Register(Register {
        seat: t.seats[seat].clone(),
        pubkey: Hex(key.to_bytes()),
    });
    let seq = s.log.len() as u64;
    let e = Entry::signed(seq, ts, &t.seats[seat], t.head, body, sk);
    t.head = e.hash;
    s.log.push(e);
    t.keys[seat] = Some(key);
    t.note_move(seat, seq, "registered".into(), None);
    Ok(())
}

/// Fold FIRST (on a copy, so an illegal event leaves no trace), then push the
/// signed entry.
pub fn append<G: Game>(
    s: &mut Session,
    t: &mut Table<G>,
    author: usize,
    ev: G::Event,
    sk: &SigningKey,
    ts: u64,
) -> Result<(), String> {
    debug_assert_eq!(t.keys[author], Some(sk.verifying_key()));
    let mut next = t.state.clone();
    G::fold(&mut next, author, &ev)?;
    let recap = G::recap(&t.state, &ev, &t.names).map(|w| (w, G::moment(&t.state)));
    let body = Body::Game(serde_json::to_value(&ev).map_err(|e| format!("serialize event: {e}"))?);
    let seq = s.log.len() as u64;
    let e = Entry::signed(seq, ts, &t.seats[author], t.head, body, sk);
    t.head = e.hash;
    s.log.push(e);
    t.state = next;
    if let Some((words, at)) = recap {
        t.note_move(author, seq, words, at);
    }
    Ok(())
}

pub struct Step<G: Game> {
    pub author: usize,
    pub event: G::Event,
    pub before: G::State,
    pub after: G::State,
}

pub struct Chain<G: Game> {
    pub steps: Vec<Step<G>>,
    pub failure: Option<String>,
}

fn push_step<G: Game>(
    s: &mut Session,
    t: &mut Table<G>,
    me: usize,
    ev: G::Event,
    ctx: &Ctx,
    sk: &SigningKey,
    steps: &mut Vec<Step<G>>,
) -> Result<(), String> {
    let before = t.state.clone();
    append(s, t, me, ev.clone(), sk, ctx.now)?;
    steps.push(Step {
        author: me,
        event: ev,
        before,
        after: t.state.clone(),
    });
    Ok(())
}

/// Duties one seat may owe back to back. Real games owe a handful; a `duty`
/// that never settles would otherwise loop forever.
pub const MAX_DUTIES: usize = 64;

fn run_duties<G: Game>(
    s: &mut Session,
    t: &mut Table<G>,
    me: usize,
    ctx: &Ctx,
    sk: &SigningKey,
    steps: &mut Vec<Step<G>>,
) -> Result<(), String> {
    for _ in 0..MAX_DUTIES {
        let Some(ev) = G::duty(&t.state, me, ctx) else {
            return Ok(());
        };
        push_step(s, t, me, ev, ctx, sk, steps)?;
    }
    match G::duty(&t.state, me, ctx) {
        None => Ok(()),
        Some(_) => Err(format!(
            "{} still owes a duty after {MAX_DUTIES} in a row; refusing to append more (a bug in {})",
            t.names[me],
            G::ID
        )),
    }
}

/// Issue #8's seam, generalized. No I/O, no printing, no entropy of its own.
/// The legal prefix persists; a turn-ending move halts the chain via the
/// `may_move` check and a win via the `winner` check.
pub fn apply_chain<G: Game>(
    s: &mut Session,
    t: &mut Table<G>,
    me: usize,
    moves: &[G::Move],
    ctx: &mut Ctx,
    sk: &SigningKey,
) -> Chain<G> {
    let mut steps = Vec::new();
    let failure = (|| {
        run_duties(s, t, me, ctx, sk, &mut steps)?;
        for mv in moves {
            if G::winner(&t.state).is_some() {
                return Err("the game is over".to_string());
            }
            G::may_move(&t.state, me, &t.names)?;
            for ev in G::plan(&t.state, me, mv, ctx)? {
                push_step(s, t, me, ev, ctx, sk, &mut steps)?;
            }
            run_duties(s, t, me, ctx, sk, &mut steps)?;
        }
        Ok(())
    })()
    .err();
    Chain { steps, failure }
}

#[cfg(test)]
pub(crate) mod testkit {
    use super::*;
    use keys::Password;
    use rand::SeedableRng;

    /// The fixed clock tests hand the engine.
    pub const NOW: u64 = 1_700_000_000;

    pub const PASSWORDS: [&str; 3] = [
        "TEST01-AAAAAAAAAAAAAAAAAAAAAAAAAA",
        "TEST01-BBBBBBBBBBBBBBBBBBBBBBBBBB",
        "TEST01-CCCCCCCCCCCCCCCCCCCCCCCCCC",
    ];

    pub struct Player {
        pub ctx: Ctx,
        pub sk: SigningKey,
    }

    pub fn player(seat: usize) -> Player {
        let secrets = Secrets::from_password(&Password::parse(PASSWORDS[seat]).unwrap());
        Player {
            sk: secrets.signing_key(),
            ctx: Ctx {
                secrets,
                rng: StdRng::seed_from_u64(seat as u64),
                now: NOW,
            },
        }
    }

    /// An in-memory TEST01 session with every seat registered.
    pub fn seated<G: Game>(rules: &G::Rules, names: &[&str]) -> (Session, Table<G>, Vec<Player>) {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let mut s = new_session::<G>("TEST01", rules, &names, [0; 16], NOW).unwrap();
        let mut t = replay::<G>(&s).unwrap();
        let players: Vec<Player> = (0..names.len()).map(player).collect();
        for (seat, p) in players.iter().enumerate() {
            append_register(&mut s, &mut t, seat, &p.sk, NOW).unwrap();
        }
        (s, t, players)
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::{player, seated, NOW};
    use super::*;
    use crate::farkle::ruleset::RuleSet;
    use crate::farkle::tests::{best_keep, roll_with, seed_where};
    use crate::farkle::{Event, Farkle, Move};
    use rand::SeedableRng;
    use serde_json::json;

    /// genesis, 2 registers, Alice: rolled, kept, banked; Bob: rolled.
    fn played() -> Session {
        let rules = RuleSet::kcd();
        let seed = seed_where(&rules, |scores| scores);
        let (mut s, mut t, mut players) = seated::<Farkle>(&rules, &["Alice", "Bob"]);
        players[0].ctx.rng = StdRng::seed_from_u64(seed);
        let keep = best_keep(&roll_with(seed, 6), &rules);
        let p = &mut players[0];
        let c = apply_chain(
            &mut s,
            &mut t,
            0,
            &[Move::Roll, Move::Keep(keep), Move::Bank],
            &mut p.ctx,
            &p.sk,
        );
        assert_eq!(c.failure, None);
        let p = &mut players[1];
        let c = apply_chain(&mut s, &mut t, 1, &[Move::Roll], &mut p.ctx, &p.sk);
        assert_eq!(c.failure, None);
        assert_eq!(s.log.len(), 7);
        s
    }

    fn rehash(e: &mut Entry) {
        e.hash = e.recompute_hash();
    }

    fn resign(e: &mut Entry, seat: usize) {
        let author = e.author.clone().unwrap();
        *e = Entry::signed(
            e.seq,
            e.ts,
            &author,
            e.prev,
            e.body.clone(),
            &player(seat).sk,
        );
    }

    fn broken_at(s: &Session) -> Broken {
        replay::<Farkle>(s).err().expect("replay must fail")
    }

    #[test]
    fn untouched_log_verifies() {
        let s = played();
        let mut narr = Vec::new();
        let t = replay_narrated::<Farkle>(&s, &mut narr).unwrap();
        assert_eq!(t.head, s.log[6].hash);
        assert!(
            narr[0].contains("genesis: Farkle, ruleset kcd (target 4000); seats: p1 Alice, p2 Bob")
        );
        assert!(narr[3].contains("Alice rolled: "));
    }

    #[test]
    fn tamper_edit_is_a_hash_mismatch() {
        let mut s = played();
        s.log[3].body = Body::Game(json!({ "rolled": { "dice": [1, 1, 1, 1, 1, 1] } }));
        assert_eq!(
            broken_at(&s).to_string(),
            "BROKEN at seq 3: hash doesn't match the entry's contents"
        );
    }

    #[test]
    fn tamper_edit_with_rehash_fails_the_signature() {
        let mut s = played();
        s.log[3].body = Body::Game(json!({ "rolled": { "dice": [1, 1, 1, 1, 1, 1] } }));
        rehash(&mut s.log[3]);
        assert_eq!(
            broken_at(&s).to_string(),
            "BROKEN at seq 3: signature doesn't verify under the author's key"
        );
    }

    #[test]
    fn tamper_reattribution_fails_the_signature() {
        let mut s = played();
        s.log[6].author = Some("p1".into());
        rehash(&mut s.log[6]);
        assert_eq!(
            broken_at(&s).to_string(),
            "BROKEN at seq 6: signature doesn't verify under the author's key"
        );
    }

    #[test]
    fn tamper_deleting_a_middle_entry_breaks_the_chain() {
        let mut s = played();
        s.log.remove(4);
        assert_eq!(broken_at(&s).seq, 4);
        // Even renumbered and rehashed, the prev link gives it away.
        for (i, e) in s.log.iter_mut().enumerate().skip(4) {
            e.seq = i as u64;
            rehash(e);
        }
        assert_eq!(
            broken_at(&s).to_string(),
            "BROKEN at seq 4: prev doesn't match the previous entry's hash"
        );
    }

    #[test]
    fn tamper_unknown_field_fails_to_parse() {
        let mut v = serde_json::to_value(played()).unwrap();
        v["log"][3]["extra"] = json!(true);
        assert!(serde_json::from_value::<Session>(v.clone()).is_err());
        v["log"][3].as_object_mut().unwrap().remove("extra");
        v["mood"] = json!("sneaky");
        assert!(serde_json::from_value::<Session>(v).is_err());
    }

    #[test]
    fn tamper_unknown_field_inside_a_signed_event_fails_to_parse() {
        let mut s = played();
        s.log[5].body = Body::Game(json!({ "banked": { "points": 9000 } }));
        resign(&mut s.log[5], 0);
        let b = broken_at(&s);
        assert_eq!(b.seq, 5);
        assert!(b.reason.starts_with("event doesn't parse"), "{b}");
    }

    #[test]
    fn tamper_genesis_after_register_breaks_seq_1() {
        let mut s = played();
        let Body::Genesis(g) = &mut s.log[0].body else {
            unreachable!()
        };
        g.ruleset = serde_json::to_value(RuleSet::classic()).unwrap();
        assert_eq!(broken_at(&s).seq, 0);
        rehash(&mut s.log[0]);
        assert_eq!(
            broken_at(&s).to_string(),
            "BROKEN at seq 1: prev doesn't match the previous entry's hash"
        );
    }

    /// G6: a valid signature on an illegal move is still BROKEN.
    #[test]
    fn signed_illegal_move_is_rejected_by_fold() {
        let mut s = played();
        let mut st = replay::<Farkle>(&s).unwrap().state;
        let expected = Farkle::fold(&mut st, 0, &Event::Banked {}).unwrap_err();
        let body = Body::Game(serde_json::to_value(Event::Banked {}).unwrap());
        s.log.push(Entry::signed(
            7,
            0,
            "p1",
            s.log[6].hash,
            body,
            &player(0).sk,
        ));
        assert_eq!(
            broken_at(&s),
            Broken {
                seq: 7,
                reason: expected
            }
        );
    }

    fn register_p2_with(s: &mut Session, pubkey_of: usize, signer: usize) {
        s.log.truncate(2);
        let body = Body::Register(Register {
            seat: "p2".into(),
            pubkey: Hex(player(pubkey_of).sk.verifying_key().to_bytes()),
        });
        let prev = s.log[1].hash;
        s.log
            .push(Entry::signed(2, 0, "p2", prev, body, &player(signer).sk));
    }

    #[test]
    fn registering_needs_proof_of_possession() {
        let mut s = played();
        register_p2_with(&mut s, 2, 1);
        assert_eq!(
            broken_at(&s).to_string(),
            "BROKEN at seq 2: signature doesn't verify under the author's key"
        );
    }

    #[test]
    fn a_pubkey_cannot_serve_two_seats() {
        let mut s = played();
        register_p2_with(&mut s, 0, 0);
        assert_eq!(
            broken_at(&s).to_string(),
            "BROKEN at seq 2: pubkey already belongs to another seat"
        );
    }

    #[test]
    fn moves_before_everyone_registers_are_broken() {
        let mut s = played();
        s.log.remove(2);
        s.log.truncate(3);
        s.log[2].seq = 2;
        s.log[2].prev = s.log[1].hash;
        resign(&mut s.log[2], 0);
        assert_eq!(
            broken_at(&s).to_string(),
            "BROKEN at seq 2: game move before every seat registered"
        );
    }

    #[test]
    fn file_text_is_made_inert() {
        assert_eq!(
            escape("Bob\u{1b}[2J\nOK  9 entries"),
            "Bob\\u{1b}[2J\\nOK  9 entries"
        );
        assert_eq!(escape("doesn't \"x\" é ×"), "doesn't \"x\" é ×");
        let b = Broken {
            seq: 0,
            reason: "unknown field `\u{7}`".into(),
        };
        assert_eq!(b.to_string(), "BROKEN at seq 0: unknown field `\\u{7}`");
    }

    #[test]
    fn roster_rules_seats_and_names() {
        let names = |v: &[&str]| v.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let check = |n: &[String]| check_roster(n, 2..=MAX_SEATS);
        assert!(check(&names(&["Al Ice", "b.o_b-2"])).is_ok());
        assert!(check(&names(&["Alice", " Bob"])).is_err());
        assert!(check(&names(&["Alice", "Bob\u{1b}[31m"])).is_err());
        assert!(check(&names(&["Alice", "Bob;rm"])).is_err());
        assert!(check(&names(&["Alice", &"x".repeat(25)])).is_err());
        assert!(check(&names(&["Alice", &"x".repeat(24)])).is_ok());
        let nine: Vec<String> = (1..=9).map(|i| format!("P{i}")).collect();
        assert_eq!(check(&nine).unwrap_err(), "need 2 to 8 players");
        assert!(check(&nine[..8]).is_ok());
        assert_eq!(
            check_roster(&nine[..3], 2..=2).unwrap_err(),
            "need exactly 2 players"
        );
    }

    /// A6/A7 at verify: a doctored genesis is BROKEN, and its text is inert.
    #[test]
    fn verify_refuses_bad_names_and_doctored_rulesets() {
        let mut s = played();
        s.log.truncate(1);
        let Body::Genesis(g) = &mut s.log[0].body else {
            unreachable!()
        };
        g.roster[1].name = "Bob\u{1b}]0;pwned\u{7}".into();
        rehash(&mut s.log[0]);
        let b = broken_at(&s).to_string();
        assert!(
            b.starts_with("BROKEN at seq 0: player 2 name `Bob\\u{1b}]0;pwned\\u{7}`"),
            "{b}"
        );
        assert!(!b.contains('\u{1b}'));

        let mut s = played();
        s.log.truncate(1);
        let Body::Genesis(g) = &mut s.log[0].body else {
            unreachable!()
        };
        g.ruleset["target_score"] = json!(100);
        rehash(&mut s.log[0]);
        assert_eq!(
            broken_at(&s).to_string(),
            "BROKEN at seq 0: ruleset `kcd` differs from the built-in one of that name"
        );
    }

    fn push_register(s: &mut Session, seat: &str, author: &str, key_of: usize) {
        let body = Body::Register(Register {
            seat: seat.into(),
            pubkey: Hex(player(key_of).sk.verifying_key().to_bytes()),
        });
        let prev = s.log.last().unwrap().hash;
        let seq = s.log.len() as u64;
        s.log.push(Entry::signed(
            seq,
            0,
            author,
            prev,
            body,
            &player(key_of).sk,
        ));
    }

    /// A registered seat can't be taken over by a fresh key, before or after
    /// the game starts, and nobody registers a seat that isn't theirs or
    /// doesn't exist.
    #[test]
    fn a_seat_registers_once_and_only_itself() {
        let mut s = played();
        push_register(&mut s, "p2", "p2", 2);
        assert_eq!(
            broken_at(&s).to_string(),
            "BROKEN at seq 7: seat p2 registered twice"
        );
        let mut s = played();
        s.log.truncate(3);
        push_register(&mut s, "p1", "p1", 2);
        assert_eq!(
            broken_at(&s).to_string(),
            "BROKEN at seq 3: seat p1 registered twice"
        );
        let mut s = played();
        s.log.truncate(2);
        push_register(&mut s, "p2", "p1", 2);
        assert_eq!(
            broken_at(&s).to_string(),
            "BROKEN at seq 2: a seat can only register itself"
        );
        let mut s = played();
        s.log.truncate(2);
        push_register(&mut s, "p3", "p3", 2);
        assert_eq!(broken_at(&s).to_string(), "BROKEN at seq 2: no seat `p3`");

        let (mut s, mut t, _) = seated::<Farkle>(&RuleSet::kcd(), &["Alice", "Bob"]);
        assert_eq!(
            append_register(&mut s, &mut t, 1, &player(2).sk, NOW).unwrap_err(),
            "`Bob` has already registered"
        );
        assert_eq!(s.log.len(), 3);
    }

    /// A6: an unknown key or variant name carrying escapes is reported inert.
    #[test]
    fn unknown_names_in_a_signed_event_are_inert() {
        let mut s = played();
        s.log[6].body = Body::Game(json!({ "\u{1b}[2J\u{202e}rolled": {} }));
        resign(&mut s.log[6], 1);
        let b = broken_at(&s).to_string();
        assert!(
            b.starts_with(
                "BROKEN at seq 6: event doesn't parse: unknown variant `\\u{1b}[2J\\u{202e}rolled`"
            ),
            "{b}"
        );
        s.log[6].body = Body::Game(json!({ "rolled": { "dice": [1], "\u{7}\u{1b}]0;x": 1 } }));
        resign(&mut s.log[6], 1);
        let b = broken_at(&s).to_string();
        assert!(b.contains("unknown field `\\u{7}\\u{1b}]0;x`"), "{b}");
        assert!(!b.contains(['\u{1b}', '\u{7}', '\u{202e}']));
    }

    /// A7: verify bounds the roster and knows every ruleset name.
    #[test]
    fn verify_refuses_a_roster_out_of_bounds_or_an_unknown_ruleset() {
        let genesis_of = |edit: &dyn Fn(&mut Genesis)| {
            let mut s = played();
            s.log.truncate(1);
            let Body::Genesis(g) = &mut s.log[0].body else {
                unreachable!()
            };
            edit(g);
            rehash(&mut s.log[0]);
            broken_at(&s).to_string()
        };
        let solo = genesis_of(&|g| g.roster.truncate(1));
        assert_eq!(solo, "BROKEN at seq 0: need 2 to 8 players");
        let nine = genesis_of(&|g| {
            g.roster = (1..=9)
                .map(|i| Seat {
                    seat: format!("p{i}"),
                    name: format!("P{i}"),
                })
                .collect()
        });
        assert_eq!(nine, "BROKEN at seq 0: need 2 to 8 players");
        let renamed = genesis_of(&|g| g.ruleset["name"] = json!("kcd-but-mine"));
        assert!(
            renamed.starts_with("BROKEN at seq 0: unknown ruleset"),
            "{renamed}"
        );
    }

    /// R3/H7: a flag is matched exactly (ASCII case aside) and an unknown
    /// one is an error echoed inert; an unknown env value falls back silently.
    #[test]
    fn render_formats_resolve_flag_then_env_then_default() {
        let prefs = |flag, env| FormatPrefs {
            flag,
            env,
            tty: true,
            no_color: false,
        };
        let id = |flag, env| resolve_format::<Farkle>(&prefs(flag, env)).map(|f| f.id);
        assert_eq!(id(None, None), Ok("default"));
        assert_eq!(id(Some("DEFAULT"), None), Ok("default"));
        assert_eq!(id(None, Some("ledger")), Ok("default"));
        assert_eq!(
            id(Some("ledger"), Some("default")).unwrap_err(),
            "farkle has no `ledger` format (default)"
        );
        for near in [" default", "default ", "def", ""] {
            assert!(id(Some(near), None).is_err(), "{near:?}");
        }
        assert_eq!(
            id(Some("x\u{1b}[2J"), None).unwrap_err(),
            "farkle has no `x\\u{1b}[2J` format (default)"
        );
        let f = resolve_format::<Farkle>(&FormatPrefs {
            no_color: true,
            ..prefs(None, None)
        });
        assert_eq!(f.map(|f| f.color), Ok(false));
    }

    #[test]
    fn roster_names_must_differ_ignoring_case() {
        let names = |v: &[&str]| v.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let check = |n: &[String]| check_roster(n, 2..=MAX_SEATS);
        assert!(check(&names(&["Alice", "Bob"])).is_ok());
        assert!(check(&names(&["Alice", "alice"]))
            .unwrap_err()
            .contains("names must differ ignoring case"));
        assert!(check(&names(&["Alice"])).is_err());
        assert!(check(&names(&["Alice", " "])).is_err());
    }

    /// A game whose seats owe a duty until the count reaches the ruleset, a
    /// number; `runaway` = never.
    struct Runaway;

    impl Game for Runaway {
        const ID: &'static str = "runaway";
        const DEFAULT_RULESET: &'static str = "runaway";
        type Rules = String;
        type State = (Option<u64>, u64);
        type Move = ();
        type Event = u64;

        fn ruleset(name: &str) -> Result<String, String> {
            Ok(name.into())
        }
        fn rules_name(rules: &String) -> &str {
            rules
        }
        fn describe(_: &String) -> String {
            "Runaway".into()
        }
        fn initial(rules: String, _: &SessionInfo) -> Self::State {
            (rules.parse().ok(), 0)
        }
        fn parse_moves(_: &[String]) -> Result<Vec<()>, String> {
            Ok(Vec::new())
        }
        fn fold(st: &mut Self::State, _: usize, ev: &u64) -> Result<(), String> {
            if *ev != st.1 {
                return Err("out of order".into());
            }
            st.1 += 1;
            Ok(())
        }
        fn plan(_: &Self::State, _: usize, _: &(), _: &mut Ctx) -> Result<Vec<u64>, String> {
            Ok(Vec::new())
        }
        fn duty(st: &Self::State, _: usize, _: &Ctx) -> Option<u64> {
            (st.0 != Some(st.1)).then_some(st.1)
        }
        fn to_move(_: &Self::State) -> Option<usize> {
            None
        }
        fn winner(_: &Self::State) -> Option<usize> {
            None
        }
        fn narrate(
            _: &Self::State,
            _: usize,
            _: &u64,
            _: &Self::State,
            _: &[String],
        ) -> Vec<String> {
            Vec::new()
        }
        fn render(_: &Self::State, _: &[String], _: Option<usize>, _: Option<&Ctx>) -> String {
            String::new()
        }
        fn recap(_: &Self::State, _: &u64, _: &[String]) -> Option<String> {
            None
        }
    }

    #[test]
    fn a_runaway_duty_stops_at_the_cap_and_says_so() {
        let (mut s, mut t, mut players) = seated::<Runaway>(&"runaway".into(), &["Alice", "Bob"]);
        let p = &mut players[0];
        let c = apply_chain(&mut s, &mut t, 0, &[], &mut p.ctx, &p.sk);
        assert_eq!(
            c.failure.as_deref(),
            Some("Alice still owes a duty after 64 in a row; refusing to append more (a bug in runaway)")
        );
        assert_eq!(c.steps.len(), MAX_DUTIES);
        assert_eq!(s.log.len(), 3 + MAX_DUTIES);
        assert_eq!(replay::<Runaway>(&s).unwrap().state.1, MAX_DUTIES as u64);
    }

    #[test]
    fn duties_that_settle_at_the_cap_are_fine() {
        let (mut s, mut t, mut players) =
            seated::<Runaway>(&MAX_DUTIES.to_string(), &["Alice", "Bob"]);
        let p = &mut players[0];
        let c = apply_chain(&mut s, &mut t, 0, &[], &mut p.ctx, &p.sk);
        assert_eq!(c.failure, None);
        assert_eq!(c.steps.len(), MAX_DUTIES);
    }

    #[test]
    fn entries_carry_the_clock_they_are_handed() {
        let names = ["Alice".to_string(), "Bob".to_string()];
        let mut s = new_session::<Runaway>("TEST01", &"2".into(), &names, [0; 16], 11).unwrap();
        let mut t = replay::<Runaway>(&s).unwrap();
        let mut players = [player(0), player(1)];
        append_register(&mut s, &mut t, 0, &players[0].sk, 22).unwrap();
        append_register(&mut s, &mut t, 1, &players[1].sk, 33).unwrap();
        let p = &mut players[0];
        p.ctx.now = 44;
        assert_eq!(
            apply_chain(&mut s, &mut t, 0, &[], &mut p.ctx, &p.sk).failure,
            None
        );
        let ts: Vec<u64> = s.log.iter().map(|e| e.ts).collect();
        assert_eq!(ts, [11, 22, 33, 44, 44]);
        replay::<Runaway>(&s).unwrap();
    }
}
