# Switching windows on a big client (#12)

A window switch drew every cell of the window three or four times, blank or not, so it grew with columns times rows: at 300x80 it took about 3x tmux's time on a mostly blank window.

Host: Apple M4 Max (16 cores), macOS 27.3.1, shared with other builds: load 26-32 throughout, so read the numbers against each other, not as the host's best. `base` = main `7b1cfd06`, `new` = the branch of this record, both release builds; tmux 3.8a from `cargo xtask ref-tmux`. The servers run side by side and are measured in interleaved batches.

## Before and after

`python3 scripts/bench-window-switch.py --rounds 4 --n 10 base=<7b1cfd06> new=<branch> tmux=<tmux 3.8a>`, twice. Median ms from `C-b n` to the last pane row of the other window (240 switches a cell with no gap, 40 with 30 ms between them). A size here is the window's, and its one pane's: `300x80` is a client PTY of 300x81, one row of it the status line.

| window | lines | gap | base | new | tmux 3.8a |
|---|---|---|---|---|---|
| 100x50 | sparse | 0 ms | 0.42, 0.50 | 0.17, 0.22 | 0.34, 0.40 |
| 100x50 | sparse | 30 ms | 0.68, 0.62 | 0.44, 0.39 | 0.53, 0.52 |
| 100x50 | full | 0 ms | 0.48, 0.72 | 0.36, 0.55 | 0.42, 0.57 |
| 100x50 | full | 30 ms | 0.70, 0.89 | 0.58, 0.75 | 0.59, 0.76 |
| 200x50 | sparse | 0 ms | 0.61, 0.90 | 0.17, 0.29 | 0.31, 0.47 |
| 200x50 | sparse | 30 ms | 0.78, 1.08 | 0.36, 0.47 | 0.43, 0.58 |
| 200x50 | full | 0 ms | 0.82, 1.01 | 0.55, 0.68 | 0.47, 0.60 |
| 200x50 | full | 30 ms | 1.15, 1.26 | 0.86, 0.90 | 0.77, 0.80 |
| 300x80 | sparse | 0 ms | 1.55, 1.54 | 0.40, 0.35 | 0.49, 0.48 |
| 300x80 | sparse | 30 ms | 1.91, 2.15 | 0.64, 0.76 | 0.71, 0.77 |
| 300x80 | full | 0 ms | 2.39, 2.86 | 1.58, 1.86 | 1.15, 1.37 |
| 300x80 | full | 30 ms | 2.77, 2.40 | 1.93, 1.75 | 1.54, 1.24 |

Memory, `--rss 300x80` (11 windows), three runs: base 28.0-32.6 MB, new 27.8-30.4 MB, tmux 8.2-9.3 MB. The spread between runs is larger than any difference between base and new.

## Where the time goes

Median microseconds per switch at 300x80, each step timed alone in one process (a throwaway example over the crates' public API):

| | read the pane | build the scene | compose | copy | diff and write |
|---|---|---|---|---|---|
| 10 characters a line | 60 | 60 | 45 | 4 | 14 |
| full lines | 250 | 60 | 140 | 85 | 230 |

- **Read.** A row's cells come from Ghostty in one call instead of about seven a cell, and are decoded from their bits as a capture's are; the blank end of a row is not read cell by cell.
- **Scene.** Its rows are marked in runs and looked over once, and it keeps each row's spans, which composing looked for twice per cell.
- **Compose.** The rows composed for the last window are composed into again. Each row keeps how many columns it uses, beside its tag.
- **Copy, diff.** Composed rows are copied and compared up to where either row ends. A cell of one ASCII character skips the checks for characters a terminal may draw at another width.

Tried and left out: comparing styles as packed integers instead of field by field was 2.6 against 3.0 ns a cell.

Full lines at 200x50 and up stay slower than tmux: a full window is still read, composed, copied and compared, a cell at a time.

## Raw output

```
load (27.123046875, 27.8359375, 29.99267578125)
100x50  sparse gap= 0ms base: med 0.42 p10 0.39 cpu/sw 0.42  new: med 0.17 p10 0.14 cpu/sw 0.17  tmux: med 0.34 p10 0.30 cpu/sw 0.29
100x50  sparse gap=30ms base: med 0.68 p10 0.63 cpu/sw 0.50  new: med 0.44 p10 0.36 cpu/sw 0.25  tmux: med 0.53 p10 0.44 cpu/sw 0.50
100x50  full   gap= 0ms base: med 0.48 p10 0.45 cpu/sw 0.42  new: med 0.36 p10 0.31 cpu/sw 0.29  tmux: med 0.42 p10 0.38 cpu/sw 0.42
100x50  full   gap=30ms base: med 0.70 p10 0.62 cpu/sw 0.50  new: med 0.58 p10 0.47 cpu/sw 0.25  tmux: med 0.59 p10 0.49 cpu/sw 0.50
200x50  sparse gap= 0ms base: med 0.61 p10 0.58 cpu/sw 0.58  new: med 0.17 p10 0.15 cpu/sw 0.17  tmux: med 0.31 p10 0.29 cpu/sw 0.33
200x50  sparse gap=30ms base: med 0.78 p10 0.75 cpu/sw 0.75  new: med 0.36 p10 0.34 cpu/sw 0.50  tmux: med 0.43 p10 0.41 cpu/sw 0.25
200x50  full   gap= 0ms base: med 0.82 p10 0.77 cpu/sw 0.71  new: med 0.55 p10 0.51 cpu/sw 0.46  tmux: med 0.47 p10 0.43 cpu/sw 0.42
200x50  full   gap=30ms base: med 1.15 p10 1.07 cpu/sw 1.00  new: med 0.86 p10 0.75 cpu/sw 0.75  tmux: med 0.77 p10 0.64 cpu/sw 0.50
300x80  sparse gap= 0ms base: med 1.55 p10 1.42 cpu/sw 1.54  new: med 0.40 p10 0.33 cpu/sw 0.33  tmux: med 0.49 p10 0.43 cpu/sw 0.46
300x80  sparse gap=30ms base: med 1.91 p10 1.73 cpu/sw 1.75  new: med 0.64 p10 0.59 cpu/sw 0.75  tmux: med 0.71 p10 0.64 cpu/sw 0.75
300x80  full   gap= 0ms base: med 2.39 p10 2.22 cpu/sw 2.04  new: med 1.58 p10 1.40 cpu/sw 1.21  tmux: med 1.15 p10 0.96 cpu/sw 1.00
300x80  full   gap=30ms base: med 2.77 p10 2.49 cpu/sw 2.25  new: med 1.93 p10 1.72 cpu/sw 1.50  tmux: med 1.54 p10 1.23 cpu/sw 1.25

load (26.12255859375, 27.44287109375, 29.734375)
100x50  sparse gap= 0ms base: med 0.50 p10 0.44 cpu/sw 0.46  new: med 0.22 p10 0.17 cpu/sw 0.17  tmux: med 0.40 p10 0.35 cpu/sw 0.38
100x50  sparse gap=30ms base: med 0.62 p10 0.58 cpu/sw 0.75  new: med 0.39 p10 0.35 cpu/sw 0.50  tmux: med 0.52 p10 0.45 cpu/sw 0.50
100x50  full   gap= 0ms base: med 0.72 p10 0.59 cpu/sw 0.54  new: med 0.55 p10 0.44 cpu/sw 0.42  tmux: med 0.57 p10 0.47 cpu/sw 0.50
100x50  full   gap=30ms base: med 0.89 p10 0.77 cpu/sw 0.75  new: med 0.75 p10 0.60 cpu/sw 0.50  tmux: med 0.76 p10 0.59 cpu/sw 0.75
200x50  sparse gap= 0ms base: med 0.90 p10 0.80 cpu/sw 0.83  new: med 0.29 p10 0.23 cpu/sw 0.25  tmux: med 0.47 p10 0.41 cpu/sw 0.46
200x50  sparse gap=30ms base: med 1.08 p10 0.96 cpu/sw 1.00  new: med 0.47 p10 0.42 cpu/sw 0.50  tmux: med 0.58 p10 0.53 cpu/sw 0.50
200x50  full   gap= 0ms base: med 1.01 p10 0.92 cpu/sw 0.88  new: med 0.68 p10 0.59 cpu/sw 0.54  tmux: med 0.60 p10 0.51 cpu/sw 0.54
200x50  full   gap=30ms base: med 1.26 p10 1.13 cpu/sw 1.00  new: med 0.90 p10 0.81 cpu/sw 0.75  tmux: med 0.80 p10 0.68 cpu/sw 0.75
300x80  sparse gap= 0ms base: med 1.54 p10 1.47 cpu/sw 1.50  new: med 0.35 p10 0.30 cpu/sw 0.33  tmux: med 0.48 p10 0.44 cpu/sw 0.46
300x80  sparse gap=30ms base: med 2.15 p10 1.89 cpu/sw 1.75  new: med 0.76 p10 0.58 cpu/sw 0.75  tmux: med 0.77 p10 0.61 cpu/sw 0.75
300x80  full   gap= 0ms base: med 2.86 p10 2.48 cpu/sw 2.25  new: med 1.86 p10 1.54 cpu/sw 1.38  tmux: med 1.37 p10 1.05 cpu/sw 1.12
300x80  full   gap=30ms base: med 2.40 p10 2.18 cpu/sw 2.00  new: med 1.75 p10 1.50 cpu/sw 1.25  tmux: med 1.24 p10 1.08 cpu/sw 1.00

rss 300x80 11 windows sparse base     28.0 MB
rss 300x80 11 windows full   base     32.6 MB
rss 300x80 11 windows sparse new      30.1 MB
rss 300x80 11 windows full   new      28.1 MB
rss 300x80 11 windows sparse tmux     8.3 MB
rss 300x80 11 windows full   tmux     9.1 MB
rss 300x80 11 windows sparse base     32.4 MB
rss 300x80 11 windows full   base     29.3 MB
rss 300x80 11 windows sparse new      27.8 MB
rss 300x80 11 windows full   new      30.4 MB
rss 300x80 11 windows sparse tmux     8.2 MB
rss 300x80 11 windows full   tmux     9.1 MB
rss 300x80 11 windows sparse base     28.0 MB
rss 300x80 11 windows full   base     31.6 MB
rss 300x80 11 windows sparse new      30.0 MB
rss 300x80 11 windows full   new      29.2 MB
rss 300x80 11 windows sparse tmux     8.3 MB
rss 300x80 11 windows full   tmux     9.3 MB
```
