# AdiChess Engine

AdiChess is a strong, UCI-compatible chess engine written in Rust. This is the **first stable release v0.1** of the engine, featuring advanced search techniques and efficient evaluation.

## Features

*   **UCI Compatible**: Works with any standard chess GUI (Arena, CuteChess, Lichess-bot, etc.). `stop`, `isready` and `quit` are handled during search.
*   **Search**: PVS with aspiration windows, singular/double extensions and multi-cut, null move with verification, ProbCut, reverse futility, razoring, history-driven late move reductions and pruning, and quiescence with check evasions.
*   **Move ordering**: Staged move picker with butterfly, continuation (1/2/4/6 ply), capture and pawn-structure histories.
*   **Evaluation**: HalfKP 256x2-32-32 NNUE (Stockfish 13 architecture) with lazy accumulator updates, AVX2/AVX-VNNI inference and correction history.
*   **Transposition Table**: Lock-less, shared between threads.
*   **Parallel Search**: Lazy SMP.
*   **Endgames**: Syzygy WDL probing in search, DTZ probing at the root.

## Installation

### Option 1: Download Binary (Recommended)

You can download the pre-compiled binary for your operating system from the **[Releases](../../releases)** section of this repository.

1.  Go to the [Releases](../../releases) page.
2.  Download the latest version for your OS (Linux or Windows).
3.  Extract the file and point your Chess GUI to the executable.

### Option 2: Build from Source

If you prefer to build the engine yourself, you will need [Rust](https://www.rust-lang.org/tools/install) installed.

1.  Clone the repository:
    ```bash
    git clone https://github.com/Aditya-1304/chess_engine.git
    cd chess_engine
    ```

2.  Build the engine:
    ```bash
    rustup component add llvm-tools   # once
    ./build.sh
    ```

    This makes a profile-guided build, 2-3% faster than a plain `cargo build --release`, which also works (use it on Windows, or while developing).

3.  The executable will be located at release section of repository:
    *   **Linux/Mac**: `target/release/chess_engine`
    *   **Windows**: `target/release/chess_engine.exe`

    Builds target CPUs with AVX2 (Intel Haswell / AMD Zen or newer). For older CPUs, delete `.cargo/config.toml` first.

### Development

```bash
cargo test --release                      # perft, NNUE, SEE, hashing and tablebase checks
./target/release/chess_engine bench       # speed + node-count fingerprint of the search
```

A change meant only to make the engine faster must not change the `bench` node count. Anything that does change it should be validated with a match (e.g. `cutechess-cli`).

## Usage

AdityaChess is a command-line engine and does not have its own graphical user interface (GUI). You should use it with a chess GUI like Arena, BanksiaGUI, or CuteChess, or connect it to Lichess using `lichess-bot`.

### Options and commands

| Option | What it does |
| --- | --- |
| `MultiPV` | Shows this many best lines instead of one |
| `Skill Level` | 0 (weakest) to 20 (full strength); analysis with `go infinite` or `go mate` is always at full strength |
| `UCI_Chess960` | Plays Chess960; castling is written as the king taking its own rook |
| `UCI_ShowWDL` | Adds the chances of a win, draw and loss, out of 1000 |

*   `go searchmoves e2e4 d2d4 depth 15` looks only at the given moves.
*   `go mate 4` searches until it finds a mate in at most 4 moves.
*   `go perft 5` counts the positions reachable in 5 moves.

### Using with Lichess-Bot

To connect the engine to Lichess, you can use `lichess-bot`.
Follow the official instructions here: [lichess-bot-devs/lichess-bot](https://github.com/lichess-bot-devs/lichess-bot)

### Required Files for Full Potential

To ensure the engine plays at its maximum strength, the following files should be in the working directory, next to the executable, or in a parent folder of it (running `target/release/chess_engine` finds the copies in the repository root):

1.  **NNUE Network File** (Required)
    *   **File Name**: `nn-62ef826d1a6d.nnue`
    *   **Download**: [Link to Network](https://tests.stockfishchess.org/nns?network_name=nn-62ef826d1a6d&user=)
    *   *Note*: This file is also present in the repository. You must use this exact network file.

2.  **Opening Book** (Recommended)
    *   **File Name**: `Perfect2023.bin`
    *   *Note*: This file is included in the repository. Turn it off with the UCI option `OwnBook`.

3.  **Syzygy Endgame Tablebases** (Optional)
    *   **Download**: [Lichess Tablebases](https://tablebase.lichess.ovh/tables/standard/)
    *   Put them in a `syzygy` folder, or set the `SyzygyPath` option or `SYZYGY_PATH` environment variable.
    *   **Recommendation**: Download 3, 4, 5 and 6-piece (only if you want super good endgames as they consume a lot of space and memory, 2-3-5 is fine) tables.
    *   *Warning*: 7-piece tables require terabytes of disk space. Stick to 5-piece tables for standard use.

## Feel free to contribute
Reach out to me on X: [x](https://x.com/AdityaMandal_)
Or open issue or even better contribute to this project by raising PR

## License

[MIT License](LICENSE)
