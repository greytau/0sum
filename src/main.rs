//! `0sum` — provably-fair CLI games. Every session is a signed, hash-chained
//! log (docs/PHASE2.md); state is a replay of it through the game's `fold`.
//! This file is the CLI plus the registry: one `match` from game id to engine.

mod battleship;
mod engine;
mod farkle;
mod liars_dice;
mod storage;

use std::io::{self, IsTerminal, Write};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand};
use rand::rngs::{OsRng, StdRng};
use rand::{RngCore, SeedableRng};

use battleship::Battleship;
use engine::keys::{self, Password, Secrets};
use engine::log::Session;
use engine::{
    append_register, apply_chain, escape, genesis_game, head_line, hw, new_session, replay,
    replay_narrated, resolve_format, seat_range_error, Broken, Chain, Ctx, Format, FormatPrefs,
    Game, Table,
};
use farkle::Farkle;
use liars_dice::LiarsDice;
use storage::{LoadError, Store};

/// `writeln!` to a locked stdout, through [`out`].
macro_rules! say {
    ($($arg:tt)*) => {
        out(writeln!(io::stdout().lock(), $($arg)*))
    };
}

/// `writeln!` to stderr, ignoring failure: a closed stderr (`2>&1 | head`)
/// mustn't panic either, and there's nowhere left to report it.
macro_rules! warn {
    ($($arg:tt)*) => {
        drop(writeln!(io::stderr(), $($arg)*))
    };
}

static STDOUT_FAILED: AtomicBool = AtomicBool::new(false);

/// A closed pipe (`0sum play | head`) isn't an error: the run finishes what it
/// was doing (a save, a mark) without printing, and exits 0. Any other write
/// failure is reported once and makes the run exit 1, also only at the end.
fn out(written: io::Result<()>) {
    if let Err(e) = written {
        if e.kind() != io::ErrorKind::BrokenPipe && !STDOUT_FAILED.swap(true, Ordering::Relaxed) {
            warn!("error: writing stdout: {e}");
        }
    }
}

/// The clock the engine is handed: it never reads one itself.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Parser)]
#[command(
    name = "0sum",
    version,
    about = "Provably-fair CLI games you play against each other"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a new game session (prompts for players), print a session id.
    New {
        /// Which game: battleship (aliases bs, battleships), farkle, liars-dice (aliases liarsdice, ld).
        game: String,
        /// Ruleset variant (battleship: classic [default], notouch; farkle: kcd [default], classic; liars-dice: classic [default], natural).
        #[arg(long)]
        ruleset: Option<String>,
    },
    /// Claim a seat by name in a session, print that player's password.
    Register {
        session_id: String,
        name: String,
        /// Render format for this seat, baked into the printed `zs` hint
        /// (battleship: bridge, logbook, ledger).
        #[arg(long)]
        format: Option<String>,
    },
    /// Play with the password in ZEROSUM_PASSWORD. No moves = show status.
    /// Farkle: `roll`, `keep <dice...>`, `bank`; moves chain: `keep 5 5 roll`.
    /// Liar's Dice: `bid <qty> <face>`, `liar`, `spot` (one per call).
    /// Battleship: `place <ship> <square> <h|v> ...`, `place auto`, `ready`,
    /// `fire <square>` or just `<square>`; moves chain: `place auto ready`.
    Play {
        /// Render format for this run (overrides ZEROSUM_FORMAT).
        #[arg(long)]
        format: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        moves: Vec<String>,
    },
    /// Replay and check a session's whole signed log. No password needed.
    Verify { session_id: String },
}

const PASSWORD_ENV: &str = "ZEROSUM_PASSWORD";
/// A5: a shell variable passed per command, never exported, so the password
/// doesn't ride along into every child process's environment.
const LOAD_HINT: &str = r#"read -rs ZP; zs() { ZEROSUM_PASSWORD="$ZP" 0sum "$@"; }"#;
const FORMAT_ENV: &str = "ZEROSUM_FORMAT";

/// R3: `--format` baked into the hint as the matched id, never the argv text.
fn load_hint(format: Option<&str>) -> String {
    match format {
        None => LOAD_HINT.to_string(),
        Some(id) => format!(
            r#"read -rs ZP; zs() {{ ZEROSUM_PASSWORD="$ZP" {FORMAT_ENV}={id} 0sum "$@"; }}"#
        ),
    }
}

/// The seat's shell, read once. The engine resolves it per game.
struct Shell {
    env: Option<String>,
    tty: bool,
    no_color: bool,
}

impl Shell {
    fn read() -> Shell {
        Shell {
            env: std::env::var(FORMAT_ENV).ok().filter(|v| !v.is_empty()),
            tty: io::stdout().is_terminal(),
            no_color: std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
        }
    }

    fn prefs<'a>(&'a self, flag: Option<&'a str>) -> FormatPrefs<'a> {
        FormatPrefs {
            flag,
            env: self.env.as_deref(),
            tty: self.tty,
            no_color: self.no_color,
        }
    }
}

fn main() {
    let cli = Cli::parse();
    let store = Store::from_env();
    if let Some(w) = store.legacy_index_warning() {
        warn!("{w}");
    }
    let shell = Shell::read();
    let result = store.prepare().and_then(|()| match cli.command {
        Command::New { game, ruleset } => driver(&game)?.create(&store, ruleset.as_deref()),
        Command::Register {
            session_id,
            name,
            format,
        } => cmd_register(&store, &session_id, &name, &shell.prefs(format.as_deref())),
        Command::Play { format, moves } => split_format(format, moves)
            .and_then(|(format, moves)| cmd_play(&store, &moves, &shell.prefs(format.as_deref()))),
        Command::Verify { session_id } => cmd_verify(&store, &session_id),
    });
    if let Err(e) = result {
        warn!("error: {e}");
        std::process::exit(1);
    }
    if STDOUT_FAILED.load(Ordering::Relaxed) {
        std::process::exit(1);
    }
}

/// `--format <id>` may sit among the moves too; once, wherever it is.
fn split_format(
    mut format: Option<String>,
    moves: Vec<String>,
) -> Result<(Option<String>, Vec<String>), String> {
    let mut rest = Vec::with_capacity(moves.len());
    let mut it = moves.into_iter();
    while let Some(t) = it.next() {
        let id = if t == "--format" {
            it.next().ok_or("--format takes a format id")?
        } else if let Some(id) = t.strip_prefix("--format=") {
            id.to_string()
        } else {
            rest.push(t);
            continue;
        };
        if format.replace(id).is_some() {
            return Err("--format given twice".into());
        }
    }
    Ok((format, rest))
}

trait Driver {
    fn create(&self, store: &Store, ruleset: Option<&str>) -> Result<(), String>;
    fn register(
        &self,
        store: &Store,
        s: Session,
        name: &str,
        prefs: &FormatPrefs,
    ) -> Result<(), String>;
    fn play(
        &self,
        store: &Store,
        s: Session,
        pw: &Password,
        tokens: &[String],
        prefs: &FormatPrefs,
    ) -> Result<(), String>;
    fn verify(&self, s: &Session) -> Result<(), String>;
}

struct Engine<G>(PhantomData<G>);

fn driver(game: &str) -> Result<&'static dyn Driver, String> {
    match game.to_ascii_lowercase().as_str() {
        "farkle" => Ok(&Engine::<Farkle>(PhantomData)),
        "liars-dice" | "liarsdice" | "ld" => Ok(&Engine::<LiarsDice>(PhantomData)),
        "battleship" | "bs" | "battleships" => Ok(&Engine::<Battleship>(PhantomData)),
        other => Err(format!(
            "unknown game `{}` (available: battleship, farkle, liars-dice)",
            escape(other)
        )),
    }
}

fn load(store: &Store, sid: &str) -> Result<Session, String> {
    store.load(sid).map_err(|e| e.message().to_string())
}

fn refuse_broken(sid: &str, b: Broken) -> String {
    format!("session {sid} is {b} — refusing to append (see `0sum verify {sid}`)")
}

fn session_driver(s: &Session) -> Result<&'static dyn Driver, String> {
    let game = genesis_game(s).map_err(|b| refuse_broken(&s.session_id, b))?;
    driver(game)
}

fn cmd_register(store: &Store, sid: &str, name: &str, prefs: &FormatPrefs) -> Result<(), String> {
    let sid = keys::parse_sid(sid)?;
    let _lock = store.lock(&sid)?;
    let s = load(store, &sid)?;
    session_driver(&s)?.register(store, s, name, prefs)
}

fn cmd_play(store: &Store, tokens: &[String], prefs: &FormatPrefs) -> Result<(), String> {
    if tokens.iter().any(|t| keys::looks_like_password(t)) {
        return Err("don't put your password on the command line — it's in your shell history now; use ZEROSUM_PASSWORD".into());
    }
    let raw = std::env::var(PASSWORD_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            format!("set {PASSWORD_ENV} — in this terminal run `{LOAD_HINT}`, paste your password, then use `zs play …`")
        })?;
    let pw = Password::parse(&raw)?;
    let _lock = store.lock(pw.sid())?;
    let s = load(store, pw.sid())?;
    session_driver(&s)?.play(store, s, &pw, tokens, prefs)
}

/// Public and read-only: prints the narrative, then `OK …` or `BROKEN …` (exit 1).
fn cmd_verify(store: &Store, sid: &str) -> Result<(), String> {
    let sid = keys::parse_sid(sid)?;
    let s = match store.load(&sid) {
        Ok(s) => s,
        Err(LoadError::Corrupt(m)) => fail_verify(&format!("BROKEN: {m}")),
        Err(e) => return Err(e.message().to_string()),
    };
    let checked = genesis_game(&s)
        .map_err(|b| b.to_string())
        .and_then(|g| driver(g).map_err(|e| format!("BROKEN at seq 0: {e}")))
        .and_then(|d| d.verify(&s));
    match checked {
        Ok(()) => Ok(()),
        Err(e) => fail_verify(&e),
    }
}

fn fail_verify(line: &str) -> ! {
    say!("{line}");
    std::process::exit(1)
}

fn ctx_for(pw: &Password) -> Ctx {
    Ctx {
        secrets: Secrets::from_password(pw),
        rng: StdRng::from_entropy(),
        now: now(),
    }
}

/// Prints the narration and returns it, for [`print_status`].
fn print_steps<G: Game>(chain: &Chain<G>, names: &[String], quiet: bool) -> Vec<String> {
    let mut said = Vec::new();
    for step in &chain.steps {
        for line in G::narrate(&step.before, step.author, &step.event, &step.after, names) {
            if !quiet {
                say!("{line}");
            }
            said.push(line);
        }
    }
    said
}

/// R7, the one choke point: on a ledger seat every other seat's name becomes
/// `enemy` in the table itself, once, before anything prints, so nothing the
/// run prints (narration, register and waiting lines, `may_move`'s errors,
/// game over) can reach the real ones. Returns them for the ledger header,
/// the one place they print.
fn mask_names<G: Game>(t: &mut Table<G>, me: usize, format: Format) -> Option<String> {
    if format.id != "ledger" {
        return None;
    }
    let real: Vec<String> = t
        .names
        .iter_mut()
        .enumerate()
        .filter(|(seat, _)| *seat != me)
        .map(|(_, n)| std::mem::replace(n, "enemy".into()))
        .collect();
    Some(real.join(", "))
}

/// The table. A render can open with a block the narration just printed (a
/// resolved round's result is in both); that block isn't printed twice.
fn print_status<G: Game>(
    t: &Table<G>,
    me: usize,
    ctx: &Ctx,
    said: &[String],
    format: Format,
    header: Option<&str>,
) {
    let view = G::render_as(&t.state, &t.names, Some(me), Some(ctx), format, header);
    let view = match view.split_once("\n\n") {
        Some((top, rest)) if top.lines().all(|l| said.iter().any(|s| s == l)) => rest,
        _ => &view,
    };
    say!();
    say!("{view}");
}

/// A4: on every password-holding run, so a human notices a vanished move.
fn print_whereabouts<G: Game>(s: &Session, t: &Table<G>, me: usize) {
    say!();
    say!("{}", t.recap_line(me));
    say!("{}", head_line(s));
}

/// A4's check: after replay, under the lock, before any duty. `play` then
/// writes the mark at this head at once, so a mark that can't be written
/// refuses before anything is appended (H1).
fn check_mark<G: Game>(
    store: &Store,
    s: &Session,
    t: &Table<G>,
    seat: usize,
    sk: &ed25519_dalek::SigningKey,
) -> Result<(), String> {
    let raw = store.read_hw(&s.session_id, &t.seats[seat])?;
    hw::check(s, &t.seats[seat], &sk.verifying_key(), raw.as_deref())
}

/// A password with no seat: if one of this session's marks is signed by it,
/// the log was rolled back past its register (H3).
fn not_seated<G: Game>(
    store: &Store,
    s: &Session,
    t: &Table<G>,
    sk: &ed25519_dalek::SigningKey,
) -> String {
    let key = sk.verifying_key();
    for seat in &t.seats {
        if let Ok(Some(raw)) = store.read_hw(&s.session_id, seat) {
            if hw::signed_by(s, &key, &raw) {
                return format!("ROLLBACK: your seat {seat}'s registration is gone from this log. Don't play on. Run 0sum verify.");
            }
        }
    }
    format!(
        "this password doesn't belong to any seat in session {}",
        t.session_id
    )
}

/// After a save, a failed write is returned only once the run has printed what
/// it appended and the head (H1): a reveal never lands silently.
fn write_mark<G: Game>(
    store: &Store,
    s: &Session,
    t: &Table<G>,
    seat: usize,
    sk: &ed25519_dalek::SigningKey,
) -> Result<(), String> {
    store.write_hw(&s.session_id, &t.seats[seat], &hw::mark(s, sk))
}

impl<G: Game> Driver for Engine<G> {
    fn create(&self, store: &Store, ruleset: Option<&str>) -> Result<(), String> {
        let rules = G::ruleset(ruleset.unwrap_or(G::DEFAULT_RULESET))?;
        let seats = G::seats();
        let count = if seats.start() == seats.end() {
            let title = G::describe(&rules);
            let title = title.split(',').next().unwrap_or(G::ID);
            say!("{title} is a {}-player game.", seats.start());
            *seats.start()
        } else {
            let count = prompt_usize("How many players? [2]: ", 2)?;
            if !seats.contains(&count) {
                return Err(seat_range_error(&seats));
            }
            count
        };
        let mut names = Vec::new();
        for i in 1..=count {
            let name = prompt_line(&format!("Player {i} name: "))?;
            names.push(match name.trim() {
                "" => format!("Player {i}"),
                n => n.to_string(),
            });
        }
        let s = loop {
            let mut nonce = [0u8; 16];
            OsRng.fill_bytes(&mut nonce);
            let sid = keys::random_crockford(keys::SID_LEN);
            let s = new_session::<G>(&sid, &rules, &names, nonce, now()).map_err(|e| escape(&e))?;
            if store.create(&s)? {
                break s;
            }
        };
        let sid = &s.session_id;
        say!();
        say!("Created {}", G::describe(&rules));
        say!("  SESSION ID:  {sid}");
        say!();
        say!("Each player claims their seat to get a password:");
        for n in &names {
            say!("  0sum register {sid} {}", shell_quote(n));
        }
        Ok(())
    }

    fn register(
        &self,
        store: &Store,
        mut s: Session,
        name: &str,
        prefs: &FormatPrefs,
    ) -> Result<(), String> {
        let sid = s.session_id.clone();
        let format = resolve_format::<G>(prefs)?;
        let mut t = replay::<G>(&s).map_err(|b| refuse_broken(&sid, b))?;
        let seat = t
            .names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("no player named `{name}` in session {}", t.session_id))?;
        if t.keys[seat].is_some() {
            return Err(format!("`{}` has already registered", t.names[seat]));
        }
        let header = mask_names(&mut t, seat, format);
        let pw = Password::generate(&t.session_id);
        let mut ctx = ctx_for(&pw);
        let sk = ctx.secrets.signing_key();
        if store.read_hw(&sid, &t.seats[seat])?.is_some() {
            return Err(format!(
                "seat {} has a high-water mark but no registration in this log: the log was rolled back past {}'s register, or the file was planted. Run 0sum verify.",
                t.seats[seat], t.names[seat]
            ));
        }
        append_register(&mut s, &mut t, seat, &sk, ctx.now)?;
        let chain = if t.started() {
            apply_chain(&mut s, &mut t, seat, &[], &mut ctx, &sk)
        } else {
            Chain {
                steps: Vec::new(),
                failure: None,
            }
        };
        store.save(&s)?;
        let marked = write_mark(store, &s, &t, seat, &sk);

        say!();
        say!(
            "Registered {} in session {}, signing over: {}; seats: {}.",
            t.names[seat],
            t.session_id,
            G::describe(&t.rules),
            t.names.join(", ")
        );
        say!("  PASSWORD (keep secret):  {}", pw.expose());
        say!();
        say!(
            "Load it into this terminal: run this, paste the password at the silent prompt, Enter."
        );
        say!("  {}", load_hint(prefs.flag.map(|_| format.id)));
        say!("Then play with `zs play …` (plain `zs play` shows the table).");
        say!();
        let said = print_steps(&chain, &t.names, format.id == "ledger");
        if t.started() {
            say!("All players in.");
            print_status(&t, seat, &ctx, &said, format, header.as_deref());
        } else {
            say!("Waiting on: {}", t.unregistered().join(", "));
        }
        print_whereabouts(&s, &t, seat);
        marked?;
        chain.failure.map_or(Ok(()), Err)
    }

    fn play(
        &self,
        store: &Store,
        mut s: Session,
        pw: &Password,
        tokens: &[String],
        prefs: &FormatPrefs,
    ) -> Result<(), String> {
        let sid = s.session_id.clone();
        let format = resolve_format::<G>(prefs)?;
        let mut t = replay::<G>(&s).map_err(|b| refuse_broken(&sid, b))?;
        let mut ctx = ctx_for(pw);
        let sk = ctx.secrets.signing_key();
        let Some(me) = t.seat_of(&sk.verifying_key()) else {
            return Err(not_seated(store, &s, &t, &sk));
        };
        let header = mask_names(&mut t, me, format);
        check_mark(store, &s, &t, me, &sk)?;
        write_mark(store, &s, &t, me, &sk)?;
        if !t.started() {
            print_whereabouts(&s, &t, me);
            return Err(format!(
                "not everyone has registered yet (waiting on: {})",
                t.unregistered().join(", ")
            ));
        }
        if let Some(line) = G::game_over(&t.state, &t.names) {
            if format.id != "ledger" {
                say!("{line}");
            }
            print_status(&t, me, &ctx, &[], format, header.as_deref());
            print_whereabouts(&s, &t, me);
            return Ok(());
        }
        let moves = if tokens.is_empty() {
            Vec::new()
        } else {
            match G::parse_moves(tokens) {
                Ok(moves) => moves,
                Err(e) => {
                    print_whereabouts(&s, &t, me);
                    return Err(e);
                }
            }
        };
        let before = s.log.len();
        let chain = apply_chain(&mut s, &mut t, me, &moves, &mut ctx, &sk);
        let appended = s.log.len() > before;
        if appended {
            store.save(&s)?;
        }
        let marked = write_mark(store, &s, &t, me, &sk);
        let said = print_steps(&chain, &t.names, format.id == "ledger");
        if appended || tokens.is_empty() {
            print_status(&t, me, &ctx, &said, format, header.as_deref());
        }
        print_whereabouts(&s, &t, me);
        marked?;
        chain.failure.map_or(Ok(()), Err)
    }

    fn verify(&self, s: &Session) -> Result<(), String> {
        let mut narrative = Vec::new();
        let result = replay_narrated::<G>(s, &mut narrative);
        for line in &narrative {
            say!("{line}");
        }
        result.map_err(|b| b.to_string())?;
        say!("OK  {} entries  {}", s.log.len(), head_line(s));
        Ok(())
    }
}

fn prompt_line(prompt: &str) -> Result<String, String> {
    let mut stdout = io::stdout().lock();
    out(write!(stdout, "{prompt}").and_then(|()| stdout.flush()));
    drop(stdout);
    let mut buf = String::new();
    io::stdin()
        .read_line(&mut buf)
        .map_err(|e| format!("read input: {e}"))?;
    Ok(buf.trim_end_matches(['\n', '\r']).to_string())
}

fn prompt_usize(prompt: &str, default: usize) -> Result<usize, String> {
    let line = prompt_line(prompt)?;
    if line.trim().is_empty() {
        return Ok(default);
    }
    line.trim()
        .parse::<usize>()
        .map_err(|_| format!("`{line}` is not a number"))
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine::testkit::PASSWORDS;
    use farkle::tests::one_keep_from_a_win;
    use farkle::Move;

    /// D9: as in phase 1, any `play` on a won Farkle game shows the result and
    /// succeeds, appending nothing.
    #[test]
    fn play_on_a_finished_farkle_game_succeeds() {
        let (mut s, mut t, mut players, seat, keep) = one_keep_from_a_win();
        let p = &mut players[seat];
        let moves = [Move::Roll, Move::Keep(keep), Move::Bank];
        assert_eq!(
            apply_chain(&mut s, &mut t, seat, &moves, &mut p.ctx, &p.sk).failure,
            None
        );
        assert!(t.state.winner.is_some());

        let root = std::env::temp_dir().join(format!("0sum-main-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Store::at(root.clone());
        store.prepare().unwrap();
        assert!(store.create(&s).unwrap());
        for (i, p) in players.iter().enumerate() {
            store
                .write_hw("TEST01", &t.seats[i], &hw::mark(&s, &p.sk))
                .unwrap();
        }
        let farkle = Engine::<Farkle>(PhantomData);
        for pw in &PASSWORDS[..2] {
            let pw = Password::parse(pw).unwrap();
            for tokens in [&["roll"][..], &[], &["bank"], &["yeet"]] {
                let tokens: Vec<String> = tokens.iter().map(|t| t.to_string()).collect();
                let loaded = store.load("TEST01").ok().unwrap();
                let prefs = FormatPrefs {
                    flag: None,
                    env: None,
                    tty: false,
                    no_color: false,
                };
                assert_eq!(farkle.play(&store, loaded, &pw, &tokens, &prefs), Ok(()));
            }
        }
        assert_eq!(store.load("TEST01").ok().unwrap().log.len(), s.log.len());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
