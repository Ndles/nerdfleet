"""Make a training run visible to nerdfleet: copy this file next to your training script.

Standard library only, Python 3.8+. It does two things:

- writes the run's metrics as JSON lines to ``<run_dir>/train.jsonl``, one flat object per step, which
  nerdfleet's agent tails;
- writes a run card (docs/runcards.md) to ``~/.local/state/runcards/``, which tells nerdfleet's agent the run
  exists, where its metrics are and how far it goes, and marks it finished or failed when it ends.

    from runcard import Run

    with Run("runs/exp1", name="exp1", max_steps=10_000) as run:
        for step in range(1, 10_001):
            loss = train_step()
            run.log(step, loss=loss, lr=sched.get_last_lr()[0])
            if step % 500 == 0:
                run.log(step, val_loss=evaluate())

In a multi-process job (DDP, FSDP), use it in the process that logs, usually rank 0 only. Nothing here ever
raises into your training loop or waits on anything: a card or a line that cannot be written is skipped, with
one message on stderr. Run this file to see a pretend run on nerdfleet's card: ``python runcard.py``.
"""

from __future__ import annotations

import hashlib
import json
import math
import os
import sys
import time
from pathlib import Path


def _cards_dir() -> Path:
    return Path(os.environ.get("RUNCARDS_DIR") or Path.home() / ".local/state/runcards")


def _start_ticks(pid: int) -> int | None:
    """Field 22 of /proc/<pid>/stat: lets a watcher tell this process from a later one with the same pid."""
    try:
        return int(Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[19])
    except (OSError, ValueError, IndexError):
        return None


class Run:
    """One training run: its metrics file and its card. A context manager; or call ``end()`` yourself."""

    def __init__(self, run_dir, *, name: str | None = None, max_steps: int = 0, start_step: int = 0,
                 metrics: str = "train.jsonl") -> None:
        self.dir = Path(run_dir).resolve()
        self.name = name or self.dir.name
        self.max_steps, self.start_step = int(max_steps), int(start_step)
        self.metrics = self.dir / metrics
        self._card = _cards_dir() / (hashlib.sha256(f"run:{self.dir}".encode()).hexdigest()[:16] + ".json")
        self._warned = False
        self._file = None
        try:
            self.dir.mkdir(parents=True, exist_ok=True)
            self._file = self.metrics.open("a", encoding="utf-8")
        except OSError as e:
            self._warn(e)
        self._write_card("running")

    def log(self, step: int, **values: float) -> None:
        """One line: ``{"step": step, **values}``. Log the training loss as ``loss`` and an eval loss as
        ``val_loss`` (on a line of its own or with the step's), and nerdfleet knows what they are.
        A non-finite loss is fine: it is counted and raises an alert."""
        if self._file is None:
            return
        record = {"step": int(step), **{k: float(v) for k, v in values.items()}}
        if "loss" in record:
            record["nonfinite"] = int(not math.isfinite(record["loss"]))
        try:
            self._file.write(json.dumps(record) + "\n")
            self._file.flush()
        except OSError as e:
            self._warn(e)

    def end(self, failed: bool = False) -> None:
        """Mark the run finished (or failed). A run that dies without this reads as died, which is right."""
        if self._file is not None:
            self._file.close()
            self._file = None
        self._write_card("failed" if failed else "finished")

    def __enter__(self) -> "Run":
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.end(failed=exc_type is not None)

    def _write_card(self, status: str) -> None:
        now = int(time.time() * 1000)
        card = {"version": 1, "kind": "run", "name": self.name, "run_dir": str(self.dir),
                "metrics": str(self.metrics), "format": "jsonl", "start_step": self.start_step,
                "max_steps": self.max_steps, "pid": os.getpid(), "pid_start": _start_ticks(os.getpid()),
                "started_ms": getattr(self, "_started", now), "status": status,
                "ended_ms": None if status == "running" else now}
        self._started = card["started_ms"]
        try:
            self._card.parent.mkdir(parents=True, exist_ok=True)
            tmp = self._card.with_suffix(f".{os.getpid()}.tmp")
            tmp.write_text(json.dumps(card, indent=1) + "\n")
            os.replace(tmp, self._card)              # atomic: a reader never sees half a card
        except OSError as e:
            self._warn(e)

    def _warn(self, e: OSError) -> None:
        if not self._warned:
            self._warned = True
            print(f"[runcard] {type(e).__name__}: {e}; training carries on", file=sys.stderr, flush=True)


if __name__ == "__main__":
    # A pretend run of two minutes: watch it on this host's card in nerdfleet.
    import random

    run_dir = Path(sys.argv[1] if len(sys.argv) > 1 else "/tmp/runcard-demo/run1")
    with Run(run_dir, name="runcard-demo", max_steps=120) as run:
        for step in range(1, 121):
            run.log(step, loss=3.0 / math.sqrt(step) + 1.2 + random.uniform(-0.05, 0.05), lr=3e-4)
            if step % 30 == 0:
                run.log(step, val_loss=3.1 / math.sqrt(step) + 1.25)
            time.sleep(1)
    print(f"done: {run.metrics}")
