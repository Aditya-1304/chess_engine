use chess_engine::{
    bench, board::Board, movegen, moves, nnue, search::format_score, thread::ThreadPool,
    timeman::TimeManager, uci, START_FEN,
};
use std::env;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Instant;

fn main() {
    movegen::init();

    match nnue::Network::load(&chess_engine::find_resource("nn-62ef826d1a6d.nnue")) {
        Ok(net) => {
            nnue::NETWORK.set(net).ok();
        }
        Err(e) => {
            println!("info string WARNING: nn-62ef826d1a6d.nnue not loaded ({e}); using weak classical evaluation");
        }
    }

    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        uci::main_loop();
        return;
    }
    match args[1].as_str() {
        "uci" => {
            uci::main_loop();
        }
        "bench" => bench::run(args.get(2).and_then(|d| d.parse().ok()).unwrap_or(13)),
        "--fen" => {
            if args.len() > 2 {
                let fen = &args[2];
                match Board::from_fen(fen) {
                    Ok(board) => println!("{}", board),
                    Err(e) => eprintln!("Error: {}", e),
                }
            } else {
                eprintln!("Error: --fen requires a FEN string");
            }
        }
        "perft" => {
            if args.len() > 2 {
                let depth = args[2].parse::<u8>().unwrap_or(1);
                let mut board = if args.len() > 3 {
                    Board::from_fen(&args[3]).expect("Invalid FEN")
                } else {
                    Board::from_fen(START_FEN).expect("Invalid Start FEN")
                };

                run_perft(&mut board, depth);
            } else {
                eprintln!("Usage: cargo run -- perft <depth> [optional_fen]");
            }
        }
        "search" => {
            // Usage: cargo run -- search <depth> [fen]
            if args.len() > 2 {
                let depth = args[2].parse::<u8>().unwrap_or(4);
                let mut board = if args.len() > 3 {
                    Board::from_fen(&args[3]).expect("Invalid FEN")
                } else {
                    Board::from_fen(START_FEN).expect("Invalid Start FEN")
                };

                run_search(&mut board, depth);
            } else {
                eprintln!("Usage: cargo run -- search <depth> [optional_fen]");
            }
        }
        _ => print_help(),
    }
}

fn run_perft(board: &mut Board, depth: u8) {
    println!("Running perft depth {}...", depth);
    println!("{}", board);

    let start = Instant::now();
    let nodes = board.perft(depth);
    let duration = start.elapsed();

    let seconds = duration.as_secs_f64();
    let nps = if seconds > 0.0 {
        (nodes as f64 / seconds) as u64
    } else {
        0
    };

    println!("-----------------------------");
    println!("Nodes: {}", nodes);
    println!("Time:  {:.3} s", seconds);
    println!("NPS:   {}", nps);
    println!("-----------------------------");
}

fn run_search(board: &mut Board, depth: u8) {
    println!("{}", board);
    let threads = std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1));
    let mut pool = ThreadPool::new(threads, 128, Arc::new(AtomicBool::new(false)));
    let r = pool.search(board, depth as i32, TimeManager::unlimited(), false);
    println!("-----------------------------");
    match r.pv.first() {
        Some(&m) => println!("Best Move: {}", moves::format(m)),
        None => println!("Best Move: None (Stalemate/Checkmate)"),
    }
    println!("Score:     {}", format_score(r.score));
    println!("Threads:   {threads}");
}

fn print_help() {
    println!("AdityaChess v1.0");
    println!("Commands:");
    println!("  bench [depth]          : Fixed-depth speed test and search fingerprint");
    println!("  --fen \"<FEN>\"          : Print board from FEN");
    println!("  perft <depth>          : Run perft on starting position");
    println!("  search <depth>         : Run alpha-beta search");
    println!("  search <depth> \"<FEN>\" : Run search on specific position");
}
