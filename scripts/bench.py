#!/usr/bin/env python3
"""Benchmark kumoba VM lifecycle, file I/O, concurrency, memory ops, and desktop latency.

Runs against a live kumobad using the kumoba CLI and emits a Markdown summary
plus optional JSON and Markdown artifact files (suitable for local dev checks
and GitHub Release artifacts).
"""

from __future__ import annotations

import argparse
import concurrent.futures
import datetime as dt
import json
import math
import os
import platform
import shlex
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


def read_cpu_model() -> str:
    if sys.platform == "darwin":
        res = subprocess.run(
            ["sysctl", "-n", "machdep.cpu.brand_string"],
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode == 0 and res.stdout.strip():
            return res.stdout.strip()
    cpuinfo = Path("/proc/cpuinfo")
    if cpuinfo.is_file():
        for line in cpuinfo.read_text(encoding="utf-8", errors="replace").splitlines():
            if line.lower().startswith("model name"):
                _, _, value = line.partition(":")
                if value.strip():
                    return value.strip()
    return platform.processor() or platform.machine()


def read_memory_gib() -> float | None:
    if sys.platform == "darwin":
        res = subprocess.run(
            ["sysctl", "-n", "hw.memsize"],
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode == 0 and res.stdout.strip().isdigit():
            return round(int(res.stdout.strip()) / (1024**3), 1)
    meminfo = Path("/proc/meminfo")
    if meminfo.is_file():
        for line in meminfo.read_text(encoding="utf-8", errors="replace").splitlines():
            if line.startswith("MemTotal:"):
                parts = line.split()
                if len(parts) >= 2 and parts[1].isdigit():
                    return round(int(parts[1]) / (1024**2), 1)
    return None


def is_virtualized() -> bool:
    if os.environ.get("GITHUB_ACTIONS") == "true":
        return True
    cpuinfo = Path("/proc/cpuinfo")
    if cpuinfo.is_file():
        for line in cpuinfo.read_text(encoding="utf-8", errors="replace").splitlines():
            if line.lower().startswith("flags"):
                _, _, value = line.partition(":")
                if "hypervisor" in value.split():
                    return True
                break
    return False


def read_host_info(info: dict[str, Any]) -> dict[str, Any]:
    host: dict[str, Any] = {
        "os": info.get("platform", {}).get("os", sys.platform),
        "arch": info.get("platform", {}).get("arch", platform.machine()),
        "cpu": read_cpu_model(),
        "diskMode": info.get("diskMode", "unknown"),
    }
    cpus = os.cpu_count()
    if cpus is not None:
        host["cpus"] = cpus
    memory_gib = read_memory_gib()
    if memory_gib is not None:
        host["memoryGib"] = memory_gib
    if is_virtualized():
        host["virtualized"] = True
    if os.environ.get("GITHUB_ACTIONS") == "true":
        host["runner"] = "GitHub Actions runner"
    return host


def format_host_line(host: dict[str, Any]) -> str:
    specs: list[str] = []
    if isinstance(host.get("cpus"), int):
        unit = "vCPUs" if host.get("virtualized") or host.get("runner") else "CPUs"
        specs.append(f"{host['cpus']} {unit}")
    if isinstance(host.get("memoryGib"), (int, float)):
        specs.append(f"{host['memoryGib']:.1f} GiB RAM")
    details: list[str] = []
    if host.get("cpu"):
        details.append(str(host["cpu"]))
    if host.get("runner"):
        details.append(str(host["runner"]))
    summary = ", ".join(specs)
    if summary and details:
        return f"`{host['os']}/{host['arch']}` — {summary} ({'; '.join(details)})"
    if summary:
        return f"`{host['os']}/{host['arch']}` — {summary}"
    if details:
        return f"`{host['os']}/{host['arch']}` — {'; '.join(details)}"
    return f"`{host['os']}/{host['arch']}`"


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, math.ceil((pct / 100.0) * len(ordered)) - 1))
    return ordered[idx]


def summarize_ms(samples: list[float]) -> dict[str, Any]:
    return {
        "n": len(samples),
        "minMs": round(min(samples), 2),
        "p50Ms": round(percentile(samples, 50), 2),
        "p95Ms": round(percentile(samples, 95), 2),
        "maxMs": round(max(samples), 2),
        "meanMs": round(statistics.fmean(samples), 2),
    }


class Runner:
    def __init__(self, cli: list[str], env: dict[str, str]):
        self.cli = cli
        self.env = env
        self.created: list[str] = []

    def call(
        self,
        args: list[str],
        *,
        stdin_bytes: bytes | None = None,
        check: bool = True,
    ) -> tuple[subprocess.CompletedProcess[bytes], float]:
        start = time.perf_counter()
        proc = subprocess.run(
            [*self.cli, *args],
            input=stdin_bytes,
            capture_output=True,
            env=self.env,
            check=False,
        )
        elapsed_ms = (time.perf_counter() - start) * 1000.0
        if check and proc.returncode != 0:
            stderr = proc.stderr.decode("utf-8", errors="replace").strip()
            stdout = proc.stdout.decode("utf-8", errors="replace").strip()
            raise RuntimeError(
                f"command failed ({proc.returncode}): {' '.join(args)}\n"
                f"stderr: {stderr}\nstdout: {stdout}"
            )
        return proc, elapsed_ms

    def json_call(self, args: list[str]) -> tuple[Any, float]:
        proc, elapsed_ms = self.call([*args, "--json"])
        return json.loads(proc.stdout.decode("utf-8")), elapsed_ms

    def track(self, sandbox_id: str) -> str:
        self.created.append(sandbox_id)
        return sandbox_id

    def untrack(self, sandbox_id: str) -> None:
        if sandbox_id in self.created:
            self.created.remove(sandbox_id)

    def cleanup(self) -> None:
        for sandbox_id in list(self.created):
            self.call(["delete", sandbox_id], check=False)
            self.untrack(sandbox_id)


def detect_cli(explicit: str | None) -> list[str]:
    if explicit:
        return shlex.split(explicit)
    home = Path(os.environ.get("KUMOBA_HOME", str(Path.home() / ".kumoba")))
    for candidate in (Path(".local/bin/kumoba"), home / "bin/kumoba"):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return [str(candidate)]
    found = shutil.which("kumoba")
    if found:
        return [found]
    raise SystemExit("kumoba CLI not found; pass --cli or add kumoba to PATH")


def pick_image(runner: Runner, requested: str | None) -> str:
    data, _ = runner.json_call(["images"])
    raw = data.get("images", [])
    names = [item["name"] if isinstance(item, dict) else str(item) for item in raw]
    if not names:
        raise SystemExit("daemon reports no images; build or install an image first")
    if requested:
        if requested not in names:
            raise SystemExit(f"requested image {requested!r} not in daemon images: {names}")
        return requested
    for preferred in ("default", "test"):
        if preferred in names:
            return preferred
    return names[0]


def format_markdown(report: dict[str, Any]) -> str:
    host = report["host"]
    lines = [
        f"## kumoba {report['version']} performance benchmarks",
        "",
        f"- **Host**: {format_host_line(host)}",
        f"- **Disk mode**: `{host.get('diskMode', 'unknown')}` | **Image**: `{report['image']}` | **Iterations**: {report['iterations']} | **Concurrency**: {report['concurrency']}",
        f"- **Recorded**: `{report['timestamp']}`",
        "",
        "| Benchmark | n | min (ms) | p50 (ms) | p95 (ms) | max (ms) | Notes |",
        "| --- | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    benchmarks = report["benchmarks"]
    order = [
        ("run_oneshot", "One-shot `kumoba run -- true`"),
        ("create", "Lifecycle: `create`"),
        ("start", "Lifecycle: `start`"),
        ("exec", "Lifecycle: `exec -- true`"),
        ("write_file", f"File I/O: `write-file` ({report['fileMib']} MiB)"),
        ("read_file", f"File I/O: `read-file` ({report['fileMib']} MiB)"),
        ("stop", "Lifecycle: `stop`"),
        ("delete", "Lifecycle: `delete`"),
        ("concurrent_run", f"Concurrent `run -- true` (x{report['concurrency']})"),
        ("pause", "Memory: `pause`"),
        ("resume", "Memory: `resume`"),
        ("hibernate", "Memory: `hibernate`"),
        ("restore", "Memory: `restore` (from hibernate)"),
        ("fork", "Memory: `fork`"),
        ("desktop_start", "Desktop: `desktop` (to first paint)"),
        ("screenshot", "Desktop: `screenshot`"),
    ]
    for key, label in order:
        entry = benchmarks.get(key)
        if not entry:
            continue
        if "skipped" in entry:
            lines.append(f"| {label} | — | — | — | — | — | skipped ({entry['skipped']}) |")
            continue
        notes = []
        if "throughputMibS" in entry:
            notes.append(f"{entry['throughputMibS']:.1f} MiB/s")
        if "perSandboxMs" in entry:
            notes.append(f"{entry['perSandboxMs']:.1f} ms/sandbox wall")
        lines.append(
            f"| {label} | {entry['n']} | {entry['minMs']:.1f} | {entry['p50Ms']:.1f} | "
            f"{entry['p95Ms']:.1f} | {entry['maxMs']:.1f} | {', '.join(notes)} |"
        )
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description="Run kumoba VM performance benchmarks")
    parser.add_argument("--cli", help="CLI command (default: auto-detect kumoba)")
    parser.add_argument("--image", help="Image name (default: default, else test)")
    parser.add_argument("--iterations", type=int, default=5, help="Iterations per benchmark")
    parser.add_argument("--concurrency", type=int, default=5, help="Parallel sandboxes for concurrency test")
    parser.add_argument("--file-mib", type=int, default=1, help="Payload size in MiB for file I/O")
    parser.add_argument("--no-desktop", action="store_true", help="Skip desktop and screenshot benchmarks")
    parser.add_argument("--out-json", type=Path, help="Write JSON report to this path")
    parser.add_argument("--out-md", type=Path, help="Write Markdown table to this path")
    args = parser.parse_args()

    cli = detect_cli(args.cli)
    env = dict(os.environ)
    runner = Runner(cli, env)

    try:
        info, _ = runner.json_call(["info"])
        image = pick_image(runner, args.image)

        # Warmup once so shared base image copy / caches are populated.
        runner.call(["run", "--image", image, "--", "true"])

        benchmarks: dict[str, Any] = {}

        # 1. One-shot `kumoba run -- true`
        oneshot_samples: list[float] = []
        for _ in range(args.iterations):
            _, ms = runner.call(["run", "--image", image, "--", "true"])
            oneshot_samples.append(ms)
        benchmarks["run_oneshot"] = summarize_ms(oneshot_samples)

        # 2. Persistent lifecycle + file I/O breakdown
        payload = os.urandom(args.file_mib * 1024 * 1024)
        create_ms: list[float] = []
        start_ms: list[float] = []
        exec_ms: list[float] = []
        write_ms: list[float] = []
        read_ms: list[float] = []
        stop_ms: list[float] = []
        delete_ms: list[float] = []

        with tempfile.TemporaryDirectory(prefix="kumoba-bench-") as tmp:
            out_path = Path(tmp) / "read.bin"
            for _ in range(args.iterations):
                proc, ms = runner.call(["create", "--image", image, "-q"])
                sandbox_id = runner.track(proc.stdout.decode("utf-8").strip())
                create_ms.append(ms)

                _, ms = runner.call(["start", sandbox_id, "-q"])
                start_ms.append(ms)

                _, ms = runner.call(["exec", sandbox_id, "--", "true"])
                exec_ms.append(ms)

                _, ms = runner.call(
                    ["write-file", sandbox_id, "--path", "/tmp/bench.bin"],
                    stdin_bytes=payload,
                )
                write_ms.append(ms)

                _, ms = runner.call(
                    ["read-file", sandbox_id, "--path", "/tmp/bench.bin", "-o", str(out_path)]
                )
                if out_path.read_bytes() != payload:
                    raise RuntimeError("read-file roundtrip payload mismatch")
                read_ms.append(ms)

                _, ms = runner.call(["stop", sandbox_id, "-q"])
                stop_ms.append(ms)

                _, ms = runner.call(["delete", sandbox_id, "-q"])
                runner.untrack(sandbox_id)
                delete_ms.append(ms)

        benchmarks["create"] = summarize_ms(create_ms)
        benchmarks["start"] = summarize_ms(start_ms)
        benchmarks["exec"] = summarize_ms(exec_ms)

        write_summary = summarize_ms(write_ms)
        if write_summary["p50Ms"] > 0:
            write_summary["throughputMibS"] = round(
                args.file_mib / (write_summary["p50Ms"] / 1000.0), 2
            )
        benchmarks["write_file"] = write_summary

        read_summary = summarize_ms(read_ms)
        if read_summary["p50Ms"] > 0:
            read_summary["throughputMibS"] = round(
                args.file_mib / (read_summary["p50Ms"] / 1000.0), 2
            )
        benchmarks["read_file"] = read_summary

        benchmarks["stop"] = summarize_ms(stop_ms)
        benchmarks["delete"] = summarize_ms(delete_ms)

        # 3. Concurrent `kumoba run -- true`
        max_running = info.get("limits", {}).get("maxRunning")
        concurrency = args.concurrency
        if isinstance(max_running, int) and max_running > 0:
            concurrency = min(concurrency, max_running)
        concurrent_start = time.perf_counter()
        with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as pool:
            futs = [
                pool.submit(runner.call, ["run", "--image", image, "--", "true"])
                for _ in range(concurrency)
            ]
            for fut in futs:
                fut.result()
        total_ms = (time.perf_counter() - concurrent_start) * 1000.0
        benchmarks["concurrent_run"] = {
            **summarize_ms([total_ms]),
            "concurrency": concurrency,
            "perSandboxMs": round(total_ms / concurrency, 2),
        }

        # 4. Pause / resume / hibernate / restore / fork (where host supports it)
        proc, _ = runner.call(["create", "--image", image, "--start", "-q"])
        mem_id = runner.track(proc.stdout.decode("utf-8").strip())
        pause_proc, first_pause_ms = runner.call(["pause", mem_id, "-q"], check=False)
        if pause_proc.returncode == 0:
            pause_samples = [first_pause_ms]
            _, ms = runner.call(["resume", mem_id, "-q"])
            resume_samples = [ms]
            hibernate_samples: list[float] = []
            restore_samples: list[float] = []
            fork_samples: list[float] = []

            mem_iters = max(1, min(3, args.iterations))
            for idx in range(mem_iters):
                if idx > 0:
                    _, ms = runner.call(["pause", mem_id, "-q"])
                    pause_samples.append(ms)
                    _, ms = runner.call(["resume", mem_id, "-q"])
                    resume_samples.append(ms)
                _, ms = runner.call(["hibernate", mem_id, "-q"])
                hibernate_samples.append(ms)
                _, ms = runner.call(["resume", mem_id, "-q"])
                restore_samples.append(ms)

            fork_proc, ms = runner.call(["fork", mem_id, "--count", "1", "--json"], check=False)
            if fork_proc.returncode == 0:
                fork_samples.append(ms)
                forked = json.loads(fork_proc.stdout.decode("utf-8"))
                for item in forked.get("sandboxes", []):
                    runner.track(item["id"])
                    runner.call(["delete", item["id"]], check=False)
                    runner.untrack(item["id"])
                benchmarks["fork"] = summarize_ms(fork_samples)
            else:
                benchmarks["fork"] = {"skipped": "unsupported on this host"}

            benchmarks["pause"] = summarize_ms(pause_samples)
            benchmarks["resume"] = summarize_ms(resume_samples)
            benchmarks["hibernate"] = summarize_ms(hibernate_samples)
            benchmarks["restore"] = summarize_ms(restore_samples)
        else:
            reason = "host does not support VM memory pause/snapshot"
            for key in ("pause", "resume", "hibernate", "restore", "fork"):
                benchmarks[key] = {"skipped": reason}
        runner.call(["delete", mem_id], check=False)
        runner.untrack(mem_id)

        # 5. Desktop startup + screenshot (when available)
        if not args.no_desktop:
            proc, _ = runner.call(["create", "--image", image, "--start", "-q"])
            desk_id = runner.track(proc.stdout.decode("utf-8").strip())
            desk_proc, desk_ms = runner.call(
                ["desktop", desk_id, "--user", "kumoba", "--json"], check=False
            )
            if desk_proc.returncode == 0:
                benchmarks["desktop_start"] = summarize_ms([desk_ms])
                shot_samples: list[float] = []
                with tempfile.TemporaryDirectory(prefix="kumoba-bench-shot-") as tmp:
                    shot_path = Path(tmp) / "screen.png"
                    for _ in range(min(3, args.iterations)):
                        shot_proc, ms = runner.call(
                            ["screenshot", desk_id, "-o", str(shot_path)], check=False
                        )
                        if shot_proc.returncode != 0:
                            shot_samples = []
                            break
                        shot_samples.append(ms)
                if shot_samples:
                    benchmarks["screenshot"] = summarize_ms(shot_samples)
                else:
                    benchmarks["screenshot"] = {"skipped": "screenshot unavailable"}
            else:
                benchmarks["desktop_start"] = {"skipped": f"image {image} has no desktop"}
                benchmarks["screenshot"] = {"skipped": f"image {image} has no desktop"}
            runner.call(["delete", desk_id], check=False)
            runner.untrack(desk_id)

        report = {
            "version": info.get("version", "unknown"),
            "timestamp": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "host": read_host_info(info),
            "image": image,
            "iterations": args.iterations,
            "concurrency": concurrency,
            "fileMib": args.file_mib,
            "benchmarks": benchmarks,
        }

        md = format_markdown(report)
        if args.out_json:
            args.out_json.parent.mkdir(parents=True, exist_ok=True)
            args.out_json.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        if args.out_md:
            args.out_md.parent.mkdir(parents=True, exist_ok=True)
            args.out_md.write_text(md, encoding="utf-8")
        print(md)
        return 0
    finally:
        runner.cleanup()


if __name__ == "__main__":
    raise SystemExit(main())
