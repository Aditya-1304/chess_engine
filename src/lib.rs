pub mod board;
pub mod types;
pub mod moves;
pub mod zobrist;
pub mod movegen;
pub mod eval;
pub mod search;
pub mod tt;
pub mod uci;
pub mod book;
pub mod polygot_keys;
pub mod nnue;
pub mod syzygy;
pub mod see;
pub mod thread;
pub mod history;
pub mod params;
pub mod picker;
pub mod repetition;
pub mod bench;

pub const START_FEN: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
pub mod timeman;

/// Set while a `go` command is queued or running.
pub static SEARCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set while the answer must wait: until `stop` for `go infinite`, until `stop`
/// or `ponderhit` for `go ponder`. The clock does not end a search meanwhile.
pub static HOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Locates a data file: in the working directory, or beside the executable or
/// any of its parent folders (so `target/release/` builds find the repo's files).
pub fn find_resource(name: &str) -> String {
    let exe = std::env::current_exe().and_then(|p| p.canonicalize()).unwrap_or_default();
    std::iter::once(std::path::PathBuf::from(name))
        .chain(exe.ancestors().skip(1).take(4).map(|d| d.join(name)))
        .find(|p| p.exists())
        .map_or_else(|| name.to_string(), |p| p.to_string_lossy().into_owned())
}
