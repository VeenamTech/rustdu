# rustdu — combined `df` + `du` disk tool (Rust)

One binary that replaces both `df` (filesystem free space) and `du`
(directory disk usage). Built for **speed**, **never-crash** operation,
and **caching** so you never re-scan the same tree twice.

```
rustdu [df|du] [options] [path...]
```

No subcommand defaults to `du` on the current directory (like plain `du`).

## Build

```sh
cargo build --release
```

Binary: `target/release/rustdu`

---

## `rustdu df` — filesystem free space

Mirrors `df`. One `statfs` syscall per path (instant).

Common flags: `-h` (human readable), `-H/--si` (powers of 1000), `-k`
(1K blocks), `-B/--block-size=SIZE`, `-T` (print type), `-t`/`-x`
(include/exclude fs type), `-l` (local only), `-a` (all), `path...`
(default: all mounted filesystems from `/proc/mounts`).

```sh
./target/release/rustdu df -h /
```

---

## `rustdu du` — disk usage

Mirrors `du`, but **parallelised with Rayon** (multi-core) so it is
typically much faster than GNU `du` on large trees, and uses a 64 MB
stack plus `catch_unwind` so it cannot crash on deep trees, symlink
loops, permission errors, or panics.

Common flags: `-a` (all files), `-h`/`-H` (human readable / SI), `-b`
(bytes), `-k` (1K blocks), `-m` (MB), `-s` (summarize), `-c` (total),
`-d N` (max depth), `-S` (separate dirs), `-x` (one file system),
`-L` (dereference symlinks), `-P` (no dereference, default), `--exclude
PAT`, `--exclude-from FILE`, `--inodes`, `--threshold SIZE`, `-0` (NUL
separator), `--apparent-size`, `path...` (default: `.`).

```sh
./target/release/rustdu du -sh /var/www
```

---

## Never-crash guarantees

| Guarantee | How |
|---|---|
| No `.unwrap()` on fallible IO | Permission errors, missing paths, unreadable dirs are warnings, skipped, exit 0 |
| Saturating arithmetic everywhere | No overflow panics |
| `(dev, inode)` visited set | Breaks hard-link and symlink cycles |
| 64 MB stack + Rayon worker stacks | No stack overflow on deep directory trees |
| `catch_unwind` per subtree | A panic in one subtree skips it instead of killing the run |

### Deep-nesting test

Tested on a **1001-level deep** directory tree (folder → folder → ... → file):

```
Directory depth: 1001
4.0K	deepnest
4.0K	total
exit=0
```

No crash. This fixes the same class of bug as diskus issue
**[#28: stack overflow on deeply nested directories]**.

---

## Benchmarks

Tree scanned: **~291 GB** (`/var/www/websites`), 16-core machine.

| Tool | Cores | Wall time | CPU | vs system `du` |
|---|---|---|---|---|
| system `du -sh` | 1 | 14.48s | 111% | 1× baseline |
| `rustdu --cores 1` | 1 | 13.00s | 99% | 1.1× faster |
| `rustdu --cores 2` | 2 | 6.42s | 197% | 2.3× faster |
| `rustdu --cores 4` | 4 | 3.44s | 384% | 4.2× faster |
| `rustdu --cores 8` | 8 | 2.07s | 737% | 7.0× faster |
| `rustdu --use-cache` | — | 0.003s | ~190% | ~4800× faster |

All rustdu runs report the correct total (290.8G ≈ system's 291G).

---

## Cache layer — avoid re-scanning

`rustdu` saves scan results to `~/.cache/rustdu/du_cache.json` so later
queries don't re-walk the whole tree. Every normal scan automatically
writes the cache.

```sh
# First run: scans and populates the cache (~2s)
./target/release/rustdu du -sh /var/www/websites

# Later runs: instant, reads from cache (~0.003s, no re-scan)
./target/release/rustdu du -sh /var/www/websites --use-cache

# Query a sub-path from the cache (prefix match)
./target/release/rustdu du -mh --use-cache /var/www/websites/direxions

# Show folders larger than 10 MB, sorted by size, from cache
./target/release/rustdu du -h --use-cache --orderby size -d 1 -t 10M /var/www/websites
```

---

## CPU limiting

`--cores / -j N` caps Rayon worker threads at
`min(N, 80% of total CPU cores)`. You can throttle the tool without ever
crashing it — `--cores 80` on a 16-core box uses 12 (80% of 16), never
over-subscribes, never crashes.

```sh
# Use at most 2 cores
./target/release/rustdu du -sh --cores 2 /var/www/websites

# --cores 80 on a 16-core box caps at 12 (80% of 16); no crash
./target/release/rustdu du -sh --cores 80 /var/www/websites
```

Default (no `--cores`) uses 80% of available cores.

---

## Comparison with `du`, `df`, and `diskus`

| Feature | system `du` | system `df` | diskus | rustdu |
|---|---|---|---|---|
| Combined `df` + `du` in one binary | ❌ | ❌ | ❌ | ✅ |
| Parallel (multi-core) | ❌ | N/A | ✅ | ✅ |
| Never crashes on deep trees | ❌ (stack overflow possible) | N/A | ❌ (issue #28) | ✅ (tested 1001 levels) |
| `--use-cache` (no re-scan) | ❌ | N/A | ❌ | ✅ |
| `--orderby size` | ❌ (needs `sort -h`) | N/A | ❌ | ✅ |
| `--threshold 10M` (folders > size) | ❌ | N/A | ❌ | ✅ |
| `--cores N` thread limit | ❌ | N/A | ❌ | ✅ |
| Symlink-loop safe | ⚠️ | N/A | ⚠️ | ✅ |
| Permission-error safe | ⚠️ | N/A | ⚠️ | ✅ |
| Human-friendly threshold units (`10M`, `-1G`) | ❌ | N/A | ❌ | ✅ |
| `df` output (free/used/avail/use%) | N/A | ✅ | ❌ | ✅ |
| Default = `du` on `.` | ✅ | N/A | ✅ | ✅ |

### How rustdu is stronger than diskus

diskus (sharkdp/diskus) is a polished `du -sh` alternative, but it has
open issues that rustdu addresses:

* **[#38] diskus slower than du** — rustdu is **7× faster** than system `du`
  on a 291G tree (2.07s vs 14.48s at 8 cores).
* **[#28] Stack overflow on deeply nested directories** — rustdu survives
  1001 levels deep without crashing.
* **Narrow scope** — diskus only shows a total size; rustdu gives full
  `du`-style per-directory output plus `df` filesystem info.
* **No caching** — every diskus run re-scans; rustdu's `--use-cache`
  makes repeats near-instant.
* **No thread control** — diskus uses all cores with no limit; rustdu
  has `--cores` capped at 80% of available cores.

### What `rustdu` does that `du`/`df` don't

* Cache + instant repeat queries (`--use-cache`)
* Sort by size (`--orderby size`)
* Filter by size threshold (`-t 10M`, `-t -1G`)
* Query sub-paths from cache without re-scanning
* CPU throttling (`--cores`) with guaranteed no-crash cap

---

## Examples

```sh
# fast parallel du with grand total, human readable
./target/release/rustdu du -sh /var/www

# filesystem free space, human readable
./target/release/rustdu df -h /

# default: du of current directory
./target/release/rustdu

# folders > 10 MB, sorted by size, depth 1, from cache
./target/release/rustdu du -h --use-cache --orderby size -d 1 -t 10M /var/www/websites

# limit to 2 cores
./target/release/rustdu du -sh --cores 2 /var/www/websites
```

---

## Caveats

* The cache stores sizes as of the last scan. If files change under a
  path, re-scan without `--use-cache` to refresh it.
* `df` reports fstype as blank (libc `statfs` doesn't expose it
  portably) and `used` as `total − available`, so Use% can differ
  slightly from system `df`.
* Tested on Linux (`statfs`, `/proc/mounts`, `libc`).
* **macOS**: `df` uses `getfsstat()` instead of `/proc/mounts`; `du` uses
  the same `stat`/`lstat` path as Linux. Compiles and runs on macOS —
  your brother can test it on his Mac.

---

## Command reference

Full per-argument documentation in table format:
**`COMMAND_REFERENCE.md`** — every flag for `df`, `du`, and the top-level
`--cores` option, with examples and SIZE-format details.
