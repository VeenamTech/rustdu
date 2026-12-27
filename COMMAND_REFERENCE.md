# rustdu Command Reference

Reference for every argument accepted by `rustdu df` and `rustdu du`,
plus the top-level `--cores` option.

## Platform Support

| Platform | `df` | `du` | Notes |
|---|---|---|---|
| Linux | ✅ `/proc/mounts` + `statfs` | ✅ Full support | Tested |
| macOS | ✅ `getfsstat()` + `statfs` | ✅ Full support | Compiles; test on your Mac |
| Windows | ❌ | ❌ | Not supported (different Win32 APIs) |

---

## Top-level options

These apply to the `rustdu` binary itself (before any subcommand).

| Argument | Description |
|---|---|
| `--cores N`, `-j N` | Cap Rayon worker threads at `min(N, 80% of total CPU cores)`. Never crashes or over-subscribes. Example: `--cores 80` on a 16-core box uses 12 cores. Default (omitted): 80% of available cores. |
| `--help`, `-h` | Print help for the binary or a subcommand. |
| `--version`, `-V` | Print version and exit. |

---

## `rustdu df` — file system disk space usage

Mirrors GNU `df`. One `statfs` syscall per path (instant).

### Table

| Argument | Description |
|---|---|
| `-a`, `--all` | Include pseudo, duplicate, inaccessible file systems. |
| `-B`, `--block-size=SIZE` | Scale sizes by SIZE before printing (e.g. `-BM` = 1 MiB units). See SIZE format below. |
| `-h`, `--human-readable` | Print sizes in powers of 1024 (e.g. 1023M). |
| `-H`, `--si` | Print sizes in powers of 1000 (e.g. 1.1G). |
| `-k` | Like `--block-size=1K`. |
| `-l`, `--local` | Limit listing to local file systems only. |
| `-T`, `--print-type` | Print file system type column. |
| `-t`, `--type=TYPE` | Limit listing to file systems of type TYPE. |
| `-x`, `--exclude-type=TYPE` | Limit listing to file systems not of type TYPE. |
| `paths` | Paths to query. Default: all mounted file systems from `/proc/mounts`. |

### Example

```sh
./target/release/rustdu df -h /
./target/release/rustdu df -T -t ext4
```

---

## `rustdu du` — estimate file space usage

Mirrors GNU `du`, but parallelised with Rayon (multi-core), never-crash
hardened, and with caching + ordering extensions.

### Table

| Argument | Description |
|---|---|
| `-a`, `--all` | Write counts for all files, not just directories. |
| `-A`, `--apparent-size` | Print apparent sizes (st_size), not disk usage. |
| `-B`, `--block-size=SIZE` | Scale sizes by SIZE before printing (e.g. `-BM`). |
| `-b`, `--bytes` | Equivalent to `--apparent-size --block-size=1`. |
| `-c`, `--total` | Produce a grand total. |
| `-d`, `--max-depth=N` | Print total for a directory only if N or fewer levels below the argument. `-d 0` equals `--summarize`. |
| `-h`, `--human-readable` | Print sizes in human-readable format (powers of 1024). |
| `--inodes` | List inode usage instead of block usage. |
| `-k` | Like `--block-size=1K`. |
| `-l`, `--count-links` | Count sizes many times if hard-linked. |
| `-L`, `--dereference` | Follow all symbolic links. |
| `-D`, `--dereference-args` | Follow only symlinks listed on the command line (alias: `-H`). |
| `-P`, `--no-dereference` | Don't follow any symbolic links (default). |
| `-m` | Like `--block-size=1M`. |
| `-0`, `--null` | End each output line with a NUL byte rather than a newline. |
| `--si` | Like `-h`, but powers of 1000 not 1024. |
| `-x`, `--one-file-system` | Skip directories on different file systems. |
| `-t`, `--threshold=SIZE` | Exclude entries smaller than SIZE if positive, greater if SIZE if negative. Human-friendly units accepted: `10M`, `-1G`, `500K` (plain number = bytes). |
| `-S`, `--separate-dirs` | Do not include the size of subdirectories in the parent total. |
| `-s`, `--summarize` | Display only a total for each argument (`-d 0`). |
| `--exclude=PATTERN` | Exclude files matching PATTERN (glob `*`, `?`, `[...]`). |
| `--exclude-from=FILE` | Exclude files matching any pattern in FILE (one per line). |
| `--use-cache` | Read results from `~/.cache/rustdu/du_cache.json` instead of re-scanning. Populates the cache on the first scan. |
| `--orderby=FIELD` | Sort output by FIELD (descending). Supported: `size`. |
| `paths` | Paths to scan. Default: current directory (`.`). |

### SIZE format

A SIZE argument is an integer with optional unit:
- `K`, `M`, `G`, `T`, `P`, `E`, `Z`, `Y` — powers of 1024
- `KB`, `MB`, `GB`, … — powers of 1000
- Binary prefixes also accepted: `KiB` = `K`, `MiB` = `M`, etc.
- For `--threshold`, a leading `-` means “entries greater than this size”.

### Examples

```sh
# Summarize current directory
./target/release/rustdu du -sh .

# Folders larger than 10 MB, sorted by size, depth 1, from cache
./target/release/rustdu du -h --use-cache --orderby size -d 1 -t 10M /var/www/websites

# All files, apparent size, bytes
./target/release/rustdu du -ab /path

# Limit to 2 cores, never over-subscribe
./target/release/rustdu du -sh --cores 2 /var/www/websites
```

---

## Default behaviour

Running `rustdu` with no subcommand is the same as:

```sh
rustdu du .
```

---

## Related

See `README.md` for build instructions, benchmarks, never-crash guarantees,
deep-nesting tests, cache details, and comparison with `du`/`df`/`diskus`.
