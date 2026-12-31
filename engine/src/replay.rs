//! The replay: the action stream, not frames.
//!
//! Game state is integer-only, so a replay stores what everyone *did* and the viewer re-simulates
//! the match rather than being shipped a hundred times the bytes. Only `replay-decode` reads a
//! delta, always through the same digest that produced it: in the browser for the viewer, and on
//! the runner for a finished match's last frame. Nothing else re-implements the walk.
//!
//! A turn's delta is one string per seat, one character per ant, in `mine`'s order — the same
//! ordering the actions arrived in, so a delta and an action array are the same shape. Ant ids are
//! not recorded: re-simulation gives every ant the id it had, and a frame carries them, so a host
//! can follow one ant from a frame to the next.
//!
//! A frame also carries what its turn did that the position no longer shows: the ants that died
//! and who killed them, and the hills that fell. The referee's step reports them
//! (`turn::Events`), the tape keeps the last turn's, and the frame writes them out — so a viewer
//! draws a fight from the record of it, and re-implements no rule to find one.
//!
//! The envelope carries its own board. `decode` rebuilds from `map`, which `finish` emits, so a
//! replay stays viewable whatever became of the season or the file its board came from.
//! `seed` is still required: the map fixes the board, but the seed drives the hidden food rate and
//! every respawn, so a replay missing its seed re-simulates a different match on the same terrain.

use serde_json::{Value, json};

use crate::grid::{Bits, Geom};
use crate::maps::MapFile;
use crate::observe::{rc, rc_owned};
use crate::state::{Ant, Match};
use crate::turn::{Events, ranks};

/// The per-turn delta `step` returns for one match.
pub fn delta(m: &Match, turn: u16, moves: &[Vec<String>]) -> Value {
    let acts: Vec<String> = (0..m.players)
        .map(|seat| {
            moves
                .get(seat as usize)
                .map(|v| v.iter().map(|a| first_char(a)).collect::<String>())
                .unwrap_or_default()
        })
        .collect();
    let mut record = json!({ "t": turn, "a": acts });
    if turn == 0
        && let Some(exit) = m.powerplay_exit
    {
        record["powerplay_exit"] = json!(exit);
    }
    record
}

fn first_char(a: &str) -> char {
    match a {
        "N" | "E" | "S" | "W" => a.chars().next().unwrap(),
        _ => '-',
    }
}

/// A match rebuilt at turn zero, and the deltas that drive it.
struct Tape<'a> {
    m: Match,
    deltas: &'a [Value],
    /// How far through `deltas` the match has been played. The stream is in order, so a scan never
    /// needs to start again from the front — which is what keeps `decode_range` linear.
    at: usize,
    /// What each seat knew before the turn the match is on was played, so a frame can say what
    /// that turn revealed. Nothing at turn zero, which makes the opening vision turn zero's news.
    before: Vec<Bits>,
    /// What the turn the match is on did: the deaths and the razings its frame reports. Empty at
    /// turn zero, where nothing has happened yet.
    last: Events,
}

impl<'a> Tape<'a> {
    fn open(payload: &'a Value) -> Result<Tape<'a>, String> {
        let map = payload.get("map").ok_or("the envelope carries no map")?;
        let mf = MapFile::from_json(map).map_err(|e| format!("{}: {}", e.code, e.message))?;
        let seed = payload.get("seed").and_then(Value::as_u64).unwrap_or(0);
        let max_turns = payload.get("max_turns").and_then(Value::as_u64).unwrap_or(1000) as u16;
        let mut m = mf.build(seed, max_turns).map_err(|e| format!("{}: {}", e.code, e.message))?;
        let deltas = payload.get("deltas").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        if let Some(exit) =
            deltas.first().and_then(|d| d.get("powerplay_exit")).filter(|v| !v.is_null())
        {
            let n = exit
                .as_u64()
                .filter(|n| (1..=u64::from(max_turns)).contains(n))
                .ok_or("invalid powerplay exit")?;
            m.powerplay_exit = Some(n as u16);
        }
        let before = (0..m.players).map(|_| Bits::zeros(m.cells())).collect();
        Ok(Tape { m, deltas, at: 0, before, last: Events::default() })
    }

    /// Play forward until the match reaches `turn`.
    fn advance(&mut self, turn: u16) {
        while self.at < self.deltas.len() && self.m.turn < turn && !self.m.done {
            let d = &self.deltas[self.at];
            self.at += 1;
            // A delta is played only if it is the one for the turn the match is on. The stream is
            // written in order and a match's deltas are filtered out of the wave's when it
            // finishes, so this guards a hand-edited envelope rather than a normal case.
            if d.get("t").and_then(Value::as_u64) != Some(self.m.turn as u64) {
                continue;
            }
            let moves: Vec<Vec<String>> = d
                .get("a")
                .and_then(Value::as_array)
                .map(|seats| {
                    seats
                        .iter()
                        .map(|s| s.as_str().unwrap_or("").chars().map(String::from).collect())
                        .collect()
                })
                .unwrap_or_default();
            self.before.clone_from(&self.m.known);
            self.last = crate::turn::step(&mut self.m, &moves);
        }
    }

    /// One frame, for the viewer: the position after `turn` turns, and what turn `turn` did.
    ///
    /// An ant is `[r, c, owner, id]`. A death is the ant as it stood when it died, on a square
    /// `ants` no longer lists, and `by` the enemies that killed it there, each as it stood at the
    /// same moment — empty for a collision. A razing is `[r, c, owner, by]`: a hill `hills` no
    /// longer lists, and the seat that took it — the hills a lone survivor is credited with at the
    /// end among them, since they are razed and scored like any other. Frame zero reports no
    /// events: nothing has happened.
    fn frame(&self) -> Value {
        let m = &self.m;
        let ant = |a: &Ant| ant_json(&m.g, a);
        json!({
            "turn":  m.turn,
            "size":  [m.g.rows, m.g.cols],
            "water": { "rle": m.water.rle() },
            "ants":  m.ants.iter().map(ant).collect::<Vec<_>>(),
            "food":  m.food.iter().map(|&f| rc(&m.g, f)).collect::<Vec<_>>(),
            "hills": m.hills.iter().filter(|h| !h.razed)
                       .map(|h| rc_owned(&m.g, h.pos, h.owner)).collect::<Vec<_>>(),
            "discovered": discovered(m, &self.before),
            "deaths": self.last.deaths.iter().map(|d| json!({
                "ant": ant(&d.ant),
                "by":  d.by.iter().map(ant).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "razed": self.last.razed.iter().map(|z| {
                let (r, c) = m.g.rc(z.pos);
                json!([r, c, z.owner, z.by])
            }).collect::<Vec<_>>(),
            "score": m.score,
            "ranks": ranks(m),
            "done":  m.done,
        })
    }
}

/// An ant as a frame writes it: `[r, c, owner, id]`, the owner an absolute seat.
fn ant_json(g: &Geom, a: &Ant) -> Value {
    let (r, c) = g.rc(a.pos);
    json!([r, c, a.owner, a.id])
}

/// The squares each seat saw for the first time on the turn a frame shows, seat by seat, as
/// `[r, c]`.
///
/// A property of the turn rather than of the call, so a range and a single frame still agree. The
/// viewer folds them from turn zero into the territory each seat has explored, and the fold up to
/// any frame is exactly the `known` mask observations are built from — the engine's memory, not a
/// second rendering of vision in JavaScript. News rather than the mask itself because a range
/// carries every frame, and a thousand copies of a mask that only ever grows would be almost all
/// repetition: this way a whole match costs at most one entry per square per seat.
fn discovered(m: &Match, before: &[Bits]) -> Vec<Vec<Value>> {
    m.known
        .iter()
        .zip(before)
        .map(|(now, was)| {
            let mut out = Vec::new();
            // A byte at a time, as `reveal` folds them: `visible` never sets a bit past the board.
            for (i, (&k, &b)) in now.bits.iter().zip(&was.bits).enumerate() {
                let mut fresh = k & !b;
                while fresh != 0 {
                    let j = fresh.trailing_zeros() as usize;
                    fresh &= fresh - 1;
                    out.push(rc(&m.g, (i * 8 + j) as u16));
                }
            }
            out
        })
        .collect()
}

/// `tb.ants.replay-decode(payload, turn)` — one frame.
///
/// Note the name: Orion refuses a plugin function label that is not `[a-z][a-z0-9-]*`, so the
/// `replay_decode` spelling does not load at all.
pub fn decode(payload: &Value, turn: u16) -> Result<Value, String> {
    let mut tape = Tape::open(payload)?;
    tape.advance(turn);
    Ok(tape.frame())
}

/// Every frame from `from` to `to` inclusive, in one call.
///
/// The scrubber is why this exists. `decode` re-simulates from turn zero, so a viewer asking for
/// each frame in turn would replay the match once per frame — quadratic in exactly the interaction
/// a timeline is made of. This walks the match once and photographs it on the way past.
pub fn decode_range(payload: &Value, from: u16, to: u16) -> Result<Value, String> {
    let mut tape = Tape::open(payload)?;
    let (from, to) = (from.min(to), from.max(to));

    tape.advance(from);
    let mut frames = vec![tape.frame()];
    let mut t = from;
    while t < to && !tape.m.done {
        t += 1;
        tape.advance(t);
        // The recording can stop before the match did — a match cut off mid-play — and then the
        // tape cannot reach `t`. Without this the loop photographed the same last turn once for
        // every turn up to `to`, which for an open range is sixty-five thousand frames.
        if tape.m.turn < t {
            break;
        }
        frames.push(tape.frame());
    }
    Ok(json!({ "from": from, "to": tape.m.turn, "frames": frames }))
}
