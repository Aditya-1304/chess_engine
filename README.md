# AdiChess Engine

AdiChess is a strong UCI chess engine written in Rust. It has its own search and its own code for running a Stockfish neural network. In chess programs it shows up as `AdityaChess`.

## Strength

A match against full-strength Stockfish 18, 100 games at 10 seconds + 0.1 per move, one thread each:

| Wins | Losses | Draws | Score |
| --- | --- | --- | --- |
| 26 | 33 | 41 | 46.5% |

That is about 24 Elo behind, but 100 games only measure it to within roughly 50 Elo. Much of this strength comes from the network, which was made by the Stockfish project (see [Credits](#credits)).

## Features

*   **Search**: principal variation search with aspiration windows, singular extensions and multi-cut, null move pruning with verification, ProbCut, reverse futility pruning, razoring, late move reductions and pruning guided by history, and quiescence search.
*   **Move ordering**: staged move picker with butterfly, continuation, capture and pawn-structure histories.
*   **Evaluation**: the Stockfish 19 NNUE network, run by our own Rust code with incremental updates and AVX2/AVX-VNNI, plus correction history.
*   **Multi-threading**: Lazy SMP with a shared lock-free hash table.
*   **Endgames**: Syzygy tablebases, both in the search and at the root.
*   **Extras**: opening book, pondering, MultiPV, Chess960, mate search, skill levels and win/draw/loss output.

The search settings were tuned over 60,000 games.

## Installation

You need a 64-bit x86 processor with AVX2 (Intel Haswell, AMD Zen or newer).

### Download

Get the package for Windows or Linux from the [Releases](../../releases) page, extract it, and point your chess program at `AdityaChess-<version>.exe` or `AdityaChess-<version>`. Keep the files together: the engine needs the network file next to it.

### Build from source

You need [Rust](https://www.rust-lang.org/tools/install).

1.  Clone the repository:
    ```bash
    git clone https://github.com/Aditya-1304/chess_engine.git
    cd chess_engine
    ```

2.  Download the network (94 MB, too large to keep in the repository):
    ```bash
    ./download-net.sh
    ```
    On Windows, run this in Git Bash, or download [nn-1a298aa575a0.nnue](https://tests.stockfishchess.org/api/nn/nn-1a298aa575a0.nnue) yourself and put it in the `chess_engine` folder.

3.  Build the engine:
    ```bash
    cargo build --release
    ```

The engine is then `target/release/chess_engine` (`chess_engine.exe` on Windows).

On a processor without AVX2, delete `.cargo/config.toml` before building. The engine will be much slower.

## Usage

The engine has no board of its own. Add it to a chess program that supports UCI, such as CuteChess, BanksiaGUI or Arena, or connect it to Lichess with [lichess-bot](https://github.com/lichess-bot-devs/lichess-bot).

### Files

The engine looks for these in the working directory, next to the executable, and in the folders above it, so `target/release/chess_engine` finds the copies in the repository.

| File | Needed? | Notes |
| --- | --- | --- |
| `nn-1a298aa575a0.nnue` | Yes | Only this exact network works. Without it the engine prints a warning and plays far weaker. |
| `Perfect2023.bin` | Optional | Opening book, included. Turn it off with `OwnBook`. |
| `syzygy/` | Optional | [Endgame tablebases](https://tablebase.lichess.ovh/tables/standard/). 3 to 5 pieces is plenty; 6 pieces need far more disk space. You can also set `SyzygyPath` or the `SYZYGY_PATH` environment variable. |

### Options

| Option | Default | What it does |
| --- | --- | --- |
| `Threads` | depends on the computer | Number of threads to search with |
| `Hash` | 128 | Hash table size in MB |
| `Ponder` | false | Thinks during the opponent's time |
| `OwnBook` | true | Plays opening moves from the book |
| `MultiPV` | 1 | Shows this many best lines |
| `Skill Level` | 20 | 0 (weakest) to 20 (full strength). `go infinite` and `go mate` always use full strength |
| `Contempt` | 0 | Avoids draws against weaker opponents, 0 to 100: a draw counts as this many centipawns worse, and positions with many pieces as better. 50 gained about 28 Elo against an engine 240 Elo weaker, and lost about 10 against an equal one. Not used in analysis |
| `UCI_Chess960` | false | Plays Chess960; castling is written as the king taking its own rook |
| `UCI_ShowWDL` | false | Adds the chances of a win, draw and loss, out of 1000 |
| `SyzygyPath` | empty | Folder with the tablebases |
| `Move Overhead` | 30 | Milliseconds kept back per move for delays; raise it for online play |

### Commands

Besides the usual UCI commands:

*   `go searchmoves e2e4 d2d4 depth 15` looks only at the given moves.
*   `go mate 4` searches for a mate in at most 4 moves.
*   `go perft 5` counts the positions reachable in 5 moves.
*   `d` prints the board and `eval` prints the evaluation.

## Development

```bash
cargo test --release                   # needs the network file
./target/release/chess_engine bench    # speed, and a node count that identifies the search
```

A change meant only to make the engine faster must not change the `bench` node count. Test anything that does change it with a match, for example with `cutechess-cli`.

## Credits

*   The evaluation network, `nn-1a298aa575a0.nnue`, is the work of the [Stockfish](https://github.com/official-stockfish/Stockfish) project and its contributors, and is the network of Stockfish 19. They publish their [networks](https://github.com/official-stockfish/networks) under the CC0 license.
*   Many search ideas come from Stockfish and [Reckless](https://github.com/codedeliveryservice/Reckless), written anew for this engine.
*   Tablebase probing uses [pyrrhic-rs](https://crates.io/crates/pyrrhic-rs).

## Contributing

Open an issue or a pull request, or reach me on [X](https://x.com/AdityaMandal_).

## License

The code is under the [MIT License](LICENSE).
