//! UCI protocol. Input is read on its own thread, so `stop`, `isready` and
//! `quit` are answered while a search is running.
use crate::board::Board;
use crate::book::OpeningBook;
use crate::moves::{from_sq, is_promotion, promotion_piece, to_sq, Move};
use crate::search::{legal_moves, FULL_SKILL};
use crate::syzygy;
use crate::thread::ThreadPool;
use crate::timeman::{Clock, TimeManager};
use crate::types::Color;
use crate::START_FEN;
use std::io::{self, BufRead};
use std::str::SplitWhitespace;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{mpsc, Arc};

const DEFAULT_HASH: usize = 128;
const DEFAULT_OVERHEAD: u64 = 30;

struct Engine {
    pool: ThreadPool,
    board: Board,
    book: OpeningBook,
    own_book: bool,
    chess960: bool,
    skill: i32,
    contempt: i32,
    overhead: u64,
}

pub fn main_loop() {
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<String>();
    let worker_stop = Arc::clone(&stop);
    let worker = std::thread::spawn(move || {
        let threads = std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1));
        let mut e = Engine {
            pool: ThreadPool::new(threads, DEFAULT_HASH, worker_stop),
            board: Board::from_fen(START_FEN).unwrap(),
            book: OpeningBook::new(&crate::find_resource("Perfect2023.bin")),
            own_book: true,
            chess960: false,
            skill: FULL_SKILL,
            contempt: 0,
            overhead: DEFAULT_OVERHEAD,
        };
        if e.book.file.is_none() {
            println!("info string Opening book Perfect2023.bin not found");
        }
        syzygy::auto_load();
        while let Ok(line) = rx.recv() {
            e.handle(&line);
        }
    });

    // Searches started but not yet stopped by the user: `go` clears the flag
    // here, in input order, so a `stop` right after it is never lost.
    let mut pending_quit = false;
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        match line.split_whitespace().next() {
            Some("quit") => {
                pending_quit = true;
                break;
            }
            Some("stop") => {
                crate::HOLD.store(false, Relaxed);
                stop.store(true, Relaxed);
                continue;
            }
            Some("isready") if crate::SEARCHING.load(Relaxed) => {
                println!("readyok");
                continue;
            }
            Some("ponderhit") => {
                crate::HOLD.store(false, Relaxed);
                continue;
            }
            Some("go") => {
                let hold = line.split_whitespace().any(|w| w == "ponder" || w == "infinite");
                crate::HOLD.store(hold, Relaxed);
                stop.store(false, Relaxed);
                crate::SEARCHING.store(true, Relaxed);
            }
            _ => {}
        }
        if tx.send(line).is_err() {
            break;
        }
    }
    if pending_quit {
        stop.store(true, Relaxed);
    }
    crate::HOLD.store(false, Relaxed);
    // On plain end-of-input (piped commands) queued searches finish normally.
    drop(tx);
    let _ = worker.join();
}

impl Engine {
    fn handle(&mut self, line: &str) {
        let mut t = line.split_whitespace();
        match t.next() {
            Some("uci") => {
                println!("id name AdityaChess {}", env!("CARGO_PKG_VERSION"));
                println!("id author Aditya");
                println!("option name Threads type spin default {} min 1 max 256", self.pool.num_threads());
                println!("option name Hash type spin default {DEFAULT_HASH} min 1 max 65536");
                println!("option name Clear Hash type button");
                println!("option name OwnBook type check default true");
                println!("option name Ponder type check default false");
                println!("option name MultiPV type spin default 1 min 1 max 256");
                println!("option name Skill Level type spin default {FULL_SKILL} min 0 max {FULL_SKILL}");
                println!("option name Contempt type spin default 0 min 0 max 100");
                println!("option name UCI_Chess960 type check default false");
                println!("option name UCI_ShowWDL type check default false");
                println!("option name SyzygyPath type string default <empty>");
                println!("option name Move Overhead type spin default {DEFAULT_OVERHEAD} min 0 max 5000");
                if cfg!(feature = "tune") {
                    for (name, v, min, max, _) in crate::params::LIST {
                        println!("option name {name} type spin default {v} min {min} max {max}");
                    }
                }
                println!("uciok");
            }
            Some("isready") => println!("readyok"),
            Some("setoption") => self.set_option(line),
            Some("ucinewgame") => self.pool.clear(),
            Some("position") => self.position(t),
            Some("go") => {
                self.go(t);
                crate::SEARCHING.store(false, Relaxed);
            }
            Some("bench") => crate::bench::run(t.next().and_then(|d| d.parse().ok()).unwrap_or(13)),
            Some("d") => println!("{}{}", self.board, self.board.to_fen()),
            Some("eval") => {
                if crate::nnue::is_enabled() {
                    println!("network {}", crate::nnue::evaluate(&mut self.board));
                }
                println!("{}", crate::eval::evaluate(&mut self.board));
            }
            _ => {}
        }
    }

    fn set_option(&mut self, line: &str) {
        let Some((_, rest)) = line.split_once("name ") else { return };
        let (name, value) = match rest.split_once(" value") {
            Some((n, v)) => (n.trim(), v.trim()),
            None => (rest.trim(), ""),
        };
        let number = value.parse::<usize>().ok();
        match (name.to_ascii_lowercase().as_str(), number) {
            ("threads", Some(n)) => self.pool.resize(n.clamp(1, 256), self.pool.hash_mb()),
            ("hash", Some(n)) => self.pool.resize(self.pool.num_threads(), n.clamp(1, 65536)),
            ("clear hash", _) => self.pool.clear(),
            ("ownbook", _) => self.own_book = value.eq_ignore_ascii_case("true"),
            ("multipv", Some(n)) => self.pool.wants.lines = n.clamp(1, 256),
            ("skill level", Some(n)) => self.skill = n.min(FULL_SKILL as usize) as i32,
            ("contempt", Some(n)) => {
                let n = n.min(100) as i32;
                if n != self.contempt {
                    // Stored scores were made with the old value of a draw.
                    self.contempt = n;
                    self.pool.clear();
                }
            }
            ("uci_chess960", _) => self.chess960 = value.eq_ignore_ascii_case("true"),
            ("uci_showwdl", _) => self.pool.wants.show_wdl = value.eq_ignore_ascii_case("true"),
            ("move overhead", Some(n)) => self.overhead = n.min(5000) as u64,
            ("syzygypath", _) if !value.is_empty() && value != "<empty>" => syzygy::init_global_syzygy(value),
            #[cfg(feature = "tune")]
            _ => {
                if let Ok(v) = value.parse() {
                    crate::params::set(name, v);
                }
            }
            #[cfg(not(feature = "tune"))]
            _ => {}
        }
    }

    fn position(&mut self, mut t: SplitWhitespace) {
        let parse = if self.chess960 { Board::from_fen_960 } else { Board::from_fen };
        let mut board = match t.next() {
            Some("startpos") => {
                let _ = t.next(); // "moves"
                parse(START_FEN)
            }
            Some("fen") => {
                let fen: Vec<&str> = t.by_ref().take_while(|&w| w != "moves").collect();
                parse(&fen.join(" "))
            }
            _ => return,
        };
        match &mut board {
            Ok(b) => {
                for s in t {
                    let Some(m) = legal_moves(b).into_iter().find(|&m| b.castling.format(m) == s) else {
                        println!("info string Ignoring illegal move {s} and everything after it");
                        break;
                    };
                    b.make_move(m);
                }
            }
            Err(e) => {
                println!("info string {e}");
                return;
            }
        }
        self.board = board.unwrap();
        self.board.nnue.reset();
    }

    fn go(&mut self, mut t: SplitWhitespace) {
        let mut clock = Clock::default();
        let mut depth = i32::MAX;
        let mut analysis = false;
        let mut only = Vec::new();
        let mut mate = 0;
        let castling = self.board.castling;
        let format = |m: Move| castling.format(m);
        let legal = legal_moves(&mut self.board);
        let white = self.board.side_to_move == Color::White;
        while let Some(key) = t.next() {
            if key == "infinite" {
                analysis = true;
                continue;
            }
            // Moves may follow `searchmoves`; nothing else looks like one.
            if let Some(&m) = legal.iter().find(|&&m| format(m) == key) {
                only.push(m);
                continue;
            }
            // Clocks can go negative in some GUIs; treat that as (almost) no time.
            let value = |t: &mut SplitWhitespace| t.next().and_then(|v| v.parse::<i64>().ok()).map(|v| v.max(0) as u64);
            match key {
                "depth" => depth = value(&mut t).map_or(i32::MAX, |d| d.clamp(1, 1000) as i32),
                "wtime" if white => clock.time = value(&mut t),
                "btime" if !white => clock.time = value(&mut t),
                "winc" if white => clock.inc = value(&mut t).unwrap_or(0),
                "binc" if !white => clock.inc = value(&mut t).unwrap_or(0),
                "movestogo" => clock.moves_to_go = value(&mut t),
                "movetime" => clock.move_time = value(&mut t),
                "nodes" => clock.nodes = value(&mut t),
                "mate" => mate = value(&mut t).map_or(0, |n| n.min(100) as i32),
                "perft" => {
                    self.perft(value(&mut t).map_or(1, |d| d.clamp(1, 20) as u8));
                    return;
                }
                _ => {}
            }
        }

        // Only a plain request for a move can be answered without searching.
        let plain = !analysis && mate == 0 && self.pool.wants.lines == 1;
        let wanted = |m: &Move| only.is_empty() || only.contains(m);
        if self.own_book && plain && !self.chess960 {
            if let Some(m) = self.book_move().filter(wanted) {
                println!("info string Book move");
                wait_for_release();
                println!("bestmove {}", format(m));
                return;
            }
        }
        if plain && self.skill == FULL_SKILL {
            if let Some((m, wdl)) = syzygy::root_move(&mut self.board).filter(|(m, _)| wanted(m)) {
                let chances = match (self.pool.wants.show_wdl, wdl) {
                    (false, _) => "",
                    (_, 1) => " wdl 1000 0 0",
                    (_, 0) => " wdl 0 1000 0",
                    _ => " wdl 0 0 1000",
                };
                println!("info depth 1 multipv 1 score cp {}{chances} pv {}", wdl * 20000, format(m));
                wait_for_release();
                println!("bestmove {}", format(m));
                return;
            }
        }

        let tm = TimeManager::new(&clock, self.overhead, self.board.fullmove_number);
        // Analysis is always done at full strength.
        self.pool.wants.skill = if analysis || mate > 0 { FULL_SKILL } else { self.skill };
        // Nor does analysis take sides.
        self.pool.wants.contempt = if analysis || mate > 0 { 0 } else { self.contempt };
        self.pool.wants.mate = mate;
        self.pool.wants.only = only;
        let r = self.pool.search(&self.board, depth, tm, false);
        wait_for_release();
        match r.pv.first() {
            Some(&m) => match self.expected_reply(m, r.pv.get(1).copied()) {
                Some(reply) => println!("bestmove {} ponder {}", format(m), format(reply)),
                None => println!("bestmove {}", format(m)),
            },
            None => println!("bestmove 0000"),
        }
    }

    /// Counts the positions reachable in `depth` moves, for each first move.
    fn perft(&mut self, depth: u8) {
        let mut total = 0;
        for m in legal_moves(&mut self.board) {
            self.board.make_move(m);
            let n = self.board.perft(depth - 1);
            self.board.unmake_move(m);
            println!("{}: {n}", self.board.castling.format(m));
            total += n;
        }
        println!("Nodes searched: {total}");
    }

    /// The move to ponder on after `m`: from the line found, or else from the
    /// transposition table.
    fn expected_reply(&mut self, m: Move, found: Option<Move>) -> Option<Move> {
        self.board.make_move(m);
        let stored = || self.pool.shared.tt.probe(self.board.zobrist_hash).map(|t| t.mv);
        let reply = found.or_else(stored);
        let reply = reply.filter(|r| legal_moves(&mut self.board).contains(r));
        self.board.unmake_move(m);
        reply
    }

    fn book_move(&mut self) -> Option<Move> {
        let bm = self.book.get_move(self.board.zobrist_hash)?;
        legal_moves(&mut self.board).into_iter().find(|&m| {
            // Polyglot encodes castling as king-takes-rook.
            let castle = matches!(crate::moves::flag(m), crate::moves::KING_CASTLE_FLAG | crate::moves::QUEEN_CASTLE_FLAG);
            let to = match (castle, to_sq(m)) {
                (true, 6) => 7,
                (true, 2) => 0,
                (true, 62) => 63,
                (true, 58) => 56,
                (_, to) => to,
            };
            from_sq(m) == from_sq(bm)
                && (to == to_sq(bm) || to_sq(m) == to_sq(bm))
                && is_promotion(m) == is_promotion(bm)
                && (!is_promotion(m) || promotion_piece(m) == promotion_piece(bm))
        })
    }
}

/// Holds back the answer to `go infinite` and `go ponder`.
fn wait_for_release() {
    while crate::HOLD.load(Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}
