# wfs

A familiar file-system CLI over [Walrus](https://www.walrus.xyz/), a
decentralised blob storage protocol.

Walrus itself stores only opaque, content-addressed, immutable, leased
blobs — no folders, no filenames, no hierarchy. `wfs` gives you `mkdir`,
`mv`, `cp`, `rm`, `ls`, `get` on top of that by maintaining a local JSON
**notebook** that maps paths to blob metadata, and — as of this project's
final milestone — publishing that notebook itself onto Walrus, so the
namespace has a durable, fetchable source of truth rather than living only
on one machine.

## Requirements

- Rust (2024 edition)
- The [`walrus`](https://docs.walrus.site/) CLI binary on `PATH`, configured
  with a funded testnet wallet (`sui client balance` / `walrus get-wal`)
- A local Walrus publisher and aggregator running, e.g.:

  ```bash
  walrus publisher --bind-address 127.0.0.1:31415 \
    --sub-wallets-dir ~/.wfs/sub_wallets --n-clients 1 \
    --gas-refill-amount 50000000 --wal-refill-amount 50000000 \
    --sub-wallets-min-balance 20000000

  walrus aggregator --bind-address 127.0.0.1:31416
  ```

  (`--sub-wallets-min-balance` matters: set it comfortably below
  `--gas-refill-amount`, or the sub-wallet can end up holding *just enough*
  total gas, fragmented across coins too small individually to pay for a
  store, with nothing left to trigger a refill. Hit exactly that deadlock
  once — see `eval/README.md`.)

## Build

```bash
cargo build            # release: cargo build --release
cargo test
cargo clippy --all-targets -- -W clippy::pedantic -W clippy::nursery
```

## Usage

```bash
wfs mkdir /docs
wfs mv /docs /archive
wfs cp /archive/report.txt /archive/report-copy.txt
wfs rm /archive/report-copy.txt
wfs ls /
wfs get /archive/report.txt ./report.txt
wfs config              # effective config: ~/.wfs/config.toml merged with defaults
wfs refresh              # rebuild the local notebook cache from Walrus (read-only)
wfs daemon                # dropbox watcher + lease-renewal loop, until Ctrl-C
```

`ls`, `get`, `config`, and `refresh` are reads and never spend WAL.
`mkdir`, `mv`, `cp`, and `rm` change the notebook, which means publishing a
new notebook blob to Walrus — every one of them is a real network
round-trip that costs WAL. That cost, and why it's inherent rather than an
oversight, is explained below.

### The dropbox

`wfs daemon` watches a local folder (`~/wfs-dropbox` by default) for new
files. Anything dropped there is hashed, deduplicated against what's
already stored, batched (by size or time, whichever comes first), and
uploaded — landing automatically at `default_sync_path` in the notebook.
Renaming or organising files is still done explicitly via `mv`/`cp`; the
dropbox is only how bytes get onto Walrus in the first place.

## Configuration

`~/.wfs/config.toml`, all fields optional — a file only needs to mention
what it overrides, everything else falls back to the default shown below
(see `src/config.rs` for the authoritative list):

```toml
dropbox_path = "~/wfs-dropbox"     # default: $HOME/wfs-dropbox
batch_size_bytes = 1048576         # default: 1 MiB
batch_time_secs = 60
reservoir_lease_epochs = 5
renewal_check_interval_secs = 300
renewal_threshold_epochs = 1
default_sync_path = "/synced"      # default: "/" — shown overridden, a common choice
publisher_url = "http://127.0.0.1:31415"
aggregator_url = "http://127.0.0.1:31416"
network_timeout_secs = 1800        # 30 min; a backstop against a hung call, not a latency budget
n_shards = 1000
```

## Architecture

| module | owns |
|---|---|
| `src/walrus.rs` | The only module that talks to Walrus — HTTP (`store`, `fetch`) via `walrus_rs`, CLI subprocess (`delete`, `extend`, `current_epoch`) shelling out to the `walrus` binary. Every call is wrapped in a configurable timeout. |
| `src/metadata.rs` | The local notebook representation and its on-disk cache — serialization, path helpers, the `Entry` enum (`Dir` / `File { blob_id, object_id, end_epoch, content_hash }`). No network. |
| `src/notebook.rs` | The notebook *as a Walrus blob*: the local pointer file, the publish/supersede/delete sequence, the data-loss guard, `wfs refresh`. See its module docs for the full design. |
| `src/commands.rs` | Orchestrates `metadata` + `notebook` + `walrus`; all namespace validation (`mkdir`/`mv`/`cp`/`rm`/`ls`/`get`) lives here. |
| `src/watcher.rs` | The dropbox folder watcher — hash-stability partial-write detection, content-based dedup, batching. |
| `src/renewal.rs` | Background lease-renewal loop, for file blobs and for the notebook blob itself. |
| `src/timing.rs` | Optional, feature-gated (`--features timing`) latency instrumentation for evaluation — see `eval/README.md`. Compiles to nothing when the feature is off. |

`wfs daemon` runs the watcher and the renewal loop concurrently
(`tokio::select!`).

### The notebook lives on Walrus — what that costs

Walrus blobs are immutable, so there is no in-place edit: every notebook
mutation publishes an entirely new blob and repoints a local
`~/.wfs/notebook_pointer.json` at it. `~/.wfs/metadata.json` is a **local
read cache** — a fast mirror of whatever the pointer names, trusted without
re-verification on every read so that `ls` doesn't cost a network
round-trip. The trade-off, made explicit rather than hidden: a second
device's edits are invisible until `wfs refresh` is run; and any command
that *changes* the namespace is now a paid, multi-second network operation
where it used to be an instant local write. Batching in the watcher
amortises this for bulk uploads; a single `mkdir` still pays the full cost.
Full reasoning — including the failure-ordering that guarantees a failed
publish never leaves the local cache and the remote pointer disagreeing —
is in `src/notebook.rs`'s module docs.

Deliberately out of scope: quilting, reservoir storage. Blobs are always
stored `deletable: true`.

## Evaluation

`eval/` holds the harness used to produce the thesis Evaluation chapter's
data: an experiment driver (`run_eval.py`), an analysis/plotting script
with no external dependencies (`analyse.py`), and methodology notes
(`eval/README.md`) covering things like content-dedup pitfalls and
Walrus's read-after-write propagation delay. Run outputs aren't tracked in
git — they're regenerated from a live testnet run:

```bash
cargo build --features timing
python3 eval/run_eval.py --dry-run all   # cost estimate, spends nothing
python3 eval/run_eval.py all             # spends real WAL
python3 eval/analyse.py                  # figures + stats into eval/figures/
```
