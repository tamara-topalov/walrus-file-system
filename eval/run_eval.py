#!/usr/bin/env python3
"""
wfs evaluation driver.

Runs controlled experiments against the real Walrus testnet and captures the
rows the `timing` feature writes to ~/.wfs/logs/timings.csv, attributing each
row to the experiment that produced it.

    python3 eval/run_eval.py --dry-run all      # plan + cost estimate, spends nothing
    python3 eval/run_eval.py latency --n 20
    python3 eval/run_eval.py all
"""

import argparse
import csv
import json
import os
import random
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
BINARY = REPO / "target" / "debug" / "wfs"
WFS_DIR = Path.home() / ".wfs"
TIMINGS = WFS_DIR / "logs" / "timings.csv"
CONFIG = WFS_DIR / "config.toml"
RESULTS = REPO / "eval" / "results"

EVAL_SYNC_PATH = "/eval"
EVAL_BATCH_SECS = 2

KIB = 1024
MIB = 1024 * 1024

SIZE_SWEEP = [4 * KIB, 32 * KIB, 256 * KIB, 1 * MIB, 4 * MIB]

# Batch widths for the amortisation experiment
BATCH_WIDTHS = [1, 2, 5, 10]


# ── plumbing ──────────────────────────────────────────────────────────────


def log(msg):
    print(f"\033[36m[eval]\033[0m {msg}", flush=True)


def die(msg):
    print(f"\033[31m[eval] {msg}\033[0m", file=sys.stderr)
    sys.exit(1)


def count_rows():
    """Number of data rows currently in timings.csv (0 if absent)."""
    if not TIMINGS.exists():
        return 0
    with TIMINGS.open() as fh:
        return max(0, sum(1 for _ in fh) - 1)


def rows_since(start):
    """Data rows appended after row index `start`."""
    if not TIMINGS.exists():
        return []
    with TIMINGS.open() as fh:
        return list(csv.DictReader(fh))[start:]


class Daemon:
    """Runs `wfs daemon` for the duration of an experiment."""

    def __init__(self):
        self.proc = None
        self.logfile = None

    def __enter__(self):
        RESULTS.mkdir(parents=True, exist_ok=True)
        self.logfile = (RESULTS / "daemon.log").open("w")
        log("starting daemon")
        self.proc = subprocess.Popen(
            [str(BINARY), "daemon"],
            stdout=self.logfile,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        deadline = time.time() + 30
        while time.time() < deadline:
            if (RESULTS / "daemon.log").read_text().find("[watcher] watching") >= 0:
                log("daemon ready")
                return self
            if self.proc.poll() is not None:
                die(f"daemon exited early; see {RESULTS / 'daemon.log'}")
            time.sleep(0.2)
        die("daemon did not become ready within 30s")

    def __exit__(self, *_):
        if self.proc and self.proc.poll() is None:
            log("stopping daemon")
            os.killpg(os.getpgid(self.proc.pid), signal.SIGINT)
            try:
                self.proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                os.killpg(os.getpgid(self.proc.pid), signal.SIGKILL)
        if self.logfile:
            self.logfile.close()


class EvalConfig:
    """Swaps in an eval config, restoring the original no matter what."""

    def __init__(self):
        self.backup = None

    def __enter__(self):
        if CONFIG.exists():
            self.backup = CONFIG.read_text()
        original = self.backup or ""
        kept = [
            line
            for line in original.splitlines()
            if not line.strip().startswith(
                ("default_sync_path", "batch_time_secs", "renewal_check_interval_secs")
            )
        ]
        kept.append(f'default_sync_path = "{EVAL_SYNC_PATH}"')
        kept.append(f"batch_time_secs = {EVAL_BATCH_SECS}")
        kept.append("renewal_check_interval_secs = 86400")
        CONFIG.write_text("\n".join(kept) + "\n")
        log(f"config: sync path -> {EVAL_SYNC_PATH}, batch window -> {EVAL_BATCH_SECS}s")
        return self

    def __exit__(self, *_):
        if self.backup is None:
            CONFIG.unlink(missing_ok=True)
        else:
            CONFIG.write_text(self.backup)
        log("config restored")


def dropbox_path():
    """Read the effective dropbox folder out of `wfs config`."""
    out = subprocess.run(
        [str(BINARY), "config"], capture_output=True, text=True, check=True
    ).stdout
    for line in out.splitlines():
        if "dropbox_path" in line:
            return Path(line.split('"')[1] if '"' in line else line.split(":")[1].strip())
    die("could not determine dropbox_path from `wfs config`")


def clear_dropbox(dropbox):
    """Remove eval files between iterations."""
    for stale in dropbox.glob("eval_*.bin"):
        stale.unlink(missing_ok=True)


def drop_file(dropbox, size, tag):
    """Write `size` bytes of unique random content into the dropbox."""
    name = f"eval_{tag}_{random.randrange(16**8):08x}.bin"
    (dropbox / name).write_bytes(os.urandom(size))
    return name


def wait_for_publish(baseline, timeout=400):
    """Block until one more notebook_publish row appears (a batch completed)."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        rows = rows_since(baseline)
        if any(r["operation"] == "notebook_publish" for r in rows):
            return rows
        time.sleep(0.5)
    log(f"WARNING: no batch completed within {timeout}s -- recording what arrived")
    return rows_since(baseline)


def save(name, rows, extra=None):
    """Persist an experiment's rows, tagging each with its experiment fields."""
    RESULTS.mkdir(parents=True, exist_ok=True)
    path = RESULTS / f"{name}.csv"
    fields = ["timestamp", "operation", "bytes", "duration_ms", "success"] + list(
        (extra or {}).keys()
    )
    exists = path.exists()
    with path.open("a", newline="") as fh:
        writer = csv.DictWriter(fh, fieldnames=fields)
        if not exists:
            writer.writeheader()
        for row in rows:
            writer.writerow({**row, **(extra or {})})
    log(f"+{len(rows)} rows -> {path.name}")


# ── experiments ───────────────────────────────────────────────────────────


def exp_latency(args, dropbox):
    """E1: store-latency distribution at one fixed size."""
    size = 256 * KIB
    log(f"E1 latency: {args.n} single-file batches of {size // KIB} KiB")
    for i in range(args.n):
        clear_dropbox(dropbox)
        base = count_rows()
        drop_file(dropbox, size, f"lat{i}")
        rows = wait_for_publish(base)
        save("latency", rows, {"sample": i, "file_bytes": size})
        log(f"  sample {i + 1}/{args.n} done")


def exp_sizes(args, dropbox):
    """E2: latency and notebook overhead across file sizes."""
    log(f"E2 size sweep: {len(SIZE_SWEEP)} sizes x {args.reps} reps")
    for size in SIZE_SWEEP:
        for rep in range(args.reps):
            clear_dropbox(dropbox)
            base = count_rows()
            drop_file(dropbox, size, f"sz{size}")
            rows = wait_for_publish(base)
            save("sizes", rows, {"file_bytes": size, "rep": rep})
            log(f"  {size // KIB} KiB rep {rep + 1}/{args.reps} done")


def exp_batching(args, dropbox):
    """E3: how well a batch amortises the notebook publish."""
    log(f"E3 batching: widths {BATCH_WIDTHS} x {args.reps} reps")
    for width in BATCH_WIDTHS:
        for rep in range(args.reps):
            clear_dropbox(dropbox)
            base = count_rows()
            for i in range(width):
                drop_file(dropbox, 8 * KIB, f"b{width}_{i}")
            rows = wait_for_publish(base)
            save("batching", rows, {"batch_width": width, "rep": rep})
            log(f"  width {width} rep {rep + 1}/{args.reps} done")


def exp_reads(args, dropbox):
    """E4: read latency, and the read/write asymmetry."""
    log(f"E4 reads: storing {args.reps} files then fetching each back")
    stored = []
    for rep in range(args.reps):
        clear_dropbox(dropbox)
        base = count_rows()
        name = drop_file(dropbox, 256 * KIB, f"rd{rep}")
        rows = wait_for_publish(base)
        save("reads", rows, {"phase": "write", "rep": rep})
        stored.append(name)
        
    log("waiting 120s for read-path propagation before fetching")
    time.sleep(120)

    for rep, name in enumerate(stored):
        base = count_rows()
        out = Path("/tmp") / f"wfs_eval_read_{rep}.bin"
        out.unlink(missing_ok=True)
        result = subprocess.run(
            [str(BINARY), "get", f"{EVAL_SYNC_PATH}/{name}", str(out)],
            capture_output=True,
            text=True,
        )
        if result.returncode != 0:
            log(f"  read {rep + 1} FAILED: {result.stderr.strip()[:160]}")
        save("reads", rows_since(base), {"phase": "read", "rep": rep})
        out.unlink(missing_ok=True)
        log(f"  read {rep + 1}/{args.reps} done")


def exp_mutations(args, _dropbox):
    """E5: the cost of a pure namespace change -- the usability regression."""
    log(f"E5 mutations: {args.reps} mkdir + {args.reps} rm")
    for rep in range(args.reps):
        path = f"/evaldir_{rep}_{random.randrange(16**6):06x}"
        for op in ("mkdir", "rm"):
            base = count_rows()
            started = time.time()
            subprocess.run([str(BINARY), op, path], capture_output=True, text=True)
            wall = int((time.time() - started) * 1000)
            save(
                "mutations",
                rows_since(base),
                {"command": op, "rep": rep, "wall_ms": wall},
            )
        log(f"  mkdir+rm {rep + 1}/{args.reps} done")


EXPERIMENTS = {
    "latency": exp_latency,
    "sizes": exp_sizes,
    "batching": exp_batching,
    "reads": exp_reads,
    "mutations": exp_mutations,
}


# ── cost estimation ───────────────────────────────────────────────────────


def estimate(which, args):
    """Rough store count and WAL estimate, so nothing is run blind."""
    stores = {
        "latency": args.n * 2,
        "sizes": len(SIZE_SWEEP) * args.reps * 2,
        "batching": sum(w + 1 for w in BATCH_WIDTHS) * args.reps,
        "reads": args.reps * 2,
        "mutations": args.reps * 2,
    }
    total = sum(stores[k] for k in which)
    print("\n  experiment    stores (content + notebook)")
    print("  " + "-" * 44)
    for k in which:
        print(f"  {k:<13} {stores[k]}")
    print("  " + "-" * 44)
    print(f"  {'TOTAL':<13} {total}")
    # ~0.005 WAL/store 
    print(f"\n  estimated WAL:  ~{total * 0.005:.2f} (floor; larger blobs cost more)")
    print(f"  estimated time: ~{total * 20 // 60} min at ~20s per store\n")


def wallet_balance():
    try:
        out = subprocess.run(
            ["sui", "client", "balance"], capture_output=True, text=True, timeout=90
        ).stdout
        wal = sui = None
        for line in out.splitlines():
            if "WAL" in line:
                wal = line.split("│")[3].strip() if "│" in line else line
            elif "Sui" in line and "balance" not in line.lower():
                sui = line.split("│")[3].strip() if "│" in line else line
        return {"wal": wal, "sui": sui}
    except Exception as err:  # noqa: BLE001 
        return {"error": str(err)}


def main():
    parser = argparse.ArgumentParser(description="wfs evaluation driver")
    parser.add_argument(
        "experiment", choices=list(EXPERIMENTS) + ["all"], help="which experiment"
    )
    parser.add_argument("--n", type=int, default=20, help="samples for E1 (default 20)")
    parser.add_argument(
        "--reps", type=int, default=3, help="repetitions per condition (default 3)"
    )
    parser.add_argument("--dry-run", action="store_true", help="plan only, spend nothing")
    args = parser.parse_args()

    which = list(EXPERIMENTS) if args.experiment == "all" else [args.experiment]

    if not BINARY.exists():
        die("binary missing - run: cargo build --features timing")
    built_with_timing = (
        subprocess.run(
            ["grep", "-qa", "timestamp,operation,bytes", str(BINARY)]
        ).returncode
        == 0
    )
    if not built_with_timing:
        die("binary lacks instrumentation - run: cargo build --features timing")

    estimate(which, args)
    if args.dry_run:
        log("dry run - nothing spent")
        return

    RESULTS.mkdir(parents=True, exist_ok=True)
    before = wallet_balance()
    log(f"wallet before: {before}")
    started = time.time()

    dropbox = dropbox_path()
    dropbox.mkdir(parents=True, exist_ok=True)

    with EvalConfig(), Daemon():
        for name in which:
            log(f"=== {name} ===")
            EXPERIMENTS[name](args, dropbox)

    after = wallet_balance()
    (RESULTS / "run_metadata.json").write_text(
        json.dumps(
            {
                "experiments": which,
                "n": args.n,
                "reps": args.reps,
                "wallet_before": before,
                "wallet_after": after,
                "elapsed_secs": round(time.time() - started),
                "size_sweep": SIZE_SWEEP,
                "batch_widths": BATCH_WIDTHS,
            },
            indent=2,
        )
    )
    log(f"wallet after: {after}")
    log(f"done in {(time.time() - started) / 60:.1f} min -> {RESULTS}")
    log("now run: python3 eval/analyse.py")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        die("interrupted - config and daemon were restored by their context managers")
