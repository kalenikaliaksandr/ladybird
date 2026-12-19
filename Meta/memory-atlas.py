#!/usr/bin/env python3
#
# Copyright (c) 2026-present, the Ladybird developers.
#
# SPDX-License-Identifier: BSD-2-Clause
"""Records where the memory of a browser that shows one site goes, and prints it as a tree.

`run <url>` starts its own headless driver and browser, captures a few phases of the visit and keeps everything in a
run directory: the raw files of the operating system, the snapshots that the processes wrote to their stats logs, and
an SQLite database with one tree per phase. In a tree every byte that the system charges to the browser is in exactly
one leaf. The other commands read that database. Nothing in the output says what to change.

    Meta/memory-atlas.py run https://en.wikipedia.org/wiki/Web_browser
    Meta/memory-atlas.py summary <run>
    Meta/memory-atlas.py tree <run> --phase settled --process render --depth 3
    Meta/memory-atlas.py stacks <run> --process render --by site --top 25
    Meta/memory-atlas.py stacks <run-a> <run-b> --process render --by path
    Meta/memory-atlas.py gc <run>
    Meta/memory-atlas.py files <run> --process render
    Meta/memory-atlas.py reports <run> --process render
    Meta/memory-atlas.py diff <run-a> <run-b>
    Meta/memory-atlas.py explain render/mimalloc/unattributed
    Meta/memory-atlas.py explain reading
    Meta/memory-atlas.py sql <run> "select * from checks"
    Meta/memory-atlas.py rebuild <run>
"""

from __future__ import annotations

import argparse
import array
import bisect
import datetime
import json
import os
import re
import shutil
import signal
import socket
import sqlite3
import struct
import subprocess
import threading
import time
import urllib.error
import urllib.request

from dataclasses import dataclass
from dataclasses import field
from pathlib import Path
from typing import Any
from typing import Callable
from typing import Optional

LADYBIRD_SOURCE_DIR = Path(__file__).resolve().parent.parent
DEFAULT_RUNS_DIR = Path.home() / "src" / "memory-atlas-bench" / "runs"
MIB = 1024 * 1024
PAGE_SIZE = os.sysconf("SC_PAGE_SIZE")

PHASES = ["baseline", "loaded", "settled", "idle", "floor", "interacted", "after-leave"]
SUMMARY_LINE_LIMIT = 200
CONTROL_FILE_NAME = "control.ndjson"
SAMPLING_FILE_NAME = "allocation-sampling.json"

# The role of each executable in the paths of the tree.
ROLES = {
    "ladybird": "browser",
    "ladybird-render": "render",
    "ladybird-gpu": "compositor",
    "ladybird-net": "net",
    "ladybird-image": "image",
    "ladybird-audio": "audio",
    "ladybird-media": "media",
    "ladybird-video": "video",
    "ladybird-camera": "camera",
    "ladybird-webrtc": "webrtc",
    "ladybird-probe": "probe",
    "ladybird-hub": "browser",
    "ladybird-driver": "driver",
}
ROLE_ORDER = ["browser", "render", "render-zygote", "compositor", "net", "image", "media", "audio", "video"]

# What each bucket of the tree counts and what it does not. A bucket is the part of a path after the process. The
# classification rules below name their buckets; `explain` prints these texts.
EXPLANATIONS: dict[str, str] = {
    "": (
        "A process: the proportional set size (Pss) of every mapping in /proc/<pid>/smaps, except that each shared "
        "anonymous file (memfd) is charged once, in full, to one process (see shared), and that anonymous pages a "
        "renderer still shares with the zygote it was copied from are charged to the renderers, split evenly among "
        "them, rather than half to the zygote; plus the page tables of the process (kernel) and the GPU memory that "
        "its DRM file descriptors hold (gpu). Swap is not included. A role with several processes at once numbers them "
        "from the second on, in order of start (render, render.1); a renderer that replaced another keeps the name. "
        "The driver that runs the measurement is not part of the browser and is left out."
    ),
    "mimalloc": (
        "Memory of mimalloc, the allocator of AK and of Rust code: mappings inside the arenas that the process reports "
        "in its snapshot, and mappings named [anon:mimalloc] where the kernel names mappings. Huge allocations and "
        "metadata that mimalloc maps outside its arenas are in other-anonymous unless the kernel names them. With "
        "allocation samples, the children are the sampled live bytes of each area (sampled), the free space of the "
        "heaps of the main thread (allocator-free) and of the other threads (thread-heaps-free), lazy-free and "
        "unattributed; the in-process reporters, which count some of the same bytes, are in the reports command. "
        "Without samples, the children are the bytes that the reporters count, then allocator-free, "
        "thread-heaps-free, lazy-free and unattributed."
    ),
    "mimalloc/thread-heaps-free": (
        "Committed minus used bytes of the mimalloc pages of the heaps of threads other than the main thread, by "
        "thread family, as each thread last reported them: when it collected its heaps going idle, or when it "
        "exited ((exited); mimalloc can give the pages of a thread that exited to another thread, which then counts "
        "them too). A figure can be old: the reports command and the attribute oldest_report_age_s give the age. The "
        "reported free space can include pages that are lazy-free, so the leaves share out at most what is left after "
        "the sampled bytes, allocator-free and lazy-free; reported_bytes has the full figure. Threads that never "
        "collect their heaps do not report; the reports command lists them."
    ),
    "mimalloc/style": (
        "What the style memory report of each document counts, summed over the documents of the process: the style "
        "engine's stores by owner. The count is the number of styled elements."
    ),
    "mimalloc/layout": (
        "What the layout memory report of each document counts, summed over the documents of the process: the "
        "layout node arena and the layout stage by owner. The count is the number of live rows of the arena."
    ),
    "mimalloc/gc-cell-external": (
        "Memory that live GC cells report as theirs outside the GC heap (external_memory_size), such as the data of "
        "array buffers and strings. It can overlap what the style and layout reports count, and some of it can be "
        "shared memory rather than mimalloc memory; an overlap shows as a negative unattributed."
    ),
    "mimalloc/sampled": (
        "Live allocations that the allocation sampler saw, by area, as usable bytes estimated from the samples "
        "(count: estimated allocations). Each stack gets the area of the first frame above the allocator and "
        "container plumbing that an area rule matches (see stacks --by area and the explanation of each area). The "
        "reports command and the summary compare the reporters that count style, layout and gc-cell-external exactly "
        "with their sampled areas. What a snapshot allocates for itself is left out. Allocations made before sampling "
        "started, such as those a renderer inherits from the zygote, are not sampled. Estimates carry sampling error "
        "(see the standard errors that stacks prints)."
    ),
    "mimalloc/allocator-free": (
        "Committed minus used bytes of the mimalloc pages of the heaps of the main thread (all partitions), as "
        "mi_heap_visit_blocks() reports them at the snapshot. The other threads report their own heaps "
        "(thread-heaps-free)."
    ),
    "mimalloc/lazy-free": (
        "Pages that the allocator gave back with MADV_FREE: still resident and charged until the kernel needs memory."
    ),
    "mimalloc/unattributed": (
        "The rest of mimalloc memory: allocations older than the start of allocation sampling (for a renderer copied "
        "from the zygote, what the zygote allocated), allocations that no reporter counts where sampling is off, free "
        "space in the heaps of threads that did not report it, allocator metadata, and sampling error. Negative means "
        "the reporters and samples count more than is there."
    ),
    "allocation-sampler": (
        "The tables of the allocation sampler: mappings that the process reports in its snapshot, or that the kernel "
        "names allocation sampler. They exist only while sampling is on."
    ),
    "gc": "Memory of the garbage collector: the heap region that the process reports, and mappings named GC.",
    "gc/heap": (
        "The GC heap region: one 32 GiB reservation whose committed chunks hold the cell blocks. Children are the live "
        "bytes of each cell allocator from the census (count: live cells), cell-slots-free (unused slots of owned "
        "blocks), lazy-free (blocks given back with MADV_FREE) and unattributed (committed chunks whose blocks no "
        "allocator owns, such as blocks kept for reuse)."
    ),
    "gc/heap/cell-slots-free": (
        "Unused cell slots in blocks that allocators own (block bytes minus live bytes), but at most what the system "
        "charges beyond the live cells and lazy-free, since slots that were never used need not be resident. The "
        "attribute reported_bytes has the full figure."
    ),
    "glibc-malloc": (
        "Memory of the system allocator, which third-party libraries and the GPU driver use: [heap] and the "
        "64 MiB-aligned heaps of its other arenas (found by their shape, or by glibc's names). Children come from "
        "mallinfo2(): in-use (uordblks), mmapped-chunks (hblkhd) when the kernel names those mappings (otherwise "
        "mmapped chunks are in other-anonymous), and allocator-free: fordblks, but at most what the system charges "
        "beyond in-use and lazy-free, since free chunks need not be resident."
    ),
    "jit": (
        "Executable anonymous memory (the code of the JavaScript and Wasm compilers, or of a GPU driver's shader "
        "compiler) and mappings with a JIT name."
    ),
    "stacks": (
        "Thread stacks: [stack] for the main thread, and each mapping that holds the stack pointer of a thread, by "
        "thread name without the number of the thread in its pool (count: threads). Stacks next to each other without "
        "a guard between them are one mapping, which is named after all the threads in it. Stacks of threads that ran "
        "at the moment of reading, and stacks that glibc keeps for reuse, are in other-anonymous. Also mappings named "
        "as stacks, such as the JavaScript interpreter's."
    ),
    "shared": (
        "Anonymous files (memfd), by the purpose their creator gave them (/memfd:lb:<purpose>:<pid>). Each file is "
        "charged once across the browser, by its allocated blocks, to the process that created it if it still maps or "
        "holds it, or else to the process that maps most of it. The other processes list it as also mapped. Files "
        "held only by a descriptor count too. Unnamed files come from libraries."
    ),
    "file": (
        "File-backed mappings by Pss: binary (the executable), libraries (shared objects), fonts, other. Page cache "
        "that no process maps is not charged to the browser. Each kind splits into clean (pages that match the file, "
        "which the kernel can drop and read again; Pss minus Pss_Dirty) and dirty (pages written since they were "
        "mapped, such as relocated data and copy-on-write copies, which stay until the mapping goes; Pss_Dirty)."
    ),
    "gpu": (
        "GPU memory that the DRM file descriptors of the process hold (drm-resident-* in fdinfo, each client counted "
        "once), and the Pss of mappings of /dev/dri (gpu/mapped). On an integrated GPU, vram is a carve-out of system "
        "memory. Children of gpu/drm in the compositor: the GPU surfaces that it holds, by purpose (backing stores, "
        "tiles, spare tiles, the scratch surfaces of rastering tiles, the surfaces of nested contexts, drag images, and "
        "the rasters of vector images and of repeated tiles), at four bytes per pixel or eight for an extended range; "
        "skia-other, what Skia's dump of every resource it holds or wraps counts beyond those surfaces (canvases, "
        "WebGL buffers, video frames, images, glyph atlases, multisampled attachments; reports --process compositor "
        "lists it by kind); and unattributed, the rest that the driver counts, such as the memory of the GL contexts "
        "of WebGL. Older runs have skia-resource-cache, the budgeted part of Skia's cache, in place of these."
    ),
    "kernel": "page-tables: VmPTE from /proc/<pid>/status. special-mappings: [vdso], [vvar] and the like.",
    "other-anonymous": (
        "Private anonymous memory that nothing names or claims: mmapped chunks of the system allocator, memory that "
        "libraries map themselves, mimalloc memory outside its arenas, engine mappings without a range in the "
        "snapshot where the kernel does not name mappings, and stacks of threads that were running."
    ),
}


@dataclass
class Vma:
    start: int
    end: int
    perms: str
    offset: int
    inode: int
    name: str
    fields: dict[str, int] = field(default_factory=dict)

    @property
    def size(self) -> int:
        return self.end - self.start


def mib(value: float) -> str:
    return f"{value / MIB:.1f}"


def now_ns() -> int:
    return time.monotonic_ns()


def utc_stamp() -> str:
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")


# ---------------------------------------------------------------------------------------------------------------------
# Reading the operating system's view of a process


SMAPS_HEADER = re.compile(r"^([0-9a-f]+)-([0-9a-f]+) (\S{4}) ([0-9a-f]+) (\S+) (\d+)\s*(.*)$")


def parse_smaps(text: str) -> list[Vma]:
    vmas: list[Vma] = []
    current: Optional[Vma] = None
    for line in text.splitlines():
        header = SMAPS_HEADER.match(line)
        if header:
            current = Vma(
                start=int(header.group(1), 16),
                end=int(header.group(2), 16),
                perms=header.group(3),
                offset=int(header.group(4), 16),
                inode=int(header.group(6)),
                name=header.group(7),
            )
            vmas.append(current)
            continue
        if current is None or not line.endswith(" kB"):
            continue
        key, _, value = line.partition(":")
        current.fields[key] = int(value.split()[0]) * 1024
    return vmas


def parse_kb_fields(text: str) -> dict[str, int]:
    values: dict[str, int] = {}
    for line in text.splitlines():
        key, _, value = line.partition(":")
        parts = value.split()
        if len(parts) == 2 and parts[1] == "kB":
            values[key] = int(parts[0]) * 1024
        elif len(parts) == 1 and parts[0].isdigit():
            values[key] = int(parts[0])
    return values


def read_text(path: str) -> Optional[str]:
    try:
        with open(path, "r", errors="replace") as file:
            return file.read()
    except OSError:
        return None


def process_is_alive(pid: int) -> bool:
    stat = read_text(f"/proc/{pid}/stat")
    if stat is None:
        return False
    return stat.rpartition(")")[2].split()[0] != "Z"


def process_start_time(pid: int) -> Optional[int]:
    stat = read_text(f"/proc/{pid}/stat")
    if stat is None:
        return None
    return int(stat.rpartition(")")[2].split()[19])


def descendants_of(root_pid: int) -> list[int]:
    children: dict[int, list[int]] = {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        stat = read_text(f"/proc/{entry}/stat")
        if stat is None:
            continue
        fields = stat.rpartition(")")[2].split()
        if fields[0] == "Z":
            continue
        children.setdefault(int(fields[1]), []).append(int(entry))
    result: list[int] = []
    queue = [root_pid]
    while queue:
        pid = queue.pop()
        for child in children.get(pid, []):
            result.append(child)
            queue.append(child)
    return sorted(result)


def executable_name(pid: int) -> str:
    try:
        return os.path.basename(os.readlink(f"/proc/{pid}/exe")).removesuffix(" (deleted)")
    except OSError:
        return "?"


def read_threads(pid: int) -> list[dict[str, Any]]:
    threads = []
    try:
        tids = os.listdir(f"/proc/{pid}/task")
    except OSError:
        return threads
    for tid in tids:
        comm = (read_text(f"/proc/{pid}/task/{tid}/comm") or "").strip()
        stack_pointer = None
        # A thread that waits in a system call reports its stack pointer as the second last field.
        for _ in range(3):
            syscall = (read_text(f"/proc/{pid}/task/{tid}/syscall") or "").split()
            if len(syscall) >= 3 and syscall[0] != "running":
                stack_pointer = int(syscall[-2], 16)
                break
        threads.append({"tid": int(tid), "name": comm, "stack_pointer": stack_pointer})
    return threads


def read_descriptors(pid: int) -> list[dict[str, Any]]:
    descriptors = []
    try:
        fds = os.listdir(f"/proc/{pid}/fd")
    except OSError:
        return descriptors
    for fd in fds:
        path = f"/proc/{pid}/fd/{fd}"
        try:
            target = os.readlink(path)
        except OSError:
            continue
        entry: dict[str, Any] = {"fd": int(fd), "target": target}
        if target.startswith("/memfd:"):
            try:
                status = os.stat(path)
                entry.update(inode=status.st_ino, size=status.st_size, blocks_bytes=status.st_blocks * 512)
            except OSError:
                pass
        elif target.startswith("/dev/dri/"):
            info = read_text(f"/proc/{pid}/fdinfo/{fd}") or ""
            drm = {}
            for line in info.splitlines():
                key, _, value = line.partition(":")
                if key.startswith("drm-"):
                    drm[key] = value.strip()
            entry["drm"] = drm
        else:
            continue
        descriptors.append(entry)
    return descriptors


def drm_bytes(value: str) -> int:
    parts = value.split()
    if not parts or not parts[0].isdigit():
        return 0
    scale = {"KiB": 1024, "MiB": MIB, "GiB": 1024 * MIB}.get(parts[1] if len(parts) > 1 else "", 1)
    return int(parts[0]) * scale


def present_pages(pid: int, start: int, end: int) -> Optional[int]:
    """How many pages of a range are in memory, from /proc/<pid>/pagemap."""
    try:
        with open(f"/proc/{pid}/pagemap", "rb") as file:
            count = 0
            page = start // PAGE_SIZE
            last = end // PAGE_SIZE
            while page < last:
                batch = min(last - page, 1 << 18)
                file.seek(page * 8)
                entries = array.array("Q")
                entries.frombytes(file.read(batch * 8))
                count += sum(1 for entry in entries if entry >> 63)
                page += batch
            return count
    except OSError:
        return None


# ---------------------------------------------------------------------------------------------------------------------
# The stats logs that the processes write, and the requests that the tool writes for them


class StatsLogs:
    def __init__(self, directory: Path):
        self.directory = directory
        self.offsets: dict[str, int] = {}
        self.partial: dict[str, bytes] = {}
        self.process_of_pid: dict[int, str] = {}
        self.first_time_of_pid: dict[int, int] = {}
        self.events: list[dict[str, Any]] = []
        self.snapshots: dict[tuple[int, int], dict[str, Any]] = {}
        self.rendering_pending: dict[tuple[int, int], bool] = {}
        self.last_changed_frame_ns = 0
        self.next_request_id = 1

    def poll(self) -> None:
        try:
            names = sorted(os.listdir(self.directory))
        except OSError:
            return
        for name in names:
            if not name.endswith(".jsonl"):
                continue
            path = self.directory / name
            offset = self.offsets.get(name, 0)
            try:
                with open(path, "rb") as file:
                    file.seek(offset)
                    data = file.read()
            except OSError:
                continue
            if not data:
                continue
            self.offsets[name] = offset + len(data)
            data = self.partial.pop(name, b"") + data
            lines = data.split(b"\n")
            if lines[-1]:
                self.partial[name] = lines[-1]
            for line in lines[:-1]:
                try:
                    record = json.loads(line)
                except ValueError:
                    continue
                self.take(record)

    def take(self, record: dict[str, Any]) -> None:
        pid = record.get("pid")
        if not isinstance(pid, int):
            return
        self.process_of_pid.setdefault(pid, record.get("process", "?"))
        self.first_time_of_pid.setdefault(pid, record.get("time_ns", 0))
        kind = record.get("type")
        if kind == "snapshot":
            self.snapshots[(pid, record.get("request", 0))] = record
        elif kind == "event":
            self.events.append(record)
            data = record.get("data", {})
            if record.get("name") == "rendering_pending":
                self.rendering_pending[(pid, data.get("page_id", 0))] = bool(data.get("pending"))
            elif record.get("name") == "frame" and data.get("changed"):
                self.last_changed_frame_ns = max(self.last_changed_frame_ns, record.get("time_ns", 0))

    def logging_pids(self) -> list[int]:
        pids = []
        for name in os.listdir(self.directory):
            parts = name.split(".")
            if len(parts) == 3 and parts[2] == "jsonl" and parts[1].isdigit():
                pids.append(int(parts[1]))
        return sorted(pids)

    def request_snapshot(self, label: str, floor: bool) -> int:
        request_id = self.next_request_id
        self.next_request_id += 1
        line = json.dumps({"request": request_id, "label": label, "floor": floor}) + "\n"
        descriptor = os.open(self.directory / CONTROL_FILE_NAME, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
        try:
            os.write(descriptor, line.encode())
        finally:
            os.close(descriptor)
        return request_id

    def loads_since(self, since_ns: int) -> list[dict[str, Any]]:
        return [event for event in self.events if event.get("name") == "load" and event.get("time_ns", 0) >= since_ns]


# ---------------------------------------------------------------------------------------------------------------------
# Talking to the driver


class Driver:
    def __init__(self, port: int):
        self.base = f"http://127.0.0.1:{port}"
        self.session = ""

    def call(self, method: str, path: str, body: Optional[dict[str, Any]] = None, timeout: float = 300) -> Any:
        data = json.dumps(body).encode() if body is not None else None
        request = urllib.request.Request(
            self.base + path, data=data, method=method, headers={"Content-Type": "application/json"}
        )
        try:
            with urllib.request.urlopen(request, timeout=timeout) as response:
                return json.load(response).get("value")
        except urllib.error.HTTPError as error:
            raise RuntimeError(f"{method} {path}: {error.read().decode(errors='replace')[:300]}") from None

    def start_session(self) -> None:
        capabilities = {"capabilities": {"alwaysMatch": {"pageLoadStrategy": "normal"}}}
        self.session = self.call("POST", "/session", capabilities)["sessionId"]
        self.call("POST", f"/session/{self.session}/timeouts", {"script": 120000, "pageLoad": 120000})

    def session_call(self, method: str, path: str, body: Optional[dict[str, Any]] = None, timeout: float = 300) -> Any:
        return self.call(method, f"/session/{self.session}{path}", body, timeout)

    def navigate(self, url: str, timeout: float) -> Optional[str]:
        try:
            self.session_call("POST", "/url", {"url": url}, timeout=timeout)
        except (RuntimeError, OSError) as error:
            return str(error)
        return None

    def script(self, source: str, timeout: float = 120) -> Any:
        return self.session_call("POST", "/execute/sync", {"script": source, "args": []}, timeout=timeout)


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


# ---------------------------------------------------------------------------------------------------------------------
# The run


class Footprints(threading.Thread):
    """Reads smaps_rollup of every browser process about five times a second, for the timeline and the peaks."""

    def __init__(self, root_pid: int):
        super().__init__(daemon=True)
        self.root_pid = root_pid
        self.rows: list[tuple[int, int, str, int, int, int, int, int]] = []
        self.stopping = threading.Event()

    def run(self) -> None:
        poll = 0
        while not self.stopping.is_set():
            poll += 1
            started = time.monotonic()
            for pid in descendants_of(self.root_pid):
                rollup = read_text(f"/proc/{pid}/smaps_rollup")
                if rollup is None:
                    continue
                values = parse_kb_fields(rollup)
                self.rows.append(
                    (
                        now_ns(),
                        pid,
                        executable_name(pid),
                        values.get("Pss", 0),
                        values.get("Rss", 0),
                        values.get("Pss_Anon", 0),
                        values.get("LazyFree", 0),
                        poll,
                    )
                )
            self.stopping.wait(max(0.0, 0.2 - (time.monotonic() - started)))


class Run:
    def __init__(self, arguments: argparse.Namespace):
        self.arguments = arguments
        self.build_dir = Path(arguments.build_dir).resolve()
        self.directory = (
            Path(arguments.run_dir).expanduser().resolve() if arguments.run_dir else DEFAULT_RUNS_DIR / utc_stamp()
        )
        self.stats_dir = self.directory / "stats"
        self.profile_dir = self.directory / "profile"
        self.raw_dir = self.directory / "raw"
        self.logs = StatsLogs(self.stats_dir)
        self.facts: dict[str, Any] = {}
        self.phase_records: list[dict[str, Any]] = []
        self.driver_process: Optional[subprocess.Popen[bytes]] = None
        self.started_pids: dict[int, Optional[int]] = {}
        self.footprints: Optional[Footprints] = None

    def log(self, message: str) -> None:
        print(f"[{time.strftime('%H:%M:%S')}] {message}", flush=True)

    def execute(self) -> Path:
        self.directory.mkdir(parents=True, exist_ok=False)
        self.stats_dir.mkdir()
        self.raw_dir.mkdir()
        self.profile_dir.mkdir()
        self.record_facts()
        # NB: Each process reads the file when it starts logging, so it must exist before the driver starts.
        if self.arguments.sample_interval > 0:
            settings = {
                "mean_interval_bytes": self.arguments.sample_interval,
                "maximum_depth": self.arguments.sample_depth,
            }
            (self.stats_dir / SAMPLING_FILE_NAME).write_text(json.dumps(settings) + "\n")
        try:
            self.start_driver()
            self.visit()
        finally:
            self.stop()
        build_database(self.directory)
        write_summary(self.directory)
        return self.directory

    def record_facts(self) -> None:
        commit = subprocess.run(
            ["git", "-C", str(LADYBIRD_SOURCE_DIR), "rev-parse", "--short=11", "HEAD"], capture_output=True, text=True
        ).stdout.strip()
        dirty = subprocess.run(
            ["git", "-C", str(LADYBIRD_SOURCE_DIR), "status", "--porcelain", "--untracked-files=no"],
            capture_output=True,
            text=True,
        ).stdout.strip()
        branch = subprocess.run(
            ["git", "-C", str(LADYBIRD_SOURCE_DIR), "branch", "--show-current"], capture_output=True, text=True
        ).stdout.strip()
        binary = self.build_dir / "libexec" / "ladybird-render"
        self.facts.update(
            url=self.arguments.url,
            commit=commit + (" (with uncommitted changes)" if dirty else ""),
            branch=branch,
            build_dir=str(self.build_dir),
            binary_time=datetime.datetime.fromtimestamp(binary.stat().st_mtime, datetime.timezone.utc).strftime(
                "%Y-%m-%d %H:%M UTC"
            )
            if binary.exists()
            else "missing",
            viewport=self.arguments.viewport,
            settle_seconds=self.arguments.settle,
            idle_seconds=self.arguments.idle,
            sample_interval=self.arguments.sample_interval,
            sample_depth=self.arguments.sample_depth,
            started_utc=datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d %H:%M:%S UTC"),
            timeouts=[],
        )

    def start_driver(self) -> None:
        port = free_port()
        environment = dict(os.environ)
        # glibc names its thread stacks and malloc arenas, where the kernel can name anonymous mappings.
        environment["GLIBC_TUNABLES"] = "glibc.mem.decorate_maps=1"
        command = [
            str(self.build_dir / "bin" / "ladybird-driver"),
            "--headless",
            "--listen-address",
            "127.0.0.1",
            "--port",
            str(port),
            f"--profile-path={self.profile_dir}",
            f"--stats-log-dir={self.stats_dir}",
        ]
        log_file = open(self.directory / "browser.log", "wb")
        self.driver_process = subprocess.Popen(
            command, stdout=log_file, stderr=subprocess.STDOUT, env=environment, start_new_session=True
        )
        self.started_pids[self.driver_process.pid] = process_start_time(self.driver_process.pid)
        self.facts["driver_pid"] = self.driver_process.pid
        deadline = time.monotonic() + 30
        while True:
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=1):
                    break
            except OSError:
                if time.monotonic() > deadline or self.driver_process.poll() is not None:
                    raise RuntimeError("The driver did not start; see browser.log") from None
                time.sleep(0.1)
        self.driver = Driver(port)
        self.driver.start_session()
        width, height = (int(value) for value in self.arguments.viewport.split("x"))
        try:
            self.driver.session_call("POST", "/window/rect", {"width": width, "height": height})
        except RuntimeError as error:
            self.facts["timeouts"].append(f"window size: {error}")
        self.footprints = Footprints(self.driver_process.pid)
        self.footprints.start()

    def remember_processes(self) -> None:
        assert self.driver_process is not None
        for pid in descendants_of(self.driver_process.pid):
            self.started_pids.setdefault(pid, process_start_time(pid))

    def footprint_is_steady(self, since_ns: int) -> bool:
        """Whether the summed Pss of the browser's processes changed by less than 1 % over the last 2 s."""
        if self.footprints is None:
            return False
        window_start = now_ns() - 2_000_000_000
        if window_start < since_ns:
            return False
        totals: dict[int, list[int]] = {}
        for time_ns, _, _, pss, _, _, _, poll in list(self.footprints.rows):
            if time_ns >= window_start:
                entry = totals.setdefault(poll, [time_ns, 0])
                entry[0] = min(entry[0], time_ns)
                entry[1] += pss
        # NB: The polls must cover the window, about five a second, and the last poll may still be in progress.
        polls = sorted(totals.values())[:-1]
        if len(polls) < 8 or polls[0][0] > window_start + 400_000_000:
            return False
        values = [total for _, total in polls]
        return max(values) - min(values) < 0.01 * max(values)

    def wait_until_quiet(self, phase: str, since_ns: int, need_load: bool, timeout: float) -> None:
        """Waits for the load event if asked and no pending rendering, and then for no changed frame for a second or a
        footprint that stays within 1 % for 2 s, since a small steady animation never stops changing frames. Records
        in the facts which rule ended the wait, or what kept the page from going quiet."""
        deadline = time.monotonic() + timeout
        loaded = pending = False
        quiet = self.facts.setdefault("quiet", {})
        while time.monotonic() < deadline:
            self.logs.poll()
            loaded = not need_load or any(
                event.get("data", {}).get("url", "") != "about:blank" for event in self.logs.loads_since(since_ns)
            )
            pending = any(
                is_pending and process_is_alive(pid) for (pid, _), is_pending in self.logs.rendering_pending.items()
            )
            quiet_for = (now_ns() - max(self.logs.last_changed_frame_ns, since_ns)) / 1e9
            if loaded and not pending and quiet_for >= 1.0:
                quiet[phase] = "no changed frame for 1 s"
                return
            if loaded and not pending and self.footprint_is_steady(since_ns):
                quiet[phase] = "footprint within 1 % for 2 s"
                return
            time.sleep(0.1)
        quiet[phase] = f"timeout after {timeout:.0f} s"
        reasons = []
        if not loaded:
            reasons.append("no load event")
        if pending:
            reasons.append("rendering pending")
        damage: dict[tuple[int, int, int, int], int] = {}
        for event in self.logs.events:
            data = event.get("data", {})
            if event.get("name") == "frame" and data.get("changed") and event.get("time_ns", 0) >= since_ns:
                rectangle = (data["damage_x"], data["damage_y"], data["damage_width"], data["damage_height"])
                damage[rectangle] = damage.get(rectangle, 0) + 1
        if damage:
            rectangle, count = max(damage.items(), key=lambda item: item[1])
            reasons.append(
                f"{sum(damage.values())} changed frames, {count} of them with damage {rectangle[2]}x{rectangle[3]} "
                f"at {rectangle[0]},{rectangle[1]}"
            )
        self.facts["timeouts"].append(f"{phase}: not quiet within {timeout:.0f} s ({'; '.join(reasons)})")

    def visit(self) -> None:
        arguments = self.arguments
        self.wait_until_quiet("baseline", now_ns(), need_load=False, timeout=arguments.quiet_timeout)
        self.capture("baseline", floor=False)

        started = now_ns()
        error = self.driver.navigate(arguments.url, timeout=arguments.load_timeout)
        if error:
            self.facts["timeouts"].append(f"navigation: {error}")
        self.wait_until_quiet("loaded", started, need_load=True, timeout=arguments.quiet_timeout)
        self.record_viewport()
        self.capture("loaded", floor=False)

        loaded = time.monotonic()
        self.log(f"Settling for {arguments.settle} s")
        time.sleep(arguments.settle)
        self.capture("settled", floor=False)
        if arguments.idle > 0:
            # NB: Nothing is forced here, so this phase shows what the engine's own timers and idle collections give back.
            remaining = loaded + arguments.idle - time.monotonic()
            self.log(f"Idling for {max(0.0, remaining):.0f} s more")
            time.sleep(max(0.0, remaining))
            self.capture("idle", floor=False)
        self.capture("floor", floor=True)

        if not arguments.no_interaction:
            started = now_ns()
            try:
                self.scroll_through_the_page()
            except (RuntimeError, OSError) as scroll_error:
                self.facts["timeouts"].append(f"interaction: {scroll_error}")
            self.wait_until_quiet("interacted", started, need_load=False, timeout=arguments.quiet_timeout)
            self.capture("interacted", floor=False)

        started = now_ns()
        error = self.driver.navigate("about:blank", timeout=60)
        if error:
            self.facts["timeouts"].append(f"leaving: {error}")
        self.wait_until_quiet("after-leave", started, need_load=False, timeout=arguments.quiet_timeout)
        self.capture("after-leave", floor=True)

    def record_viewport(self) -> None:
        try:
            size = self.driver.script("return [window.innerWidth, window.innerHeight, document.URL];")
            self.facts["inner_size"] = f"{size[0]}x{size[1]}"
            self.facts["final_url"] = size[2]
        except (RuntimeError, OSError) as error:
            self.facts["inner_size"] = f"unknown ({error})"

    def scroll_through_the_page(self) -> None:
        height = self.driver.script("return Math.max(document.documentElement.scrollHeight, innerHeight);")
        step = self.driver.script("return Math.max(1, Math.floor(innerHeight * 0.8));")
        positions = list(range(0, int(height), int(step)))[:200]
        for position in positions + positions[::-1] + [0]:
            self.driver.script(f"window.scrollTo(0, {position});")
            time.sleep(0.1)

    def capture(self, phase: str, floor: bool) -> None:
        assert self.driver_process is not None
        self.remember_processes()
        self.logs.poll()
        targets = [pid for pid in self.logs.logging_pids() if process_is_alive(pid)]
        requested = now_ns()
        request_id = self.logs.request_snapshot(phase, floor)
        self.log(f"Capturing {phase} (request {request_id}, {len(targets)} processes)")
        deadline = time.monotonic() + self.arguments.snapshot_timeout
        missing = list(targets)
        while missing and time.monotonic() < deadline:
            self.logs.poll()
            missing = [pid for pid in missing if (pid, request_id) not in self.logs.snapshots and process_is_alive(pid)]
            if missing:
                time.sleep(0.05)
        answered = now_ns()
        if missing:
            self.facts["timeouts"].append(f"{phase}: no snapshot from pids {missing}")

        phase_dir = self.raw_dir / phase
        phase_dir.mkdir()
        processes = []
        for pid in [self.driver_process.pid] + descendants_of(self.driver_process.pid):
            entry = self.read_process(pid, phase_dir)
            if entry is not None:
                processes.append(entry)
        read = now_ns()
        snapshots = {
            str(pid): record for (pid, request), record in self.logs.snapshots.items() if request == request_id
        }
        record = {
            "phase": phase,
            "floor": floor,
            "request": request_id,
            "requested_ns": requested,
            "answered_ns": answered,
            "read_ns": read,
            "targets": targets,
            "missing": missing,
            "processes": processes,
        }
        with open(phase_dir / "capture.json", "w") as file:
            json.dump(record, file)
        with open(phase_dir / "snapshots.json", "w") as file:
            json.dump(snapshots, file)
        self.phase_records.append(record)

    def read_process(self, pid: int, phase_dir: Path) -> Optional[dict[str, Any]]:
        rollup = read_text(f"/proc/{pid}/smaps_rollup")
        smaps = read_text(f"/proc/{pid}/smaps")
        status = read_text(f"/proc/{pid}/status")
        if smaps is None or status is None:
            return None
        directory = phase_dir / f"{pid}"
        directory.mkdir()
        (directory / "smaps").write_text(smaps)
        (directory / "status").write_text(status)
        (directory / "smaps_rollup").write_text(rollup or "")
        entry = {
            "pid": pid,
            "exe": executable_name(pid),
            "cmdline": (read_text(f"/proc/{pid}/cmdline") or "").replace("\0", " ").strip(),
            "start_time": process_start_time(pid),
            "threads": read_threads(pid),
            "descriptors": read_descriptors(pid),
        }
        with open(directory / "process.json", "w") as file:
            json.dump(entry, file)
        return entry

    def stop(self) -> None:
        if self.footprints is not None:
            self.footprints.stopping.set()
            self.footprints.join(timeout=5)
            with open(self.directory / "footprints.json", "w") as file:
                json.dump(self.footprints.rows, file)
        if self.driver_process is not None:
            self.remember_processes()
            try:
                if getattr(self, "driver", None) is not None and self.driver.session:
                    self.driver.call("DELETE", f"/session/{self.driver.session}", timeout=20)
            except (RuntimeError, OSError):
                pass
            if self.driver_process.poll() is None:
                self.driver_process.terminate()
                try:
                    self.driver_process.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    self.driver_process.kill()
                    self.driver_process.wait(timeout=5)
            # Only the processes this run started, by pid and start time, so a reused pid is left alone.
            for pid, start_time in self.started_pids.items():
                if start_time is not None and process_start_time(pid) == start_time and process_is_alive(pid):
                    try:
                        os.kill(pid, signal.SIGKILL)
                    except OSError:
                        pass
        self.facts["finished_utc"] = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d %H:%M:%S UTC")
        self.facts["phases"] = [
            {"phase": record["phase"], "requested_ns": record["requested_ns"], "answered_ns": record["answered_ns"]}
            for record in self.phase_records
        ]
        with open(self.directory / "facts.json", "w") as file:
            json.dump(self.facts, file, indent=1)
        shutil.rmtree(self.profile_dir, ignore_errors=True)


# ---------------------------------------------------------------------------------------------------------------------
# Building the trees


@dataclass
class Bucket:
    """What the system charges one process for one bucket, summed over the pieces of mappings in it."""

    pss: float = 0
    rss: float = 0
    private: float = 0
    lazy_free: float = 0
    swap: float = 0
    dirty: float = 0
    count: int = 0
    attributes: dict[str, Any] = field(default_factory=dict)


@dataclass
class Child:
    name: str
    bytes: float
    count: Optional[int] = None
    unit: str = ""
    # Free space that the allocator counts whether or not its pages are resident, so it gets at most what is left.
    capped: bool = False
    # How old the figure was at the snapshot, in seconds, where it comes from an earlier report.
    age: Optional[float] = None


@dataclass
class ProcessView:
    key: str
    pid: int
    role: str
    exe: str
    vmas: list[Vma]
    status: dict[str, int]
    rollup: dict[str, int]
    threads: list[dict[str, Any]]
    descriptors: list[dict[str, Any]]
    snapshot: Optional[dict[str, Any]]
    buckets: dict[str, Bucket] = field(default_factory=dict)
    vma_rows: list[tuple[Any, ...]] = field(default_factory=list)
    split_vmas: int = 0


def bucket_of_anon_name(name: str, threads_by_tid: dict[int, str]) -> str:
    """The bucket of a mapping that the kernel shows as [anon:<name>]."""
    if name == "mimalloc":
        return "mimalloc"
    if name == "allocation sampler":
        return "allocation-sampler"
    if name.startswith("glibc: malloc arena") or name == "glibc: malloc":
        return "glibc-malloc"
    if name.startswith("glibc: pthread stack"):
        tid = name.rpartition(":")[2].strip()
        thread_name = threads_by_tid.get(int(tid), "exited thread") if tid.isdigit() else "pthread"
        return f"stacks/{thread_family(thread_name)}"
    if name.startswith("glibc:"):
        return "glibc-malloc"
    if name.startswith("GC "):
        return "gc/" + name[3:].replace(" ", "-")
    if name.startswith(("JIT", "Wasm JIT", "LibJS decoded")):
        return "jit/" + name
    if "stack" in name:
        return "stacks/" + name
    return "other-anonymous/" + name


def file_bucket(vma: Vma, exe: str) -> str:
    path = vma.name.removesuffix(" (deleted)")
    base = os.path.basename(path)
    if base == exe:
        return "file/binary"
    if ".so" in base:
        return "file/libraries"
    lowered = path.lower()
    if "/fonts/" in lowered or lowered.endswith((".ttf", ".otf", ".ttc", ".woff", ".woff2", ".pfb")):
        return "file/fonts"
    return "file/other"


def reported_ranges(snapshot: Optional[dict[str, Any]]) -> list[tuple[int, int, str]]:
    if snapshot is None:
        return []
    data = snapshot.get("data", {})
    ranges = []
    for mapping in data.get("mappings", []):
        ranges.append((int(mapping["start"]), int(mapping["end"]), f"{mapping['kind']}/{mapping['owner']}"))
    for arena in data.get("mimalloc", {}).get("arenas", []):
        ranges.append((int(arena[0]), int(arena[0]) + int(arena[1]), "mimalloc"))
    for start, size in data.get("allocations", {}).get("own_mappings", []):
        ranges.append((int(start), int(start) + int(size), "allocation-sampler"))
    return sorted(ranges)


def glibc_heap_ranges(vmas: list[Vma]) -> list[tuple[int, int, str]]:
    """The heaps of the glibc malloc arenas other than the main one, by their shape: 64 MiB aligned, read-write from the
    start, the rest of the 64 MiB inaccessible. The read-write part can share a mapping with memory just below it."""
    heap_max = 64 * MIB
    ranges = []
    for index, vma in enumerate(vmas):
        if vma.perms != "rw-p" or vma.name:
            continue
        aligned = -(-vma.start // heap_max) * heap_max
        if aligned >= vma.end:
            continue
        following = vmas[index + 1] if index + 1 < len(vmas) else None
        used = vma.end - aligned
        if used == heap_max:
            ranges.append((aligned, vma.end, "glibc-malloc"))
        elif (
            following is not None
            and following.start == vma.end
            and following.perms == "---p"
            and not following.name
            and used + following.size == heap_max
        ):
            ranges.append((aligned, following.end, "glibc-malloc"))
    return ranges


def thread_family(name: str) -> str:
    """The name of a thread without the number that tells it from the other threads of its pool."""
    return re.sub(r"[\s/_-]*\d+$", "", name) or name


def unclaimed_bucket(vma: Vma, start: int, end: int, stack_pointers: list[tuple[int, str]]) -> tuple[str, int]:
    """The bucket of a piece of unnamed anonymous memory that no reported range claims, with the number of threads
    whose stack it holds."""
    families = sorted({thread_family(name) for pointer, name in stack_pointers if start <= pointer < end})
    if families:
        # NB: Stacks next to each other can be one mapping, so a piece can hold the stacks of several threads.
        threads = sum(1 for pointer, _ in stack_pointers if start <= pointer < end)
        return "stacks/" + "+".join(families), threads
    if "x" in vma.perms:
        return "jit/code", 0
    return "other-anonymous", 0


def classify_process(view: ProcessView, borrowed_ranges: list[tuple[int, int, str]]) -> dict[int, dict[str, Any]]:
    """Fills the buckets of a process from its mappings. Returns the shared files it maps, by inode."""
    threads_by_tid = {thread["tid"]: thread["name"] for thread in view.threads}
    stack_pointers = [(thread["stack_pointer"], thread["name"]) for thread in view.threads if thread["stack_pointer"]]
    ranges = reported_ranges(view.snapshot) or borrowed_ranges
    ranges = sorted(
        ranges
        + [
            heap
            for heap in glibc_heap_ranges(view.vmas)
            if not any(start < heap[1] and heap[0] < end for start, end, _ in ranges)
        ]
    )
    shared_files: dict[int, dict[str, Any]] = {}

    def add(bucket_name: str, vma: Vma, fraction: float, piece: tuple[int, int]) -> None:
        bucket = view.buckets.setdefault(bucket_name, Bucket())
        pss = vma.fields.get("Pss", 0) * fraction
        bucket.pss += pss
        bucket.rss += vma.fields.get("Rss", 0) * fraction
        bucket.private += (vma.fields.get("Private_Clean", 0) + vma.fields.get("Private_Dirty", 0)) * fraction
        bucket.lazy_free += vma.fields.get("LazyFree", 0) * fraction
        bucket.swap += vma.fields.get("Swap", 0) * fraction
        if "Pss_Dirty" in vma.fields:
            bucket.dirty += vma.fields["Pss_Dirty"] * fraction
        else:
            rss = vma.fields.get("Rss", 0)
            shared_dirty = vma.fields.get("Shared_Dirty", 0) * (vma.fields.get("Pss", 0) / rss if rss else 0)
            bucket.dirty += (vma.fields.get("Private_Dirty", 0) + shared_dirty) * fraction
        view.vma_rows.append((f"{piece[0]:x}", f"{piece[1]:x}", vma.perms, vma.name, vma.inode, pss, bucket_name))

    for vma in view.vmas:
        name = vma.name
        if name.startswith("/memfd:"):
            entry = shared_files.setdefault(vma.inode, {"name": name, "pss": 0, "rss": 0, "size": 0})
            entry["pss"] += vma.fields.get("Pss", 0)
            entry["rss"] += vma.fields.get("Rss", 0)
            entry["size"] = max(entry["size"], vma.size + vma.offset)
            view.vma_rows.append((f"{vma.start:x}", f"{vma.end:x}", vma.perms, name, vma.inode, 0, "shared"))
            continue
        if name == "[heap]":
            add("glibc-malloc", vma, 1, (vma.start, vma.end))
            continue
        if name == "[stack]":
            add("stacks/main", vma, 1, (vma.start, vma.end))
            continue
        if name.startswith("[anon:"):
            add(bucket_of_anon_name(name[6:-1], threads_by_tid), vma, 1, (vma.start, vma.end))
            continue
        if name.startswith("[") or name.startswith("//anon"):
            add(
                "kernel/special-mappings"
                if name in ("[vdso]", "[vvar]", "[vsyscall]", "[vvar_vclock]")
                else "other-anonymous/" + name.strip("[]"),
                vma,
                1,
                (vma.start, vma.end),
            )
            continue
        if name.startswith("/dev/dri/"):
            add("gpu/mapped", vma, 1, (vma.start, vma.end))
            continue
        if name.startswith("/SYSV") or name.startswith("/dev/shm/"):
            add("shared/system-v-or-posix", vma, 1, (vma.start, vma.end))
            continue
        if name:
            add(file_bucket(vma, view.exe), vma, 1, (vma.start, vma.end))
            continue

        # Unnamed anonymous memory: first the ranges that the process reported, then what the stack pointers, the
        # permissions and the shape of the mapping tell.
        pieces: list[tuple[int, int, Optional[str]]] = []
        cursor = vma.start
        for start, end, owner in ranges:
            if end <= vma.start or start >= vma.end:
                continue
            piece_start = max(start, vma.start)
            if piece_start > cursor:
                pieces.append((cursor, piece_start, None))
            piece_end = min(end, vma.end)
            if piece_end > max(cursor, piece_start):
                pieces.append((max(cursor, piece_start), piece_end, owner))
                cursor = piece_end
        if cursor < vma.end:
            pieces.append((cursor, vma.end, None))

        named = []
        for start, end, owner in pieces:
            if owner is None:
                owner, threads = unclaimed_bucket(vma, start, end, stack_pointers)
                if threads:
                    view.buckets.setdefault(owner, Bucket()).count += threads
            named.append((start, end, owner))
        if len(named) == 1 or vma.fields.get("Rss", 0) == 0:
            for start, end, owner in named:
                add(owner, vma, (end - start) / vma.size, (start, end))
            continue
        view.split_vmas += 1
        counts = [present_pages(view.pid, start, end) for start, end, _ in named]
        total = sum(count or 0 for count in counts)
        for (start, end, owner), count in zip(named, counts):
            fraction = (count or 0) / total if total else (end - start) / vma.size
            add(owner, vma, fraction, (start, end))

    page_tables = view.status.get("VmPTE", 0)
    view.buckets.setdefault("kernel/page-tables", Bucket()).pss += page_tables
    return shared_files


def memfd_purpose(name: str) -> tuple[str, Optional[int]]:
    """The purpose and creator of a shared file from its name, /memfd:lb:<purpose>:<pid> (deleted)."""
    inner = name.removeprefix("/memfd:").removesuffix(" (deleted)")
    if inner.startswith("lb:"):
        purpose, _, creator = inner[3:].rpartition(":")
        if creator.isdigit():
            return purpose, int(creator)
        return inner[3:], None
    if not inner:
        return "unnamed", None
    return "library:" + inner, None


def reporter_children(view: ProcessView) -> list[Child]:
    """What the in-process reporters of a process count as requested bytes of mimalloc, by reporter and owner."""
    if view.snapshot is None:
        return []
    data = view.snapshot.get("data", {})
    children: list[Child] = []
    style: dict[str, float] = {}
    layout: dict[str, float] = {}
    styled_elements = 0
    live_rows = 0
    for document in data.get("documents", []):
        for owner, value in document.get("style", {}).get("owners", {}).items():
            style[owner] = style.get(owner, 0) + value
        styled_elements += document.get("style", {}).get("styledElements", 0)
        for owner, value in document.get("layout", {}).get("owners", {}).items():
            layout[owner] = layout.get(owner, 0) + value
        live_rows += document.get("layout", {}).get("liveRows", 0)
    for owner, value in style.items():
        children.append(Child(f"style/{owner}", value, styled_elements, "styled elements"))
    for owner, value in layout.items():
        children.append(Child(f"layout/{owner}", value, live_rows, "live layout rows"))
    gc = data.get("gc")
    if gc:
        external = sum(allocator.get("external_bytes", 0) for allocator in gc.get("allocators", []))
        if external:
            children.append(Child("gc-cell-external", external))
    return children


def thread_heap_reports(view: ProcessView) -> list[dict[str, Any]]:
    """The heaps of the threads other than the main one, as each thread last reported them, with the age of the report
    at the snapshot in seconds and the free bytes."""
    if view.snapshot is None:
        return []
    reports = []
    snapshot_ns = view.snapshot.get("time_ns", 0)
    for report in view.snapshot.get("data", {}).get("mimalloc", {}).get("thread_heaps", []):
        heaps = report.get("heaps", {}).values()
        reports.append(
            {
                "thread": report.get("thread", ""),
                "family": thread_family(report.get("thread", "")) or "?",
                "exited": bool(report.get("exited")),
                "age": (snapshot_ns - report.get("time_ns", snapshot_ns)) / 1e9,
                "committed": sum(heap.get("committed", 0) for heap in heaps),
                "free": sum(heap.get("committed", 0) - heap.get("used", 0) for heap in heaps),
            }
        )
    return reports


def children_from_snapshot(view: ProcessView, has_samples: bool) -> dict[str, tuple[list[Child], Optional[Child]]]:
    """The in-process reports of a process, by bucket: requested-byte children and allocator free space. With samples,
    the children of mimalloc are the sampled areas (added later), so the reporters, which overlap them, stay out."""
    result: dict[str, tuple[list[Child], Optional[Child]]] = {}
    if view.snapshot is None:
        return result
    data = view.snapshot.get("data", {})

    mimalloc_children: list[Child] = [] if has_samples else reporter_children(view)
    families: dict[str, list[float]] = {}
    for report in thread_heap_reports(view):
        name = report["family"] + (" (exited)" if report["exited"] else "")
        entry = families.setdefault(name, [0.0, 0, 0.0])
        entry[0] += report["free"]
        entry[1] += 1
        entry[2] = max(entry[2], report["age"])
    for name, (free, threads, age) in families.items():
        mimalloc_children.append(
            Child(f"thread-heaps-free/{name}", free, int(threads), "threads", capped=True, age=age)
        )
    mimalloc = data.get("mimalloc", {})
    main_thread_free = None
    heaps = mimalloc.get("main_thread_heaps", {})
    if heaps:
        free = sum(heap.get("committed", 0) - heap.get("used", 0) for heap in heaps.values())
        main_thread_free = Child("allocator-free", free)
    result["mimalloc"] = (mimalloc_children, main_thread_free)

    gc = data.get("gc")
    if gc:
        allocators: dict[str, list[float]] = {}
        free_slots = 0
        for allocator in gc.get("allocators", []):
            name = allocator.get("name", "generic")
            if name == "generic":
                name = f"generic-{allocator.get('cell_size', 0)}"
            totals = allocators.setdefault(name, [0, 0])
            totals[0] += allocator.get("live_bytes", 0)
            totals[1] += allocator.get("live_cells", 0)
            free_slots += allocator.get("free_bytes", 0)
        gc_children = [Child(name, totals[0], int(totals[1]), "cells") for name, totals in allocators.items()]
        result["gc/heap"] = (gc_children, Child("cell-slots-free", free_slots, capped=True))

    malloc = data.get("malloc")
    if malloc:
        malloc_children = [Child("in-use", malloc.get("in_use", 0))]
        if "glibc-malloc" in view.buckets and any(
            row[6] == "glibc-malloc" and row[3].startswith("[anon:glibc: malloc]") for row in view.vma_rows
        ):
            malloc_children.append(Child("mmapped-chunks", malloc.get("mmap", 0)))
        result["glibc-malloc"] = (malloc_children, Child("allocator-free", malloc.get("free", 0), capped=True))

    skia = data.get("skia")
    surfaces = data.get("gpu_surfaces")
    if surfaces is not None:
        # NB: The surfaces that the compositor holds are Skia's resources too, or memory that Skia wraps, so Skia's
        #     other resources are what its dump counts beyond them.
        gpu_children: list[Child] = []
        by_purpose: dict[str, list[float]] = {}
        for entry in surfaces:
            totals = by_purpose.setdefault(entry.get("purpose", "?"), [0.0, 0])
            totals[0] += entry.get("bytes", 0)
            totals[1] += entry.get("count", 0)
        for purpose, (value, count) in by_purpose.items():
            gpu_children.append(Child(purpose, value, int(count) or None, "surfaces"))
        skia_total = sum(group.get("bytes", 0) for group in (skia or {}).get("resources_by_kind", []))
        walked = sum(value for value, _ in by_purpose.values())
        gpu_children.append(Child("skia-other", max(0.0, skia_total - walked)))
        result["gpu/drm"] = (gpu_children, None)
    elif skia:
        result["gpu/drm"] = ([Child("skia-resource-cache", skia.get("resource_bytes", 0))], None)
    return result


def add_sampled_children(
    phase: str,
    view: ProcessView,
    children_by_bucket: dict[str, tuple[list[Child], Optional[Child]]],
    areas: dict[str, Group],
    checks: list[tuple[str, str, str, str]],
) -> None:
    """Adds the sampled live bytes of each area to the mimalloc bucket, and a check of each reporter against the samples
    of its area."""
    if not areas:
        return
    children, allocator_free = children_by_bucket.get("mimalloc", ([], None))
    reporters = reporter_children(view)
    for area, group in sorted(areas.items(), key=lambda item: -item[1].bytes):
        prefix = REPORTED_AREAS.get(area)
        reported = [child for child in reporters if prefix and (child.name == prefix or child.name.startswith(prefix))]
        if reported:
            total = sum(child.bytes for child in reported)
            checks.append(
                (
                    phase,
                    view.key,
                    "reporter against samples",
                    f"{area}: reporter {mib(total)} MiB, sampled {mib(group.bytes)} MiB "
                    f"(SE {mib(standard_error(group.variance))}, {group.samples} samples)",
                )
            )
        if group.samples:
            children.append(Child(f"sampled/{area}", group.bytes, round(group.count), "allocations"))
    children_by_bucket["mimalloc"] = (children, allocator_free)


def charge_zygote_pages_to_copies(views: list[ProcessView]) -> None:
    """Charges the anonymous pages that renderers still share with the zygote they were copied from to the renderers,
    split evenly among them, and not to the zygote. Pss splits them with the zygote, so the census of a renderer would
    count more than its share of its own heap."""
    zygote = next((view for view in views if view.role == "render-zygote"), None)
    if zygote is None:
        return
    copies = [view for view in views if view.role == "render" and view.exe == zygote.exe]
    for view in [zygote] + copies:
        for name, bucket in view.buckets.items():
            if name.startswith(("file/", "shared/", "gpu/", "kernel/")):
                continue
            shared = bucket.rss - bucket.private
            bucket.pss = bucket.private if view is zygote else bucket.private + shared / max(1, len(copies))


def build_phase(
    phase: str,
    capture: dict[str, Any],
    snapshots: dict[str, Any],
    keys: dict[int, str],
    phase_dir: Path,
    areas: dict[str, dict[str, Group]],
) -> tuple[list[ProcessView], dict[str, dict[str, Any]], list[tuple[str, str, str, str]]]:
    """The leaves of every process of one phase, after charging each shared file once."""
    views: list[ProcessView] = []
    for process in capture["processes"]:
        pid = process["pid"]
        if keys.get(pid, "driver").startswith("driver"):
            continue
        directory = phase_dir / str(pid)
        views.append(
            ProcessView(
                key=keys[pid],
                pid=pid,
                role=keys[pid].partition(".")[0],
                exe=process["exe"],
                vmas=parse_smaps((directory / "smaps").read_text()),
                status=parse_kb_fields((directory / "status").read_text()),
                rollup=parse_kb_fields((directory / "smaps_rollup").read_text()),
                threads=process["threads"],
                descriptors=process["descriptors"],
                snapshot=snapshots.get(str(pid)),
            )
        )

    # A process without a snapshot of its own, like the zygote, has the arenas and the GC region of its copies.
    ranges_by_exe: dict[str, list[tuple[int, int, str]]] = {}
    for view in views:
        ranges_by_exe.setdefault(view.exe, []).extend(reported_ranges(view.snapshot))

    shared: dict[int, dict[str, Any]] = {}
    for view in views:
        mapped = classify_process(view, sorted(set(ranges_by_exe.get(view.exe, []))))
        for inode, entry in mapped.items():
            record = shared.setdefault(inode, {"name": entry["name"], "holders": {}, "blocks_bytes": None, "size": 0})
            holder = record["holders"].setdefault(view.key, {"rss": 0, "pss": 0, "descriptor": False})
            holder["rss"] += entry["rss"]
            holder["pss"] += entry["pss"]
            record["size"] = max(record["size"], entry["size"])
        for descriptor in view.descriptors:
            if "inode" in descriptor:
                record = shared.setdefault(
                    descriptor["inode"], {"name": descriptor["target"], "holders": {}, "blocks_bytes": None, "size": 0}
                )
                record["holders"].setdefault(view.key, {"rss": 0, "pss": 0, "descriptor": False})["descriptor"] = True
                record["blocks_bytes"] = descriptor.get("blocks_bytes")
                record["size"] = max(record["size"], descriptor.get("size", 0))

    charge_zygote_pages_to_copies(views)

    # Each shared file is charged once, to its creator if it still has it, else to the holder that maps most of it.
    views_by_key = {view.key: view for view in views}
    key_of_pid = {view.pid: view.key for view in views}
    for record in shared.values():
        purpose, creator_pid = memfd_purpose(record["name"])
        creator = key_of_pid.get(creator_pid) if creator_pid is not None else None
        holders = record["holders"]
        owner: str = sorted(holders, key=lambda key: (-holders[key]["rss"], role_rank(key)))[0]
        if creator is not None and creator in holders:
            owner = creator
        charged = record["blocks_bytes"]
        if charged is None:
            charged = max(holder["rss"] for holder in holders.values())
        bucket = views_by_key[owner].buckets.setdefault(f"shared/{purpose}", Bucket())
        bucket.pss += charged
        bucket.rss += charged
        bucket.count += 1
        also = bucket.attributes.setdefault("also_mapped_by", [])
        for key in holders:
            if key != owner and key not in also:
                also.append(key)
        if creator is None and creator_pid is not None:
            bucket.attributes["creator_gone"] = bucket.attributes.get("creator_gone", 0) + 1

    # GPU memory of each DRM client, once per client.
    seen_clients: set[tuple[str, str]] = set()
    for view in sorted(views, key=lambda view: role_rank(view.key)):
        for descriptor in view.descriptors:
            drm = descriptor.get("drm")
            if not drm:
                continue
            client = (drm.get("drm-pdev", ""), drm.get("drm-client-id", str(descriptor["fd"])))
            if client in seen_clients:
                continue
            seen_clients.add(client)
            bucket = view.buckets.setdefault("gpu/drm", Bucket())
            for key, value in drm.items():
                if key.startswith("drm-resident-"):
                    region = key.removeprefix("drm-resident-")
                    bucket.pss += drm_bytes(value)
                    bucket.attributes[region] = bucket.attributes.get(region, 0) + drm_bytes(value)

    leaves: dict[str, dict[str, Any]] = {}
    checks: list[tuple[str, str, str, str]] = []
    for view in views:
        children_by_bucket = children_from_snapshot(view, bool(areas.get(view.key)))
        add_sampled_children(phase, view, children_by_bucket, areas.get(view.key, {}), checks)
        for bucket_name, bucket in view.buckets.items():
            base = f"{view.key}/{bucket_name}"
            children, allocator_free = children_by_bucket.get(bucket_name, ([], None))
            if bucket_name.startswith("file/"):
                dirty = min(bucket.dirty, bucket.pss)
                add_leaf(leaves, base + "/clean", bucket.pss - dirty, bucket.count or None)
                add_leaf(leaves, base + "/dirty", dirty)
                continue
            if not children and allocator_free is None:
                if bucket.lazy_free > 0:
                    add_leaf(leaves, base + "/lazy-free", bucket.lazy_free)
                    add_leaf(leaves, base + "/resident", bucket.pss - bucket.lazy_free, bucket.count or None)
                else:
                    add_leaf(leaves, base, bucket.pss, bucket.count or None, attributes=bucket.attributes)
                continue
            requested = 0.0
            for child in children:
                if not child.capped:
                    add_leaf(leaves, f"{base}/{child.name}", child.bytes, child.count, child.unit)
                    requested += child.bytes
            if allocator_free is not None:
                free = allocator_free.bytes
                attributes = None
                if allocator_free.capped:
                    free = max(0.0, min(free, bucket.pss - requested - bucket.lazy_free))
                    attributes = {"reported_bytes": allocator_free.bytes}
                add_leaf(leaves, f"{base}/{allocator_free.name}", free, attributes=attributes)
                requested += free
            # NB: Free space that other threads reported can overlap lazy-free pages, and it gets what is left, shared
            #     out in proportion.
            capped = [child for child in children if child.capped]
            reported = sum(child.bytes for child in capped)
            room = max(0.0, bucket.pss - requested - bucket.lazy_free)
            for child in capped:
                share = child.bytes * min(1.0, room / reported) if reported > 0 else 0.0
                attributes = {"reported_bytes": child.bytes}
                if child.age is not None:
                    attributes["oldest_report_age_s"] = round(child.age, 1)
                add_leaf(leaves, f"{base}/{child.name}", share, child.count, child.unit, attributes=attributes)
                requested += share
            add_leaf(leaves, base + "/lazy-free", bucket.lazy_free)
            rest = bucket.pss - requested - bucket.lazy_free
            add_leaf(leaves, base + "/unattributed", rest)
            if rest < -MIB / 10:
                checks.append((phase, view.key, "negative balance", f"{bucket_name}: {mib(rest)} MiB"))
        for bucket_name, (children, _) in children_by_bucket.items():
            if bucket_name not in view.buckets and children:
                total = sum(child.bytes for child in children)
                checks.append(
                    (phase, view.key, "reported bytes without memory", f"{bucket_name}: {mib(total)} MiB reported")
                )
    return views, leaves, checks


def add_leaf(
    leaves: dict[str, dict[str, Any]],
    path: str,
    value: float,
    count: Optional[int] = None,
    unit: str = "",
    attributes: Optional[dict[str, Any]] = None,
) -> None:
    leaf = leaves.setdefault(path, {"bytes": 0.0, "count": None, "unit": unit, "attributes": {}})
    leaf["bytes"] += value
    if count is not None:
        leaf["count"] = (leaf["count"] or 0) + count
    if attributes:
        leaf["attributes"].update(attributes)


def role_rank(key: str) -> tuple[int, str]:
    role = key.partition(".")[0]
    return (ROLE_ORDER.index(role) if role in ROLE_ORDER else len(ROLE_ORDER), key)


def role_of(exe: str, has_log: bool) -> str:
    role = ROLES.get(exe, exe)
    # NB: The zygote never logs; its copies do.
    if role == "render" and not has_log:
        return "render-zygote"
    return role


def assign_keys(capture: dict[str, Any], logs: StatsLogs) -> dict[int, str]:
    """Names the processes of a phase by their role, with an index from the second process of a role on, in order of
    start. A renderer that replaced another one has the same name, so that phases compare."""
    keys: dict[int, str] = {}
    used: dict[str, int] = {}
    processes = sorted(capture["processes"], key=lambda process: (process.get("start_time") or 0, process["pid"]))
    for process in processes:
        role = role_of(process["exe"], process["pid"] in logs.process_of_pid)
        index = used.get(role, 0)
        used[role] = index + 1
        keys[process["pid"]] = role if index == 0 else f"{role}.{index}"
    return keys


# ---------------------------------------------------------------------------------------------------------------------
# Allocation samples

FIGURE_SETS = ["live", "cumulative", "peak"]
FIGURE_FIELDS = ["bytes", "count", "samples", "variance"]
# The stack of a row that a snapshot left out of its table (the sum of those rows), of a row whose stack did not fit in
# the tables of the profiler, and of a row whose thread had no stack bounds.
REST_STACK = -2
OVERFLOW_STACK = -1

# The frames of the allocator and of containers, which the site of an allocation is above. Each pattern matches the
# start of the qualified name of a function, without its return type and parameters.
PLUMBING: list[tuple[str, str]] = [
    (
        r"(ak_k|kmalloc|kcalloc|krealloc|kfree|sampled_k|(.*::)?operator new|(.*::)?operator delete|"
        r"ladybird_(alloc|realloc|dealloc))",
        "AK's allocation functions, operator new of classes, and the functions that Rust allocates through",
    ),
    (r"(__rust_|__rdl_|__rg_|<.*? as core::alloc::global::GlobalAlloc>)", "Rust's allocator shims"),
    (
        r"AK::(Detail::)?(Vector|HashTable|HashMap|OrderedHashTable|OrderedHashMap|ByteBuffer|FixedArray|Bitmap|"
        r"CircularBuffer|Queue|SinglyLinkedList|DoublyLinkedList|Function|OwnPtr|NonnullOwnPtr|RefPtr|NonnullRefPtr|"
        r"make|try_make|adopt_own|adopt_nonnull_own_or_enomem|adopt_ref|create|Optional|Variant|JsonArray|JsonObject|"
        r"JsonValue)\b",
        "AK's containers, JSON values and smart pointers",
    ),
    (
        r"(AK::(Detail::)?(String|StringBase|StringData|StringBuilder|ByteString|ByteStringImpl|FlyString|Utf16String|"
        r"Utf16StringBase|Utf16StringData|Utf16FlyString|Utf16StringBuilder)\b|ladybird_utf16_|ladybird_string_|<*ak::)",
        "AK's strings, also through the functions that Rust calls and the ak crate, whose callers own them",
    ),
    (r"<*(alloc::|std::collections::|<.*? as alloc::)", "Rust's boxes, vectors, strings and reference counts"),
    (r"<*(hashbrown|smallvec|indexmap|thin_vec)::", "Rust's hash tables and small vectors"),
    (r"std::", "the C++ standard library's containers"),
    (
        r"<*(std::(sync|sys|thread|panicking|rt)::|core::)",
        "Rust's wrappers that run closures, and its core library, which cannot allocate by itself",
    ),
]
PLUMBING_PATTERN = re.compile("|".join(f"(?:{pattern})" for pattern, _ in PLUMBING))

# The areas of the stacks of allocation samples, as rules on the frames: a function pattern that matches the start of
# the qualified name of a function, and a file pattern. A stack gets the area of its first frame above the plumbing
# that a rule matches, trying the rules in order for each frame. The heap partition decides first for array buffers.
AREAS: list[tuple[str, str, Optional[str], Optional[str]]] = [
    (
        "measurement",
        "The stats log and its snapshots, which the measurement itself causes.",
        r"(Core::StatsLog|add_allocation_samples|<*\w+::stats_log::|WebContent::add_memory_snapshot|"
        r"Web::Internals::Internals::\w+_memory_report)",
        r"Libraries/LibCore/StatsLog\.cpp$",
    ),
    (
        "ipc",
        "Messages, buffers and queues of inter-process communication, and the endpoints that decode them.",
        r"(IPC::|\w+Endpoint\b|\w+Stub::handle|\w+Proxy<|Core::LocalSocket|<*lib_?ipc)",
        r"(Libraries/LibIPC/|Endpoint\.(h|cpp)$)",
    ),
    (
        "fetch-and-network",
        "Fetching and the network: requests, responses and their bodies, HTTP and its caches.",
        r"(Web::Fetch::|Fetch::|web_fetch_|Web::ResourceLoader|Requests::|HTTP::|<*libweb_rust::fetch|"
        r"<*libweb_bindings_rust::(fetch|html::fetching)|<*libhttp_rust|<*requestserver_|<*librequests|curl_)",
        r"(Libraries/Lib(Fetch|Requests|HTTP)/|Services/RequestServer/)",
    ),
    (
        "fonts-and-text",
        "Fonts and text: font files and faces, the font catalog, shaping and glyph runs.",
        r"(<*libgfx_rust::(text_layout|font|shap)|Gfx::(\w*Font|Typeface)|font_catalog|\w*FontServer|"
        r"Web::CSS::FontFace|hb_|<*skrifa|<*read_fonts|<*harfrust)",
        r"(Libraries/LibGfx/Font/|Libraries/LibGfx/TextLayout)",
    ),
    (
        "images",
        "Images: bitmaps, decoding and decoded image data.",
        r"(Gfx::(Bitmap|ImmutableBitmap|\w*ImageDecoder)|ImageDecoder|Web::HTML::(SharedResourceRequest|"
        r"\w*DecodedImageData)|<*libimage|image_decoder)",
        r"(Libraries/LibGfx/ImageFormats/|Libraries/LibImageDecoderClient/|Services/ImageDecoder/)",
    ),
    (
        "gc-cell-external",
        "Storage outside the GC heap of the kinds of JavaScript cells that report it as external memory: strings, "
        "array buffers (the ArrayBuffer heap partition), maps and sets, symbols, errors, promises, finalization "
        "registries, Intl objects and bytecode executables. The gc-cell-external reporter counts what the live "
        "cells report.",
        r"(<*libjs_rust::(runtime::(primitive_string|array_buffer|map|set|weak_map|weak_set|symbol|error|error_data|"
        r"promise|finalization_registry|intl)|utf16|bytecode::executable)\b|JS::(PrimitiveString|ArrayBuffer)\b)",
        None,
    ),
    (
        "js-code",
        "JavaScript source text and what is made from it: the parser, the syntax tree, bytecode and JIT data.",
        r"(<*libjs_rust::(bytecode|parser|ast|jit|lexer|source_code|compiler)|JS::(Bytecode|Parser|Lexer)\b)",
        None,
    ),
    (
        "js-runtime",
        "The rest of the JavaScript engine and its bindings: objects, shapes and property caches, built-ins, the "
        "interpreter, and the bindings that call into the engine.",
        r"(<*libjs_rust::|JS::|<*libweb_bindings_rust::)",
        r"Libraries/LibJS/",
    ),
    (
        "style",
        "Style: CSS parsing, style sheets, selectors, the cascade and computed values.",
        r"(Web::CSS::|<*libweb_rust::css::|web_css_)",
        r"Libraries/LibWeb/CSS/",
    ),
    (
        "layout",
        "Layout: the layout tree, boxes, inline content and fragments.",
        r"(Web::Layout::|<*libweb_rust::layout::|render_state_update_layout)",
        r"Libraries/LibWeb/Layout/",
    ),
    (
        "paint-and-display-list",
        "Painting: paintables, display lists and their recording.",
        r"(Web::Painting::|<*libweb_rust::painting::|<*libcompositing_rust::display_list|\w*DisplayList)",
        r"Libraries/LibWeb/Painting/",
    ),
    (
        "compositor-layers-and-tiles",
        "The compositor: visual context trees, layers, tiles and presentation.",
        r"(<*compositor_core::|<*libcompositing_rust::|Compositor::)",
        r"(Services/Compositor/|Libraries/LibCompositing/)",
    ),
    (
        "dom-and-html-parser",
        "The DOM and the HTML parser: nodes, elements, documents and what the parser builds them from.",
        r"(Web::DOM::|Web::HTML::(?!EventLoop|Task\b|\w*TaskQueue)|<*libweb_rust::(dom|html|"
        r"incremental_document_parser)|document_host_)",
        r"Libraries/LibWeb/(DOM|HTML/(?!EventLoop/))",
    ),
    (
        "gc",
        "The garbage collector's tables outside its heap, such as roots and weak containers.",
        r"(GC::(?!Function\b)|<*libgc_rust::)",
        None,
    ),
    (
        "event-loops-and-threads",
        "Event loops, their queues and timers, and threads.",
        r"(Core::(ThreadEventQueue|EventLoop|Timer|Notifier|Promise|deferred_invoke)|Threading::|<*std::thread::)",
        r"(Libraries/LibThreading/|Libraries/LibCore/(ThreadEventQueue|EventLoop))",
    ),
]
AREA_RULES = [
    (
        name,
        re.compile(function_pattern) if function_pattern else None,
        re.compile(file_pattern) if file_pattern else None,
    )
    for name, _, function_pattern, file_pattern in AREAS
]
OTHER_AREAS = {
    "strings": "Strings whose stacks no rule above matches: the String heap partition or AK's string plumbing.",
    "other": "Stacks that no rule matches; stacks --by area lists their largest sites, and --area other all of them.",
    "unresolved": (
        "Rows without frames: those that the snapshot left out of its table, stacks that did not fit in the tables of "
        "the sampler, and threads whose stack bounds were unknown."
    ),
}
# The areas that a reporter of the snapshot counts exactly, by the name of its children under mimalloc.
REPORTED_AREAS = {"style": "style/", "layout": "layout/", "gc-cell-external": "gc-cell-external"}
STRING_PLUMBING = re.compile(PLUMBING[3][0])
# NB: An inlined frame can have a short name without its class, so the files of AK's containers and strings count too.
PLUMBING_FILES = re.compile(
    r"AK/(kmalloc|Vector|HashTable|HashMap|ByteBuffer|FixedArray|Function|OwnPtr|NonnullOwnPtr|RefPtr|NonnullRefPtr|"
    r"Optional|Variant|Queue|CircularBuffer|StringBuilder|String|StringBase|StringData|ByteString|ByteStringImpl|"
    r"FlyString|Utf16String|Utf16StringBase|Utf16StringData|Utf16FlyString|Utf16StringBuilder|FFIHelpers|JsonArray|"
    r"JsonObject|JsonValue)\.(h|cpp)$"
)


def function_core(name: str) -> str:
    """The qualified name of a function without its return type and parameters."""
    depth = 0
    end = len(name)
    for index, character in enumerate(name):
        if character in "<[":
            depth += 1
        elif character in ">]":
            depth = max(0, depth - 1)
        elif character == "(" and depth == 0 and not name[:index].endswith("operator"):
            end = index
            break
    core = name[:end]
    depth = 0
    start = 0
    for index, character in enumerate(core):
        if character in "<[":
            depth += 1
        elif character in ">]":
            depth = max(0, depth - 1)
        elif character == " " and depth == 0 and not core[:index].endswith("operator"):
            start = index + 1
    return core[start:]


def is_plumbing(frame: Frame) -> bool:
    return PLUMBING_PATTERN.match(frame.name()) is not None or PLUMBING_FILES.search(frame.path) is not None


def elf_load_segments(path: str, cache: dict[str, list[tuple[int, int, int]]]) -> list[tuple[int, int, int]]:
    """The PT_LOAD segments of a 64-bit little-endian ELF file: file offset, virtual address and file size."""
    if path in cache:
        return cache[path]
    segments = []
    try:
        with open(path, "rb") as file:
            header = file.read(64)
            if header[:4] == b"\x7fELF" and header[4] == 2 and header[5] == 1:
                table_offset = struct.unpack_from("<Q", header, 32)[0]
                entry_size, entry_count = struct.unpack_from("<HH", header, 54)
                file.seek(table_offset)
                table = file.read(entry_size * entry_count)
                for index in range(entry_count):
                    kind, _, offset, address, _, size = struct.unpack_from("<IIQQQQ", table, index * entry_size)
                    if kind == 1:
                        segments.append((offset, address, size))
    except OSError:
        pass
    cache[path] = segments
    return segments


class AddressResolver:
    """Turns the addresses of a process into a module and an address in the module's ELF file, from its mappings.
    Code outside any file is [jit], and an address outside code is [unknown]."""

    def __init__(self, vmas: list[Vma], segment_cache: dict[str, list[tuple[int, int, int]]]):
        self.vmas = sorted(vmas, key=lambda vma: vma.start)
        self.starts = [vma.start for vma in self.vmas]
        self.segment_cache = segment_cache

    def resolve(self, address: int) -> tuple[str, int]:
        index = bisect.bisect_right(self.starts, address) - 1
        if index < 0 or address >= self.vmas[index].end:
            return "[unknown]", 0
        vma = self.vmas[index]
        if not vma.name or vma.name.startswith("["):
            return ("[jit]" if "x" in vma.perms else "[unknown]"), 0
        path = vma.name.removesuffix(" (deleted)")
        offset = address - vma.start + vma.offset
        for segment_offset, segment_address, size in elf_load_segments(path, self.segment_cache):
            if segment_offset <= offset < segment_offset + size:
                return path, segment_address + offset - segment_offset
        return path, offset


def store_allocation_samples(
    database: sqlite3.Connection,
    phase: str,
    key: str,
    allocations: dict[str, Any],
    vmas: list[Vma],
    frame_ids: dict[tuple[str, int], int],
) -> None:
    """Stores the stacks and rows of the allocation samples of a process, with each address as a module and an
    address in it, so that the symbols can be resolved after the processes are gone."""
    resolver = AddressResolver(vmas, {})
    for index, stack in enumerate(allocations.get("stacks", [])):
        ids = []
        for address in stack:
            location = resolver.resolve(address)
            if location not in frame_ids:
                frame_ids[location] = len(frame_ids) + 1
                database.execute("insert into allocation_frames values (?, ?, ?)", (frame_ids[location], *location))
            ids.append(str(frame_ids[location]))
        database.execute("insert into allocation_stacks values (?, ?, ?, ?)", (phase, key, index, ",".join(ids)))
    columns = allocations.get("columns", [])
    width = 3 + len(FIGURE_SETS) * len(FIGURE_FIELDS)
    for row in allocations.get("rows", []):
        values = dict(zip(columns, row))
        database.execute(
            f"insert into allocation_rows values (?, ?, ?, ?, ?{', ?' * (width - 3)})",
            (
                phase,
                key,
                values.get("stack", OVERFLOW_STACK),
                values.get("thread", ""),
                values.get("partition", ""),
                *[values.get(f"{figures}_{name}", 0) for figures in FIGURE_SETS for name in FIGURE_FIELDS],
            ),
        )
    rest = allocations.get("rest")
    if rest and rest[0]:
        database.execute(
            f"insert into allocation_rows values (?, ?, ?, ?, ?{', ?' * (width - 3)})",
            (phase, key, REST_STACK, "", "", *rest[1:]),
        )


ADDR2LINE_DISCRIMINATOR = re.compile(r"\s*\(discriminator \d+\)$")


def run_addr2line(module: str, addresses: list[int]) -> dict[int, list[tuple[str, str, int]]]:
    """The function, file and line of each address of a module, inlined frames first, with names demangled."""
    try:
        process = subprocess.run(
            ["addr2line", "-e", module, "-f", "-i", "-C", "-a"],
            input="\n".join(f"0x{address:x}" for address in addresses) + "\n",
            capture_output=True,
            text=True,
            timeout=600,
        )
    except (OSError, subprocess.TimeoutExpired):
        return {}
    result: dict[int, list[tuple[str, str, int]]] = {}
    current: Optional[int] = None
    lines = process.stdout.splitlines()
    index = 0
    while index < len(lines):
        line = lines[index]
        index += 1
        if re.fullmatch(r"0x[0-9a-f]+", line):
            current = int(line, 16)
            result[current] = []
            continue
        if current is None:
            continue
        location = ADDR2LINE_DISCRIMINATOR.sub("", lines[index]) if index < len(lines) else "??:0"
        index += 1
        path, _, number = location.rpartition(":")
        if path.startswith(str(LADYBIRD_SOURCE_DIR) + "/"):
            path = path[len(str(LADYBIRD_SOURCE_DIR)) + 1 :]
        if path in ("??", ""):
            path = ""
        result[current].append((line if line != "??" else "", path, int(number) if number.isdigit() else 0))
    return result


def resolve_allocation_symbols(database: sqlite3.Connection) -> None:
    """Resolves the frames that the symbol table does not have yet, in one batch per module."""
    pending: dict[str, list[int]] = {}
    for module, address in database.execute(
        "select f.module, f.address from allocation_frames f left join allocation_symbols s "
        "on s.module = f.module and s.address = f.address where s.module is null"
    ):
        pending.setdefault(module, []).append(address)
    for module, addresses in pending.items():
        resolved = run_addr2line(module, addresses) if module.startswith("/") and os.path.exists(module) else {}
        rows = []
        for address in addresses:
            frames = [frame for frame in resolved.get(address, []) if frame[0]]
            rows.append((module, address, json.dumps(frames)))
        database.executemany("insert into allocation_symbols values (?, ?, ?)", rows)


@dataclass
class Frame:
    function: str
    path: str
    line: int
    module: str

    def location(self) -> str:
        # NB: Rust code has no line tables in this build, so its frames name their compilation unit instead of a file.
        return f"{self.path}:{self.line}" if "/" in self.path else os.path.basename(self.module)

    def name(self) -> str:
        return function_core(self.function)


@dataclass
class SampleRow:
    process: str
    stack: int
    frames: list[Frame]
    thread: str
    partition: str
    figures: dict[str, tuple[float, float, int, float]]

    def kind(self) -> str:
        if self.stack == REST_STACK:
            return "rest"
        if self.stack == OVERFLOW_STACK:
            return "overflow"
        return "stack" if self.frames else "no stack"


def load_frames(database: sqlite3.Connection) -> dict[int, list[Frame]]:
    """The frames of each address that a stack has, inlined frames first."""
    result: dict[int, list[Frame]] = {}
    for frame, module, address, symbols in database.execute(
        "select f.frame, f.module, f.address, s.frames from allocation_frames f left join allocation_symbols s "
        "on s.module = f.module and s.address = f.address"
    ):
        entries = json.loads(symbols) if symbols else []
        if entries:
            result[frame] = [Frame(function, path, line, module) for function, path, line in entries]
        elif module.startswith("["):
            result[frame] = [Frame(module, "", 0, module)]
        else:
            result[frame] = [Frame(f"{os.path.basename(module)}+0x{address:x}", "", 0, module)]
    return result


# The frames of a snapshot before it reads the samples; older runs sampled them.
SNAPSHOT_FRAMES = re.compile(r"(\S+ )?Core::(add_allocation_samples|StatsLog::add_process_memory)\(")


def is_snapshot_stack(frames: list[Frame]) -> bool:
    """Whether a stack is of the stats log's own work, such as a snapshot's tables, rather than of what it reports.
    A callback of the allocator can end a stack before the function that asked for it."""
    if any(SNAPSHOT_FRAMES.match(frame.function) for frame in frames):
        return True
    site = next((frame for frame in frames if not is_plumbing(frame)), None)
    return site is not None and site.path == "Libraries/LibCore/StatsLog.cpp"


def load_sample_rows(
    database: sqlite3.Connection, phase: str, process: Optional[str], frames: Optional[dict[int, list[Frame]]] = None
) -> list[SampleRow]:
    frames = frames if frames is not None else load_frames(database)
    stacks: dict[tuple[str, int], list[Frame]] = {}
    for key, stack, ids in database.execute(
        "select process, stack, frames from allocation_stacks where phase = ?", (phase,)
    ):
        stacks[(key, stack)] = [frame for id in ids.split(",") if id for frame in frames.get(int(id), [])]
    rows = []
    for row in database.execute("select * from allocation_rows where phase = ?", (phase,)):
        key = row[1]
        if process is not None and key != process:
            continue
        # NB: What the snapshot allocates before it reads the samples is still live then and freed right after.
        if is_snapshot_stack(stacks.get((key, row[2]), [])):
            continue
        values = row[5:]
        figures = {
            name: tuple(values[index * len(FIGURE_FIELDS) : (index + 1) * len(FIGURE_FIELDS)])
            for index, name in enumerate(FIGURE_SETS)
        }
        rows.append(SampleRow(key, row[2], stacks.get((key, row[2]), []), row[3], row[4], figures))  # type: ignore[arg-type]
    return rows


def site_of(row: SampleRow) -> Optional[Frame]:
    """The first frame of a stack that is not plumbing, or the outermost frame if all are."""
    for frame in row.frames:
        if not is_plumbing(frame):
            return frame
    return row.frames[-1] if row.frames else None


def row_label(row: SampleRow) -> Optional[str]:
    """The label of a row that has no frames to group it by, or None."""
    return {
        "rest": "[rows that the snapshot left out]",
        "overflow": "[stacks that did not fit in the tables]",
        "no stack": "[threads without stack bounds]",
    }.get(row.kind())


def area_of(row: SampleRow) -> str:
    if row.kind() != "stack":
        return "unresolved"
    if row.partition == "ArrayBuffer":
        return "gc-cell-external"
    for frame in row.frames:
        if is_plumbing(frame):
            continue
        name = frame.name()
        for area, function_rule, file_rule in AREA_RULES:
            if (function_rule and function_rule.match(name)) or (file_rule and file_rule.search(frame.path)):
                return area
    if row.partition == "String" or any(STRING_PLUMBING.match(frame.name()) for frame in row.frames):
        return "strings"
    return "other"


def area_explanation(area: str) -> str:
    return next((explanation for name, explanation, _, _ in AREAS if name == area), OTHER_AREAS.get(area, ""))


def sampled_areas(rows: list[SampleRow]) -> dict[str, dict[str, Group]]:
    """The live figures of the rows of each process by area."""
    result: dict[str, dict[str, Group]] = {}
    for row in rows:
        result.setdefault(row.process, {}).setdefault(area_of(row), Group()).add(row.figures["live"])
    return result


def site_label(row: SampleRow) -> str:
    label = row_label(row)
    if label is not None:
        return label
    frame = site_of(row)
    assert frame is not None
    return f"{frame.name()}  {frame.location()}"


def matching_bracket(text: str, start: int) -> int:
    """The index of the bracket that closes the one at start, or -1."""
    depth = 0
    for index in range(start, len(text)):
        if text[index] in "<([":
            depth += 1
        elif text[index] in ">)]":
            depth -= 1
            if depth == 0:
                return index
    return -1


def name_components(core: str) -> list[str]:
    """The components of a qualified name without its return type and parameters. A name that starts with a qualified
    self type, such as <A as B>::f or <A<T>>::f, takes the path of A. Generic arguments and markers in braces, such as
    those of closures and shims, are left out."""
    components: list[str] = []
    if core.startswith("<"):
        end = matching_bracket(core, 0)
        if end < 0:
            return [core]
        inner = core[1:end]
        depth = 0
        for index, character in enumerate(inner):
            if character in "<([":
                depth += 1
            elif character in ">)]":
                depth -= 1
            elif depth == 0 and inner.startswith(" as ", index):
                inner = inner[:index]
                break
        inner = re.sub(r"^(&|\*const |\*mut |mut |dyn )+", "", inner)
        if inner.startswith(("[", "(")):
            inner = re.split(r"[;,]", inner[1:], maxsplit=1)[0].rstrip("])")
        components = name_components(inner)
        core = core[end + 1 :]
    stripped = []
    depth = 0
    for character in core:
        if character == "<":
            depth += 1
        elif character == ">":
            depth = max(0, depth - 1)
        elif depth == 0:
            stripped.append(character)
    components += [part for part in "".join(stripped).split("::") if part and not part.startswith("{")]
    return components


def path_of_frame(frame: Frame, depth: int) -> str:
    """The namespace or module path of a frame, cut to depth components. A function outside any namespace has the
    directory of its file, or its own name where its file is not known."""
    name = frame.function.replace("(anonymous namespace)", "{anonymous}")
    core = function_core(name)
    if "::operator" in core:
        core = core[: core.index("::operator")] + "::operator"
    components = name_components(core)[:-1]
    if components:
        return "::".join(components[:depth])
    if "/" in frame.path:
        return os.path.dirname(frame.path) + "/"
    return frame.name()


# What the bytes of a stack are, from the plumbing frames between the allocator and the site: the innermost of them that
# a rule matches decides, with the rules tried in order for each frame. A function pattern matches the start of the
# qualified name of a function, and a file pattern the file of an inlined frame whose name is short.
KINDS: list[tuple[str, str, Optional[str], Optional[str]]] = [
    (
        "string/utf16",
        "The data of AK's UTF-16 strings (Utf16String, Utf16FlyString), also those that Rust makes. -one-byte and "
        "-two-byte tell the storage: one byte per code unit when no code unit is above U+00FF, else two. The storage "
        "is told by the line that calls create_uninitialized() in a C++ frame, or by a Rust function that makes only "
        "one-byte strings; read from the source of this checkout.",
        r"(AK::Detail::Utf16StringData::|AK::Utf16String\b|AK::Utf16FlyString\b|AK::Utf16StringBase\b|ladybird_utf16_|"
        r"<*ak::Utf16(Fly)?String\b)",
        r"AK/Utf16(String|FlyString|StringBase|StringData)\.(h|cpp)$",
    ),
    (
        "string/utf8",
        "The data of AK's UTF-8 strings (String, FlyString), also those that Rust makes.",
        r"(AK::Detail::(StringData|StringBase)\b|AK::String\b|AK::FlyString\b|ladybird_string_|<*ak::(Fly)?String\b)",
        r"AK/(String|FlyString|StringBase|StringData)\.(h|cpp)$",
    ),
    ("string/byte-string", "The data of AK's ByteString.", r"AK::(ByteString|ByteStringImpl)\b", r"AK/ByteString"),
    (
        "string/rust",
        "Rust's String, whose buffer is a vector of bytes.",
        r"(<*alloc::string::|<*alloc::fmt::format|<*alloc::str::|<str as alloc::)",
        None,
    ),
    ("string/c++", "Strings of the C++ standard library.", r"std::(__cxx11::)?basic_string", None),
    (
        "hash-table",
        "The tables of hash maps and sets: AK's HashTable and HashMap, Rust's hashbrown, the index of an indexmap, and "
        "the C++ standard library's unordered containers.",
        r"(AK::(Ordered)?Hash(Table|Map)\b|<*hashbrown::|<*std::collections::hash|<*indexmap::map::core::raw|"
        r"std::(_Hashtable|__detail::_Hashtable|unordered_))",
        r"AK/Hash(Table|Map)\.h$",
    ),
    (
        "byte-buffer",
        "Byte buffers: AK's ByteBuffer and CircularBuffer, and the String builders that grow one.",
        r"AK::(Detail::)?(ByteBuffer|CircularBuffer)\b",
        r"AK/(ByteBuffer|CircularBuffer)\.h$",
    ),
    (
        "vector",
        "Growable vectors and arrays: AK's Vector, FixedArray and the segments of a Queue; Rust's Vec (a String's "
        "buffer counts as string/rust), boxed and shared slices, a SmallVec that spilled to the heap and ThinVec; the "
        "C++ standard library's vector and deque; operator new[].",
        r"(AK::(Detail::)?(Vector|FixedArray|Queue|Bitmap)\b|<*alloc::(raw_vec|vec|collections::vec_deque|slice)::|"
        r"<*alloc::(boxed::Box|sync::Arc|rc::Rc)<\[|<\[|<*smallvec::|<*thin_vec::|std::(vector|deque|_Vector_base)|"
        r"(.*::)?operator new\[\])",
        r"AK/(Vector|FixedArray|Queue|Bitmap)\.h$",
    ),
    (
        "boxed-object",
        "One object on the heap: operator new of a class or of the whole program, AK's make, adopt and reference "
        "counts, the closures of AK::Function; Rust's Box, Arc and Rc.",
        r"((.*::)?operator new|AK::(make|try_make|adopt_own|adopt_nonnull_own_or_enomem|adopt_ref|make_ref_counted|"
        r"Function|OwnPtr|NonnullOwnPtr|RefPtr|NonnullRefPtr|RefCounted|AtomicRefCounted)\b|"
        r"<*alloc::(boxed|sync|rc)::|std::(make_shared|make_unique|__shared))",
        r"AK/(Function|OwnPtr|NonnullOwnPtr|RefPtr|NonnullRefPtr|RefCounted)\.h$",
    ),
]
KIND_RULES = [
    (
        name,
        re.compile(function_pattern) if function_pattern else None,
        re.compile(file_pattern) if file_pattern else None,
    )
    for name, _, function_pattern, file_pattern in KINDS
]
# The kind of a stack without a frame that a rule matches, by its heap partition.
PARTITION_KINDS = {"String": "string", "ArrayBuffer": "byte-buffer", "Buffer": "byte-buffer", "Layout": "boxed-object"}
OTHER_KINDS = {
    "string": "Stacks of the String heap partition whose frames do not tell the type of string.",
    "unknown": (
        "Stacks without a plumbing frame that tells the container: its code was inlined into the site, as in most "
        "Rust code here, whose frames carry no inlining information, or the site calls the allocator itself."
    ),
    "unresolved": OTHER_AREAS["unresolved"],
}
RUST_STRING = re.compile(next(pattern for name, _, pattern, _ in KINDS if name == "string/rust") or "")
ONE_BYTE_UTF16_RUST = re.compile(r"<*ak::Utf16(Fly)?String>::(try_from_ascii|from_ascii|from_short_ascii|from_latin1)")
source_line_cache: dict[tuple[str, int], str] = {}


def source_line(path: str, line: int) -> str:
    key = (path, line)
    if key not in source_line_cache:
        text = read_text(str(LADYBIRD_SOURCE_DIR / path)) if path and not path.startswith("/") else None
        lines = text.splitlines() if text else []
        source_line_cache[key] = lines[line - 1] if 0 < line <= len(lines) else ""
    return source_line_cache[key]


def utf16_storage(frames: list[Frame]) -> str:
    """Which storage a UTF-16 string has, from the frames between the allocator and the site."""
    for index, frame in enumerate(frames):
        if ONE_BYTE_UTF16_RUST.match(frame.name()):
            return "-one-byte"
        if frame.name().endswith("Utf16StringData::create_uninitialized") and index + 1 < len(frames):
            caller = frames[index + 1]
            text = source_line(caller.path, caller.line)
            if "StorageType::Latin1" in text:
                return "-one-byte"
            if "StorageType::UTF16" in text:
                return "-two-byte"
    return ""


def kind_of(row: SampleRow) -> str:
    if row.kind() != "stack":
        return "unresolved"
    site = site_of(row)
    plumbing = []
    for frame in row.frames:
        if frame is site:
            break
        plumbing.append(frame)
    kind = None
    for frame in plumbing:
        name = frame.name()
        for rule, function_rule, file_rule in KIND_RULES:
            if (function_rule and function_rule.match(name)) or (file_rule and file_rule.search(frame.path)):
                kind = rule
                break
        if kind is not None:
            break
    if kind == "vector" and any(RUST_STRING.match(frame.name()) for frame in plumbing):
        kind = "string/rust"
    if kind == "string/utf16":
        kind += utf16_storage(plumbing)
    if kind is None:
        kind = PARTITION_KINDS.get(row.partition, "unknown")
    return kind


def kind_explanation(kind: str) -> str:
    base = kind.removesuffix("-one-byte").removesuffix("-two-byte")
    return next((explanation for name, explanation, _, _ in KINDS if name == base), OTHER_KINDS.get(kind, ""))


def path_label(row: SampleRow, depth: int) -> str:
    label = row_label(row)
    if label is not None:
        return label
    frame = site_of(row)
    assert frame is not None
    return path_of_frame(frame, depth)


@dataclass
class Group:
    """The figures of the rows of a group added up. Variances add, since the samples are independent."""

    bytes: float = 0
    count: float = 0
    samples: int = 0
    variance: float = 0

    def add(self, figures: tuple[float, float, int, float]) -> None:
        self.bytes += figures[0]
        self.count += figures[1]
        self.samples += int(figures[2])
        self.variance += figures[3]


def group_rows(rows: list[SampleRow], metric: str, key_of: Callable[[SampleRow], list[str]]) -> dict[str, Group]:
    groups: dict[str, Group] = {}
    for row in rows:
        for key in key_of(row):
            groups.setdefault(key, Group()).add(row.figures[metric])
    return groups


def standard_error(variance: float) -> float:
    return max(0.0, variance) ** 0.5


def format_size(value: float) -> str:
    if abs(value) >= MIB:
        return f"{value / MIB:.2f} MiB"
    if abs(value) >= 1024:
        return f"{value / 1024:.1f} KiB"
    return f"{value:.0f} B"


def group_table(
    groups: dict[str, Group],
    total: float,
    top: int,
    label: str,
    inclusive: bool = False,
    kinds: Optional[dict[str, dict[str, float]]] = None,
) -> list[str]:
    # NB: Rows of other figures than the one shown, such as freed allocations for live bytes, have no samples here.
    ranked = sorted(
        ((key, group) for key, group in groups.items() if group.samples or group.bytes), key=lambda item: -item[1].bytes
    )
    rows = []
    for key, group in ranked[:top]:
        average = group.bytes / group.count if group.count else 0
        rows.append(
            [
                mib(group.bytes),
                f"{group.count:.0f}",
                format_size(average),
                f"{100 * group.bytes / total:.1f}%" if total else "-",
                mib(standard_error(group.variance)),
                "*" if group.samples < 5 else "",
            ]
            + ([main_kind(kinds.get(key, {}))] if kinds is not None else [])
            + [key]
        )
    # NB: The label column goes last, unpadded, since a label can be long.
    headers = ["MiB", "count", "average", "share", "SE MiB", "<5"] + (["kind"] if kinds is not None else [])
    numbers = format_table(headers, [row[:-1] for row in rows], 0)
    width = max(len(line) for line in numbers)
    lines = [f"{line.ljust(width)}  {key}" for line, key in zip(numbers, [label] + [row[-1] for row in rows])]
    if len(ranked) > top:
        # NB: A stack counts in every group of its frames, so the bytes of inclusive groups do not add up.
        rest = "" if inclusive else f", {mib(sum(group.bytes for _, group in ranked[top:]))} MiB"
        lines.append(f"({len(ranked) - top} more{rest})")
    return lines


def main_kind(kinds: dict[str, float]) -> str:
    """The kind with the most bytes, marked + when other kinds hold more than a quarter of the bytes."""
    if not kinds:
        return ""
    kind, value = max(kinds.items(), key=lambda item: item[1])
    total = sum(kinds.values())
    return kind + ("+" if total > 0 and value < 0.75 * total else "")


def kinds_by_key(
    rows: list[SampleRow], metric: str, key_of: Callable[[SampleRow], list[str]]
) -> dict[str, dict[str, float]]:
    result: dict[str, dict[str, float]] = {}
    for row in rows:
        kind = kind_of(row)
        for key in key_of(row):
            kinds = result.setdefault(key, {})
            kinds[kind] = kinds.get(kind, 0) + row.figures[metric][0]
    return result


# How the live bytes of a row change over the phases. A row gets the first label that fits.
READING_TEXT = """A way through a run that ends at code, from the largest question to the smallest:
  1. summary RUN: section 2 says whether the figures can be trusted, section 3 which process to look at and how much
     of it is free memory that it still holds, section 6 what the page is made of.
  2. tree RUN --process P --depth 3: the kinds of memory of the process. tree RUN1 RUN2 ... puts runs side by side.
  3. stacks RUN --process P --by area, then --by path, then --by site: who holds the sampled bytes, one column per
     phase. The life column tells data that is held from caches that a timer or a collection empties.
  4. stacks RUN --process P --by stack --filter NAME --depth 20: the whole story of one site.
  5. reports, gc, files: what the page is made of with its largest scripts and images, the GC classes and free cell
     slots, the mapped files, the heaps of the threads, the GPU surfaces of the compositor.
  6. stacks RUN1 RUN2 ... --by path: what recurs on every site and what belongs to one page.
What misleads:
  - A figure at settled can be a cache that the engine lets go of on its own. Read idle, floor and the life column
    before the settled column.
  - A collection only runs when the page allocates. What waits for one stays through idle and goes at floor.
  - The count and average of a row are estimates from samples; a row marked * stands on fewer than 5 of them.
  - kind is unknown where the build has no inlined frames, as for Rust code without line tables.
  - Samples start when a process opens its stats log. What a renderer inherits from the zygote is not sampled."""

LIFE_RULES: list[tuple[str, str]] = [
    ("transient", "at least 1 MiB at the high-water copy, and under 20 % of that live at settled and at idle"),
    (
        "idle-released",
        "at most half of its settled bytes left at idle: the engine's own timers or idle collections let go of it",
    ),
    (
        "collectable",
        "at most half of its idle bytes left at floor: a collection or an allocator purge frees it, but nothing "
        "triggered one; in a run without idle, judged from settled against floor",
    ),
    ("page-lifetime", "there at floor, at most half of that left at after-leave"),
    ("survives-page", "at least half of what it held at settled or idle still there at after-leave"),
    (
        "grows",
        "at least 20 % larger at idle or at interacted than at settled; it follows another label after a plus sign when "
        "both fit, as for a cache that fills again while the page idles and that a collection then empties",
    ),
]
LIFE_TEXT = (
    "life tells how the sampled live bytes of a row change over the phases; it states what the figures show, not what "
    "to change. A row gets the first label that fits, with +grows after it if that fits too, and none when the run "
    "lacks the phases to tell. A drop or a rise only counts when it is over three standard errors."
)


def life_labels(
    available: set[str],
    rows_by_phase: dict[str, list[SampleRow]],
    peak_rows: list[SampleRow],
    key_of: Callable[[SampleRow], list[str]],
) -> dict[str, str]:
    """The life label of each key, from the phases that have samples."""
    if "settled" not in available:
        return {}
    live = {phase: group_rows(rows_by_phase[phase], "live", key_of) for phase in PHASES if phase in available}
    peaks = group_rows(peak_rows, "peak", key_of)
    labels = {}
    for key in set().union(*live.values()):
        figures = {phase: groups.get(key, Group()) for phase, groups in live.items()}
        labels[key] = life_label(figures, peaks.get(key, Group()).bytes)
    return labels


def life_label(figures: dict[str, Group], high_water: float) -> str:
    """The life label that fits the live figures of a row by phase, given what it held at the high-water copy."""
    settled = figures["settled"]
    # What the page holds while nothing happens.
    steady = figures.get("idle", settled)

    def dropped(earlier: Group, later: Group) -> bool:
        error = standard_error(earlier.variance + later.variance)
        return earlier.bytes > 0 and later.bytes <= 0.5 * earlier.bytes and earlier.bytes - later.bytes > 3 * error

    def rose(earlier: Group, later: Group) -> bool:
        error = standard_error(earlier.variance + later.variance)
        return later.bytes >= 1.2 * earlier.bytes and later.bytes - earlier.bytes > 3 * error

    held = max(settled.bytes, steady.bytes)
    label = ""
    if high_water >= MIB and held < 0.2 * high_water:
        label = "transient"
    elif "idle" in figures and dropped(settled, figures["idle"]):
        label = "idle-released"
    elif "floor" in figures and dropped(steady, figures["floor"]):
        label = "collectable"
    elif "floor" in figures and "after-leave" in figures and dropped(figures["floor"], figures["after-leave"]):
        label = "page-lifetime"
    elif "after-leave" in figures and held > 0 and figures["after-leave"].bytes >= 0.5 * held:
        label = "survives-page"
    if any(phase in figures and rose(settled, figures[phase]) for phase in ("idle", "interacted")):
        label = f"{label}+grows" if label else "grows"
    return label


def sampled_phases(database: sqlite3.Connection) -> set[str]:
    return {phase for (phase,) in database.execute("select distinct phase from allocation_rows")}


def print_life_rules() -> None:
    print(LIFE_TEXT)
    for name, rule in LIFE_RULES:
        print(f"  - {name}: {rule}")


def run_label(path: Path) -> str:
    return path.resolve().name


def grouping(by: str, path_depth: int) -> Callable[[SampleRow], list[str]]:
    """What the rows of a table group on: the same key in every phase and run."""

    def key_of(row: SampleRow) -> list[str]:
        label = row_label(row)
        if by == "thread":
            return [thread_family(row.thread) if row.kind() != "rest" else "[rows that the snapshot left out]"]
        if by == "area":
            return [area_of(row)]
        if by == "kind":
            return [kind_of(row)]
        if label is not None:
            return [label]
        if by == "site":
            return [site_label(row)]
        if by == "path":
            return [path_label(row, path_depth)]
        if by == "frame":
            return sorted({frame.name() for frame in row.frames})
        if by == "module":
            frame = site_of(row)
            return [os.path.basename(frame.module) if frame else "?"]
        raise SystemExit(f"Unknown grouping {by}")

    return key_of


def filtered_rows(rows: list[SampleRow], arguments: argparse.Namespace) -> list[SampleRow]:
    if arguments.filter:
        rows = [
            row
            for row in rows
            if any(arguments.filter in frame.function or arguments.filter in frame.path for frame in row.frames)
        ]
    if arguments.area:
        rows = [row for row in rows if area_of(row) == arguments.area]
    if arguments.kind:
        rows = [row for row in rows if kind_of(row) == arguments.kind]
    return rows


def last_phase_of_process(
    database: sqlite3.Connection, rows_by_phase: dict[str, list[SampleRow]], process: str, phase: str
) -> str:
    """The last phase with samples of the same process as at a phase. A renderer that replaced the one at that phase
    has the same name, but not its figures."""
    pids = dict(database.execute("select phase, pid from processes where key = ?", (process,)).fetchall())
    for later in reversed(phases_of(database)):
        if pids.get(later) == pids.get(phase) and any(row.process == process for row in rows_by_phase.get(later, [])):
            return later
    return phase


def high_water_rows(
    database: sqlite3.Connection, rows_by_phase: dict[str, list[SampleRow]], phase: str
) -> tuple[list[SampleRow], dict[str, str]]:
    """The rows of the last snapshot of each process of a phase, whose peak figures are the latest high-water copy."""
    rows: list[SampleRow] = []
    lasts: dict[str, str] = {}
    for process in sorted({row.process for row in rows_by_phase.get(phase, [])}, key=role_rank):
        lasts[process] = last_phase_of_process(database, rows_by_phase, process, phase)
        rows += [row for row in rows_by_phase[lasts[process]] if row.process == process]
    return rows, lasts


def high_water_note(database: sqlite3.Connection, process: str, phase: str) -> Optional[str]:
    """When the high-water copy of a process was taken, and how far it is from the highest live total seen."""
    facts = dict(
        database.execute(
            "select key, value from process_facts where phase = ? and process = ? and key like 'allocations.%'",
            (phase, process),
        ).fetchall()
    )
    copy_ns = facts.get("allocations.high_water_ns")
    if not copy_ns:
        return None
    copied = facts.get("allocations.high_water_bytes", 0)
    highest = facts.get("allocations.maximum_live_bytes", copied)
    times = database.execute("select phase, requested_ns from phases order by ordinal").fetchall()
    before = [(name, requested) for name, requested in times if requested <= copy_ns]
    where = f"{(copy_ns - before[-1][1]) / 1e9:.1f} s after {before[-1][0]}" if before else "before baseline"
    above = f"{100 * (highest - copied) / copied:.0f} %" if copied else "-"
    return (
        f"{process}: copy taken {where} (+{(copy_ns - times[0][1]) / 1e9:.1f} s), at {mib(copied)} MiB sampled live; "
        f"the highest sampled live total seen, as of {phase}, was {mib(highest)} MiB, {above} above the copy"
    )


def ranked_table(
    keys: list[str],
    columns: list[tuple[str, dict[str, Group]]],
    detail: Optional[dict[str, Group]],
    total: float,
    extra: list[tuple[str, dict[str, str]]],
    label: str,
) -> list[str]:
    """A table of the bytes of each key in each column, then the count, average, share and standard error of the
    detail column, then the extra columns, then the key."""
    rows = []
    for key in keys:
        row = [mib(groups[key].bytes) if key in groups else "-" for _, groups in columns]
        if detail is not None:
            group = detail.get(key, Group())
            average = group.bytes / group.count if group.count else 0
            row += [
                f"{group.count:.0f}",
                format_size(average),
                f"{100 * group.bytes / total:.1f}%" if total else "-",
                mib(standard_error(group.variance)),
                "*" if group.samples < 5 else "",
            ]
        row += [values.get(key, "") for _, values in extra]
        rows.append(row + [key])
    headers = [name for name, _ in columns]
    if detail is not None:
        headers += ["count", "average", "share", "SE", "<5"]
    headers += [name for name, _ in extra]
    # NB: The label column goes last, unpadded, since a label can be long.
    numbers = format_table(headers, [row[:-1] for row in rows], 0)
    width = max(len(line) for line in numbers)
    return [f"{line.ljust(width)}  {key}" for line, key in zip(numbers, [label] + keys)]


def command_stacks(arguments: argparse.Namespace) -> None:
    runs = [open_run(run) for run in arguments.runs]
    metric = arguments.metric
    by = arguments.by
    key_of = grouping(by, arguments.path_depth)
    who = arguments.process or "all processes"
    explanation = "SE is the standard error of the estimate; <5 marks rows behind fewer than 5 samples."

    if len(runs) > 1:
        if by == "stack":
            raise SystemExit("--by stack takes one run")
        run_phases = [phases_of(database) for _, database in runs]
        phase = arguments.phase or ("idle" if all("idle" in phases for phases in run_phases) else "settled")
        frames_cache: dict[int, dict[int, list[Frame]]] = {}
        columns: list[tuple[str, dict[str, Group]]] = []
        all_rows: list[SampleRow] = []
        totals = []
        for (path, database), phases in zip(runs, run_phases):
            if phase not in phases:
                raise SystemExit(f"{path} has no phase {phase}")
            frames_cache[id(database)] = load_frames(database)
            rows = filtered_rows(
                load_sample_rows(database, phase, arguments.process, frames_cache[id(database)]), arguments
            )
            all_rows += rows
            columns.append((run_label(path), group_rows(rows, metric, key_of)))
            totals.append(f"{run_label(path)} {mib(sum(row.figures[metric][0] for row in rows))}")
        sums: dict[str, float] = {}
        for _, groups in columns:
            for key, group in groups.items():
                sums[key] = sums.get(key, 0) + group.bytes
        ranked = sorted(
            (key for key in sums if any(key in groups for _, groups in columns)), key=lambda key: -sums[key]
        )
        print(
            f"Allocation samples of {who} at {phase} in {len(runs)} runs: {metric} usable bytes in MiB, one column per run, "
            f"rows sorted by their sum. Totals: {', '.join(totals)}."
        )
        extra = [("sum", {key: mib(sums[key]) for key in ranked})]
        if by in ("site", "path"):
            kinds = kinds_by_key(all_rows, metric, key_of)
            extra.append(("kind", {key: main_kind(kinds.get(key, {})) for key in ranked}))
        print("\n".join(ranked_table(ranked[: arguments.top], columns, None, 0, extra, by)))
        if len(ranked) > arguments.top:
            print(f"({len(ranked) - arguments.top} more)")
        print_grouping_notes(by, arguments, all_rows, metric)
        return

    path, database = runs[0]
    phases = phases_of(database)
    phase = arguments.phase or default_phase(phases)
    if phase not in phases:
        raise SystemExit(f"No phase {phase}; the run has {', '.join(phases)}")
    frames = load_frames(database)
    rows_by_phase = {
        name: filtered_rows(load_sample_rows(database, name, arguments.process, frames), arguments) for name in phases
    }
    rows = rows_by_phase[phase]
    if not load_sample_rows(database, phase, arguments.process, frames):
        raise SystemExit(
            f"No allocation samples at {phase}" + (f" for {arguments.process}" if arguments.process else "")
        )
    total = sum(row.figures[metric][0] for row in load_sample_rows(database, phase, arguments.process, frames))
    filtered = sum(row.figures[metric][0] for row in rows)
    selection = ""
    if arguments.filter or arguments.area or arguments.kind:
        selection = f", {mib(filtered)} MiB of them on the stacks that the filters keep"
    if by == "stack":
        print(f"Allocation samples of {who} at {phase}: {metric} usable bytes, {mib(total)} MiB in all{selection}.")
        print_stacks(rows, metric, total, arguments.top, arguments.depth)
        return

    shown = arguments.phases.split(",") if arguments.phases else [name for name in phases if name != "baseline"]
    unknown = [name for name in shown if name not in phases]
    if unknown:
        raise SystemExit(f"No phase {', '.join(unknown)}; the run has {', '.join(phases)}")
    if phase not in shown:
        shown.append(phase)
    groups_by_phase = {name: group_rows(rows_by_phase[name], metric, key_of) for name in shown}
    detail = groups_by_phase[phase]
    ranked = sorted(detail, key=lambda key: -detail[key].bytes)
    ranked = [key for key in ranked if detail[key].samples or detail[key].bytes]
    columns = [(name + ("^" if name == phase else ""), groups_by_phase[name]) for name in shown]
    extra: list[tuple[str, dict[str, str]]] = []
    notes = []
    if metric == "live":
        peak_rows, lasts = high_water_rows(database, rows_by_phase, phase)
        peaks = group_rows(peak_rows, "peak", key_of)
        extra.append(("high-water", {key: mib(peaks[key].bytes) if key in peaks else "-" for key in ranked}))
        for process in lasts:
            note = high_water_note(database, process, lasts[process])
            if note is not None and (
                arguments.process or sum(row.figures["peak"][0] for row in peak_rows if row.process == process) >= MIB
            ):
                notes.append(note)
    if metric == "peak":
        for process in sorted({row.process for row in rows}, key=role_rank):
            note = high_water_note(database, process, phase)
            if note is not None:
                notes.append(note)
    if by in ("site", "path"):
        kinds = kinds_by_key(rows, metric, key_of)
        extra.append(("kind", {key: main_kind(kinds.get(key, {})) for key in ranked}))
    peak_rows, _ = high_water_rows(database, rows_by_phase, "settled" if "settled" in phases else phase)
    lives = life_labels(sampled_phases(database), rows_by_phase, peak_rows, key_of)
    if arguments.life:
        if arguments.life not in [name for name, _ in LIFE_RULES]:
            raise SystemExit(f"No life label {arguments.life}; see explain life")
        ranked = [key for key in ranked if arguments.life in lives.get(key, "").split("+")]
    extra.append(("life", {key: lives.get(key, "") for key in ranked}))
    totals = ", ".join(f"{name} {mib(sum(row.figures[metric][0] for row in rows_by_phase[name]))}" for name in shown)
    print(
        f"Allocation samples of {who}: {metric} usable bytes in MiB, {mib(total)} MiB in all at {phase}{selection}. "
        f"Rows are sorted by {phase} (^); count, average, share and SE are those of {phase}; - marks a row without "
        f"samples in a column. {explanation} "
        f"Totals: {totals}."
    )
    print("\n".join(ranked_table(ranked[: arguments.top], columns, detail, total, extra, by)))
    if len(ranked) > arguments.top:
        rest = "" if by == "frame" else f", {mib(sum(detail[key].bytes for key in ranked[arguments.top :]))} MiB"
        print(f"({len(ranked) - arguments.top} more{rest})")
    if notes:
        title = "high-water is" if metric == "live" else "The peak figures are"
        print(
            f"\n{title} the copy of the live figures taken when the sampled live total of a process last passed "
            "its high-water mark by 4 % and 256 KiB (at most four copies a second), as of its last snapshot:"
        )
        for note in notes:
            print(f"  - {note}")
    print()
    print_life_rules()
    print_grouping_notes(by, arguments, rows, metric)


def print_stacks(rows: list[SampleRow], metric: str, total: float, top: int, depth: int) -> None:
    ranked = sorted(rows, key=lambda row: -row.figures[metric][0])[:top]
    for row in ranked:
        figures = row.figures[metric]
        average = figures[0] / figures[1] if figures[1] else 0
        print(
            f"\n{mib(figures[0])} MiB, {figures[1]:.0f} allocations of {format_size(average)}, "
            f"{100 * figures[0] / total:.1f}%, SE {mib(standard_error(figures[3]))} MiB"
            f"{' (fewer than 5 samples)' if figures[2] < 5 else ''}; {row.process}, thread {row.thread or '?'}, "
            f"{row.partition or '?'} partition, area {area_of(row)}, kind {kind_of(row)}"
        )
        label = row_label(row)
        if label is not None:
            print(f"    {label}")
            continue
        for frame in row.frames[:depth]:
            marker = " " if is_plumbing(frame) else ">"
            print(f"  {marker} {frame.name()}  {frame.location()}")
        if len(row.frames) > depth:
            print(f"    ({len(row.frames) - depth} more frames)")


def print_grouping_notes(by: str, arguments: argparse.Namespace, rows: list[SampleRow], metric: str) -> None:
    if by in ("site", "path"):
        print(
            "\nkind is the kind of most of the bytes of the row (see --by kind), with + when other kinds hold more than a "
            "quarter of them."
        )
    if by == "kind":
        print_kind_rules()
    if by == "path":
        print(
            f"\nA path is the namespace or module of the site, cut to {arguments.path_depth} components (--path-depth); "
            "the site of <A as B>::f has the path of A. A site outside any namespace has the directory of its file, "
            "or its own name where its file is not known."
        )
    if by in ("site", "path"):
        print("\nA site is the first frame above these, which allocate for their callers:")
        for _, explanation in PLUMBING:
            print(f"  - {explanation}")
    if by == "area":
        others = group_rows([row for row in rows if area_of(row) == "other"], metric, lambda row: [site_label(row)])
        if any(group.bytes for group in others.values()):
            print("\nThe largest sites in other:")
            print("\n".join(group_table(others, sum(row.figures[metric][0] for row in rows), 5, "site")))
        print("\nA stack gets the area of its first frame above the plumbing that one of these rules matches:")
        for name, explanation, _, _ in AREAS:
            print(f"  - {name}: {explanation}")
        for name, explanation in OTHER_AREAS.items():
            print(f"  - {name}: {explanation}")


def print_kind_rules() -> None:
    print(
        "\nThe kind of a stack comes from the plumbing frames between the allocator and the site: the innermost one "
        "that a rule matches decides. A stack without such a frame has the kind of its heap partition (String: string, "
        "ArrayBuffer and Buffer: byte-buffer, Layout: boxed-object), or unknown."
    )
    for name, explanation, _, _ in KINDS:
        print(f"  - {name}: {explanation}")
    for name, explanation in OTHER_KINDS.items():
        print(f"  - {name}: {explanation}")


SCHEMA = """
create table facts (key text primary key, value text);
create table phases (phase text primary key, ordinal integer, floor integer, requested_ns integer,
    answered_ns integer, read_ns integer, missing text);
create table processes (phase text, key text, pid integer, exe text, role text);
create table nodes (phase text, path text, depth integer, leaf integer, bytes real, count integer, unit text,
    attributes text, primary key (phase, path));
create table checks (phase text, process text, name text, detail text);
create table phase_totals (phase text, charged real, pss real);
create table documents (phase text, process text, document_id text, url text, elements integer,
    styled_elements integer, layout_nodes integer, slots integer, live_rows integer, style_bytes real,
    layout_bytes real);
create table process_facts (phase text, process text, key text, value real);
create table vmas (phase text, process text, start text, end text, perms text, name text, inode integer,
    pss real, bucket text);
create table footprints (time_ns integer, role text, pid integer, pss integer, rss integer, pss_anon integer,
    lazy_free integer, poll integer);
create table reports (phase text, process text, reporter text, owner text, bytes real, count integer, unit text);
create table thread_heaps (phase text, process text, thread text, family text, exited integer, age_s real,
    committed real, free real);
create table allocation_frames (frame integer primary key, module text, address integer, unique (module, address));
create table allocation_symbols (module text, address integer, frames text, primary key (module, address));
create table allocation_stacks (phase text, process text, stack integer, frames text, primary key (phase, process, stack));
create table allocation_rows (phase text, process text, stack integer, thread text, partition text,
    live_bytes real, live_count real, live_samples integer, live_variance real,
    cumulative_bytes real, cumulative_count real, cumulative_samples integer, cumulative_variance real,
    peak_bytes real, peak_count real, peak_samples integer, peak_variance real);
"""


def flatten_numbers(prefix: str, value: Any, out: list[tuple[str, float]]) -> None:
    if isinstance(value, bool):
        return
    if isinstance(value, (int, float)):
        out.append((prefix, float(value)))
    elif isinstance(value, dict):
        for key, inner in value.items():
            flatten_numbers(f"{prefix}.{key}" if prefix else key, inner, out)


def build_database(directory: Path) -> None:
    database_path = directory / "atlas.sqlite"
    symbols: list[tuple[str, int, str]] = []
    if database_path.exists():
        # NB: Resolving symbols takes a while, so a rebuild keeps what an earlier build resolved.
        try:
            previous = sqlite3.connect(database_path)
            symbols = previous.execute("select module, address, frames from allocation_symbols").fetchall()
            previous.close()
        except sqlite3.Error:
            symbols = []
        database_path.unlink()
    database = sqlite3.connect(database_path)
    database.executescript(SCHEMA)
    database.executemany("insert into allocation_symbols values (?, ?, ?)", symbols)
    frame_ids: dict[tuple[str, int], int] = {}
    facts = json.loads((directory / "facts.json").read_text())

    logs = StatsLogs(directory / "stats")
    logs.poll()
    captures = []
    for phase in PHASES:
        capture_path = directory / "raw" / phase / "capture.json"
        if capture_path.exists():
            captures.append(json.loads(capture_path.read_text()))
    # NB: The allocation samples of every phase come first, so that their symbols resolve in one batch per module and
    #     the trees can have their areas.
    for capture in captures:
        phase_dir = directory / "raw" / capture["phase"]
        keys = assign_keys(capture, logs)
        snapshots = json.loads((phase_dir / "snapshots.json").read_text())
        for process in capture["processes"]:
            key = keys[process["pid"]]
            allocations = snapshots.get(str(process["pid"]), {}).get("data", {}).get("allocations")
            if not allocations or key.startswith("driver"):
                continue
            vmas = parse_smaps((phase_dir / str(process["pid"]) / "smaps").read_text())
            store_allocation_samples(database, capture["phase"], key, allocations, vmas, frame_ids)
    resolve_allocation_symbols(database)
    frames = load_frames(database)

    roles: dict[int, str] = {}
    kernel_names_mappings = False
    for ordinal, capture in enumerate(captures):
        phase = capture["phase"]
        phase_dir = directory / "raw" / phase
        keys = assign_keys(capture, logs)
        for process in capture["processes"]:
            key = keys[process["pid"]]
            roles[process["pid"]] = key.partition(".")[0]
            database.execute(
                "insert into processes values (?, ?, ?, ?, ?)",
                (phase, key, process["pid"], process["exe"], roles[process["pid"]]),
            )
        snapshots = json.loads((phase_dir / "snapshots.json").read_text())
        areas = sampled_areas(load_sample_rows(database, phase, None, frames))
        views, leaves, checks = build_phase(phase, capture, snapshots, keys, phase_dir, areas)
        browser_pss_total = 0.0
        database.execute(
            "insert into phases values (?, ?, ?, ?, ?, ?, ?)",
            (
                phase,
                ordinal,
                int(capture["floor"]),
                capture["requested_ns"],
                capture["answered_ns"],
                capture["read_ns"],
                ",".join(keys.get(pid, str(pid)) for pid in capture["missing"]),
            ),
        )
        nodes: dict[str, dict[str, Any]] = {}
        for path, leaf in leaves.items():
            parts = path.split("/")
            for depth in range(1, len(parts) + 1):
                prefix = "/".join(parts[:depth])
                node = nodes.setdefault(prefix, {"bytes": 0.0, "count": None, "unit": "", "leaf": 0, "attributes": {}})
                node["bytes"] += leaf["bytes"]
            node = nodes[path]
            node.update(leaf=1, count=leaf["count"], unit=leaf["unit"], attributes=leaf["attributes"])
        for path, node in nodes.items():
            database.execute(
                "insert into nodes values (?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    phase,
                    path,
                    path.count("/"),
                    node["leaf"],
                    node["bytes"],
                    node["count"],
                    node["unit"],
                    json.dumps(node["attributes"]) if node["attributes"] else None,
                ),
            )
        for check in checks:
            database.execute("insert into checks values (?, ?, ?, ?)", check)

        for view in views:
            kernel_names_mappings = kernel_names_mappings or any(vma.name.startswith("[anon:") for vma in view.vmas)
            # NB: The leaves must add up to what the buckets charge. Across processes, the charges must add up to the
            #     Pss of the mappings, with each shared file once and GPU memory, which is computed here from them.
            total = sum(bucket.pss for bucket in view.buckets.values())
            pss_total = sum(vma.fields.get("Pss", 0) for vma in view.vmas if not vma.name.startswith("/memfd:"))
            pss_total += view.status.get("VmPTE", 0)
            pss_total += sum(
                bucket.pss
                for name, bucket in view.buckets.items()
                if (name.startswith("shared/") and name != "shared/system-v-or-posix") or name == "gpu/drm"
            )
            browser_pss_total += pss_total
            leaf_total = nodes.get(view.key, {"bytes": 0})["bytes"]
            facts_rows: list[tuple[str, float]] = [
                ("os_total", total),
                ("pss_total", pss_total),
                ("leaf_total", leaf_total),
                ("rollup_pss", view.rollup.get("Pss", 0)),
                ("rollup_swap", view.rollup.get("Swap", 0)),
                ("threads", view.status.get("Threads", 0)),
                ("split_vmas", view.split_vmas),
                ("classified_mimalloc", view.buckets.get("mimalloc", Bucket()).pss),
                ("classified_glibc_malloc", view.buckets.get("glibc-malloc", Bucket()).pss),
            ]
            if view.snapshot is not None:
                mimalloc_rows: list[tuple[str, float]] = []
                flatten_numbers("mimalloc", view.snapshot.get("data", {}).get("mimalloc", {}), mimalloc_rows)
                facts_rows += [(key, value) for key, value in mimalloc_rows if ".arenas" not in key]
                for key in ("malloc", "skia", "caches", "workers", "threads", "duration_ns", "allocations"):
                    value = view.snapshot.get("data", {}).get(key)
                    if value is not None:
                        flatten_numbers(key, value, facts_rows)
                gc = view.snapshot.get("data", {}).get("gc")
                if gc:
                    for key in ("block_bytes", "live_bytes", "compaction_recoverable_bytes"):
                        if key in gc:
                            facts_rows.append(("gc." + key, gc[key]))
                for document in view.snapshot.get("data", {}).get("documents", []):
                    style = document.get("style", {})
                    layout = document.get("layout", {})
                    database.execute(
                        "insert into documents values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                        (
                            phase,
                            view.key,
                            document.get("id"),
                            document.get("url"),
                            style.get("elements"),
                            style.get("styledElements"),
                            layout.get("layoutNodes"),
                            layout.get("slots"),
                            layout.get("liveRows"),
                            sum(style.get("owners", {}).values()),
                            sum(layout.get("owners", {}).values()),
                        ),
                    )
            for key, value in facts_rows:
                database.execute("insert into process_facts values (?, ?, ?, ?)", (phase, view.key, key, value))
            for child in reporter_children(view):
                reporter, _, owner = child.name.partition("/")
                database.execute(
                    "insert into reports values (?, ?, ?, ?, ?, ?, ?)",
                    (phase, view.key, reporter, owner, child.bytes, child.count, child.unit),
                )
            for report in thread_heap_reports(view):
                database.execute(
                    "insert into thread_heaps values (?, ?, ?, ?, ?, ?, ?, ?)",
                    (
                        phase,
                        view.key,
                        report["thread"],
                        report["family"],
                        int(report["exited"]),
                        report["age"],
                        report["committed"],
                        report["free"],
                    ),
                )
            if abs(total - leaf_total) > 4096:
                database.execute(
                    "insert into checks values (?, ?, ?, ?)",
                    (phase, view.key, "leaves differ from total", f"{mib(leaf_total)} vs {mib(total)} MiB"),
                )
            database.executemany(
                "insert into vmas values (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                [(phase, view.key, *row) for row in view.vma_rows],
            )
        charged_total = sum(nodes.get(view.key, {"bytes": 0})["bytes"] for view in views)
        database.execute("insert into phase_totals values (?, ?, ?)", (phase, charged_total, browser_pss_total))

    facts["kernel_names_anonymous_mappings"] = kernel_names_mappings
    for key, value in facts.items():
        database.execute("insert into facts values (?, ?)", (key, json.dumps(value)))

    footprints_path = directory / "footprints.json"
    if footprints_path.exists():
        rows = json.loads(footprints_path.read_text())
        database.executemany(
            "insert into footprints values (?, ?, ?, ?, ?, ?, ?, ?)",
            [
                (
                    row[0],
                    roles.get(row[1], ROLES.get(row[2], row[2])),
                    row[1],
                    *row[3:7],
                    row[7] if len(row) > 7 else row[0] // 200_000_000,
                )
                for row in rows
            ],
        )
    database.commit()
    database.close()


# ---------------------------------------------------------------------------------------------------------------------
# Reading the database


def open_run(run: str) -> tuple[Path, sqlite3.Connection]:
    path = Path(run).expanduser()
    if not path.exists() and (DEFAULT_RUNS_DIR / run).exists():
        path = DEFAULT_RUNS_DIR / run
    database_path = path / "atlas.sqlite"
    if not database_path.exists():
        raise SystemExit(f"No atlas.sqlite in {path}")
    return path, sqlite3.connect(database_path)


def phases_of(database: sqlite3.Connection) -> list[str]:
    return [row[0] for row in database.execute("select phase from phases order by ordinal")]


def default_phase(phases: list[str]) -> str:
    """The phase that the figures come from unless a command is told otherwise: idle where the run has it, since some
    memory waits for the engine's own timers, else settled."""
    for phase in ("idle", "settled"):
        if phase in phases:
            return phase
    return phases[-1]


def node_bytes(database: sqlite3.Connection, phase: str) -> dict[str, float]:
    return {path: value for path, value in database.execute("select path, bytes from nodes where phase = ?", (phase,))}


def format_table(headers: list[str], rows: list[list[str]], right_aligned_from: int = 1) -> list[str]:
    widths = [len(header) for header in headers]
    for row in rows:
        for index, cell in enumerate(row):
            widths[index] = max(widths[index], len(cell))
    lines = []
    for row in [headers] + rows:
        cells = []
        for index, cell in enumerate(row):
            cells.append(cell.rjust(widths[index]) if index >= right_aligned_from else cell.ljust(widths[index]))
        lines.append("  ".join(cells).rstrip())
    return lines


def browser_total(values: dict[str, float]) -> float:
    return sum(value for path, value in values.items() if "/" not in path)


def summary_lines(directory: Path, database: sqlite3.Connection) -> list[str]:
    facts = {key: json.loads(value) for key, value in database.execute("select key, value from facts")}
    phases = phases_of(database)
    by_phase = {phase: node_bytes(database, phase) for phase in phases}
    baseline = by_phase.get("baseline", {})
    focus = default_phase(phases)
    lines = [f"# Memory atlas: {facts.get('url')}", ""]

    lines += ["## 1. Run", ""]
    lines.append(f"- URL: {facts.get('url')} (final: {facts.get('final_url', '?')})")
    lines.append(f"- Commit: {facts.get('commit')} on {facts.get('branch')}; binary built {facts.get('binary_time')}")
    lines.append(f"- Viewport: asked {facts.get('viewport')}, inner size {facts.get('inner_size', '?')}")
    lines.append(f"- Started {facts.get('started_utc')}, finished {facts.get('finished_utc')}; run {directory}")
    first = None
    phase_texts = []
    for phase, requested, answered in database.execute("select phase, requested_ns, answered_ns from phases"):
        first = first if first is not None else requested
        phase_texts.append(f"{phase} +{(requested - first) / 1e9:.1f} s ({(answered - requested) / 1e9:.1f} s)")
    lines.append("- Phases (start, snapshot wait): " + ", ".join(phase_texts))
    idle_text = ""
    if "idle" in phases:
        idle_text = (
            f", idle {facts.get('idle_seconds')} s after loaded (nothing forced; the figures below are from idle)"
        )
    lines.append(f"- Settle time: {facts.get('settle_seconds')} s{idle_text}")
    lines.append(
        "- Kernel names anonymous mappings: "
        + ("yes" if facts.get("kernel_names_anonymous_mappings") else "no (classified by reported ranges and shape)")
    )
    timeouts = facts.get("timeouts") or []
    lines.append("- Timeouts and errors: " + ("; ".join(timeouts) if timeouts else "none"))
    quiet = facts.get("quiet") or {}
    if quiet:
        lines.append("- Waits ended by: " + "; ".join(f"{phase}: {rule}" for phase, rule in quiet.items()))
    documents = database.execute(
        "select process, url, elements, layout_nodes from documents where phase = ? "
        "order by coalesce(elements, -1) desc, url = 'about:blank', process",
        (focus,),
    ).fetchall()
    for process, url, elements, layout_nodes in documents[:5]:
        if elements is None:
            lines.append(f"- Document at {focus} in {process}: {url} (no render state)")
            continue
        lines.append(f"- Document at {focus} in {process}: {url} ({elements} elements, {layout_nodes} layout nodes)")
    if len(documents) > 5:
        rest = documents[5:]
        blank = sum(1 for document in rest if document[1] == "about:blank")
        lines.append(
            f"- Other documents at {focus}: {len(rest)} ({blank} of them about:blank), "
            f"{sum(document[2] or 0 for document in rest)} elements in all"
        )
    reported = {}
    for process, key, value in database.execute(
        "select process, key, value from process_facts where phase = ? and key in ('gc.block_bytes', 'gc.live_bytes', "
        "'gc.compaction_recoverable_bytes', 'caches.http_memory_cache_bytes', 'workers.agents', 'skia.resource_bytes', "
        "'skia.purgeable_bytes', 'duration_ns')",
        (focus,),
    ):
        reported.setdefault(process, {})[key] = value
    for process in sorted(reported, key=role_rank):
        values = reported[process]
        parts = [
            f"{key} {mib(value)} MiB" if key.endswith("bytes") else f"{key} {value:.0f}"
            for key, value in sorted(values.items())
            if key != "duration_ns"
        ]
        if parts:
            snapshot_time = values.get("duration_ns", 0) / 1e6
            lines.append(
                f"- Reported by {process} at {focus} (snapshot took {snapshot_time:.0f} ms): " + ", ".join(parts)
            )
    lines.append("")

    lines += ["## 2. Checks", ""]
    process_phases = database.execute("select count(*) from process_facts where key = 'os_total'").fetchone()[0]
    mismatches = database.execute("select phase, process, detail from checks where name = 'leaves differ from total'")
    mismatches = mismatches.fetchall()
    lines.append(
        f"- Leaves sum to the OS total: {'ok' if not mismatches else 'FAILED'} in "
        f"{process_phases - len(mismatches)}/{process_phases} process-phases"
    )
    for phase, process, detail in mismatches[:5]:
        lines.append(f"  - FAILED {phase} {process}: {detail}")
    worst = max(
        (abs(charged - pss) / pss if pss else 0, phase, charged, pss)
        for phase, charged, pss in database.execute("select phase, charged, pss from phase_totals")
    )
    lines.append(
        f"- Browser total against the Pss of all mappings (shared files once, zygote pages moved to renderers): "
        f"{'ok' if worst[0] <= 0.01 else 'FAILED'}, largest difference {100 * worst[0]:.2f} % at {worst[1]} "
        f"({mib(worst[2])} vs {mib(worst[3])} MiB)"
    )
    rows = []
    small_processes = 0
    for process, sampled, classified, lazy, variance, samples in database.execute(
        "select a.process, a.value, b.value, coalesce(c.bytes, 0), "
        "(select sum(live_variance) from allocation_rows r where r.phase = a.phase and r.process = a.process), "
        "(select sum(live_samples) from allocation_rows r where r.phase = a.phase and r.process = a.process) "
        "from process_facts a "
        "join process_facts b on a.phase = b.phase and a.process = b.process and b.key = 'classified_mimalloc' "
        "left join nodes c on c.phase = a.phase and c.path = a.process || '/mimalloc/lazy-free' "
        "where a.phase = ? and a.key = 'allocations.live_bytes' order by a.process",
        (focus,),
    ):
        held = classified - lazy
        error = standard_error(variance or 0)
        status = "ok" if sampled <= held + 3 * error + MIB / 10 else "FAILED"
        share = f"{100 * sampled / held:.0f}%" if held > 0 else "-"
        # NB: Small processes get one line together where they pass.
        if held < 5 * MIB and status == "ok":
            small_processes += 1
            continue
        rows.append([process, mib(held), mib(sampled), mib(error), share, str(samples or 0), status])
    if small_processes:
        rows.append([f"({small_processes} more under 5 MiB, ok)", "", "", "", "", "", ""])
    if rows:
        lines.append(
            f"- Sampled live allocations against bytes classified as mimalloc minus lazy-free, at {focus}, MiB "
            "(older allocations, allocator free space and metadata are not sampled):"
        )
        lines += [
            "  " + line
            for line in format_table(["process", "mimalloc", "sampled", "SE", "share", "samples", "check"], rows)
        ]
    else:
        lines.append("- Sampled live allocations: none (sampling was off)")
    reporter_checks = database.execute(
        "select process, detail from checks where phase = ? and name = 'reporter against samples' order by process",
        (focus,),
    ).fetchall()
    if reporter_checks:
        lines.append(
            f"- Reporters against the samples of their area, at {focus}: {len(reporter_checks)} checks in section 7 "
            "and the reports command (a gap is a finding about either)"
        )
    rows = []
    small_processes = 0
    for process, in_use, free, arena, classified in database.execute(
        "select a.process, a.value, b.value, c.value, d.value from process_facts a "
        "join process_facts b on b.phase = a.phase and b.process = a.process and b.key = 'malloc.free' "
        "join process_facts c on c.phase = a.phase and c.process = a.process and c.key = 'malloc.arena' "
        "join process_facts d on d.phase = a.phase and d.process = a.process and d.key = 'classified_glibc_malloc' "
        "where a.phase = ? and a.key = 'malloc.in_use' order by a.process",
        (focus,),
    ):
        mapped = database.execute(
            "select value from process_facts where phase = ? and process = ? and key = 'malloc.mmap'", (focus, process)
        ).fetchone()
        if classified < 5 * MIB:
            small_processes += 1
            continue
        rows.append([process, mib(arena), mib(in_use), mib(free), mib(mapped[0] if mapped else 0), mib(classified)])
    if small_processes:
        rows.append([f"({small_processes} more under 5 MiB)", "", "", "", "", ""])
    lines.append(f"- glibc mallinfo2 against bytes classified as glibc-malloc, at {focus}, MiB:")
    lines += [
        "  " + line for line in format_table(["process", "arena", "in-use", "free", "mmapped", "classified"], rows)
    ]
    rows = []
    for (process,) in database.execute(
        "select distinct key from processes where phase = ? and key not like 'driver%' order by key", (focus,)
    ):
        values = by_phase[focus]
        total = values.get(process)
        if not total:
            continue
        unclaimed = sum(
            value
            for path, value in values.items()
            if path.startswith(process + "/")
            and path.count("/") >= 1
            and (path.endswith("/unattributed") or path == f"{process}/other-anonymous")
            and database.execute("select leaf from nodes where phase = ? and path = ?", (focus, path)).fetchone()[0]
        )
        unclaimed += sum(
            value
            for path, value in values.items()
            if path.startswith(process + "/other-anonymous/")
            and database.execute("select leaf from nodes where phase = ? and path = ?", (focus, path)).fetchone()[0]
        )
        rows.append([process, mib(total), mib(unclaimed), f"{100 * (1 - unclaimed / total):.0f}%"])
    lines.append(f"- Share of each process with a named owner at {focus} (unattributed and other-anonymous excluded):")
    lines += ["  " + line for line in format_table(["process", "total MiB", "unclaimed MiB", "named"], rows)]
    negatives = database.execute(
        "select phase, process, detail from checks where name = 'negative balance' order by phase"
    ).fetchall()
    lines.append(f"- Negative balances (a reporter counts more than is there): {len(negatives) or 'none'}")
    for phase, process, detail in negatives[:8]:
        lines.append(f"  - FAILED {phase} {process}: {detail}")
    others = database.execute(
        "select phase, process, name, detail from checks where name not in ('negative balance', "
        "'leaves differ from total', 'reporter against samples')"
    ).fetchall()
    for phase, process, name, detail in others[:5]:
        lines.append(f"- {name}: {phase} {process}: {detail}")
    missing = [row for row in database.execute("select phase, missing from phases where missing != ''")]
    lines.append(
        "- Snapshots missing: " + ("; ".join(f"{phase}: {who}" for phase, who in missing) if missing else "none")
    )
    lines.append("")

    lines += ["## 3. Processes (MiB)", ""]
    peaks = {
        role: peak
        for role, peak in database.execute(
            "select role, max(total) from (select role, poll, sum(pss) as total from footprints "
            "where role != 'driver' group by role, poll) group by role"
        )
    }
    browser_peak = database.execute(
        "select max(total) from (select poll, sum(pss) as total from footprints where role != 'driver' group by poll)"
    ).fetchone()[0]
    headers = ["process"] + phases + [f"site@{focus}", "peak Pss of role"]
    rows = []
    process_keys = sorted({path for values in by_phase.values() for path in values if "/" not in path}, key=role_rank)
    for process in process_keys + ["browser total"]:
        if process == "browser total":
            values = [browser_total(by_phase[phase]) for phase in phases]
            site = browser_total(by_phase[focus]) - browser_total(baseline)
            peak = browser_peak
        else:
            values = [by_phase[phase].get(process, 0) for phase in phases]
            site = by_phase[focus].get(process, 0) - baseline.get(process, 0)
            peak = peaks.get(process) if "." not in process else None
        rows.append([process] + [mib(value) for value in values] + [mib(site), mib(peak) if peak else "-"])
    lines += format_table(headers, rows)
    lines.append("")
    lines.append(
        "Peak Pss is the largest sum of the Pss of the processes of a role in /proc/<pid>/smaps_rollup, read about five "
        "times a second; unlike the totals it splits shared files and zygote pages as the kernel does and leaves out "
        "GPU memory."
    )
    lines.append("")

    held_rows = []
    for process in sorted({path.partition("/")[0] for path in by_phase[focus]}, key=role_rank):
        process_total = by_phase[focus].get(process, 0)
        figures = [0.0, 0.0, 0.0, 0.0]
        for (path,) in database.execute(
            "select path from nodes where phase = ? and leaf = 1 and path like ?", (focus, process + "/%")
        ):
            value = by_phase[focus].get(path, 0)
            if path.endswith("/lazy-free"):
                figures[0] += value
            elif path.endswith("/allocator-free"):
                figures[1] += value
            elif "/thread-heaps-free" in path:
                figures[2] += value
            elif path.endswith("/cell-slots-free"):
                figures[3] += value
        held = sum(figures)
        if held >= 5 * MIB and process_total > 0:
            held_rows.append(
                [process]
                + [mib(figure) for figure in figures]
                + [mib(held), mib(process_total), f"{100 * held / process_total:.0f}%"]
            )
    if held_rows:
        lines.append(f"Free memory that processes still hold at {focus}, of at least 5 MiB (MiB):")
        lines += format_table(
            [
                "process",
                "lazy-free",
                "allocator-free",
                "thread-heaps-free",
                "cell-slots-free",
                "sum",
                "process",
                "share",
            ],
            held_rows,
        )
        lines.append(
            "lazy-free: pages given back to the kernel that it has not taken yet; allocator-free: free space in the "
            "heaps of the main thread; thread-heaps-free: the same of the other threads; cell-slots-free: unused "
            "slots of GC blocks (see explain)."
        )
        lines.append("")

    lines += [f"## 4. Tree lines of at least 1 % of the browser total at {focus} (MiB)", ""]
    total = browser_total(by_phase[focus])
    columns = [phase for phase in ("loaded", "settled", "floor", "after-leave") if phase in by_phase and phase != focus]
    rows = []
    entries = database.execute(
        "select path, bytes, count, unit, leaf from nodes where phase = ? and bytes >= ? order by path",
        (focus, total / 100),
    ).fetchall()
    for path, value, count, unit, _ in sorted(entries, key=lambda entry: tree_order_key(entry[0], by_phase[focus]))[
        :90
    ]:
        depth = path.count("/")
        name = "  " * depth + path.rpartition("/")[2]
        per_unit = f"{value / count / 1024:.1f} KiB/{unit or 'unit'}" if count else ""
        row = [name, mib(value), mib(value - baseline.get(path, 0))]
        row += [mib(by_phase[phase].get(path, 0)) for phase in columns]
        row += [str(count) if count is not None else "", per_unit]
        rows.append(row)
    tree_table_start = len(lines) + 1
    lines += format_table(["node", focus, "site"] + columns + ["count", "per unit"], rows)
    tree_table_end = len(lines)
    lines.append("")

    lines += allocation_site_lines(database, phases, focus)
    lines += input_section_lines(directory, database, focus)
    lines += reporter_lines(database, focus)

    lines += ["## 8. Lenses", ""]

    by_role = {phase: values_by_role(values) for phase, values in by_phase.items()}

    def leaf_rows(phase: str, predicate: Callable[[str], bool], value_of: Callable[[str], float]) -> list[list[str]]:
        paths = [
            path
            for (path,) in database.execute("select path from nodes where phase = ? and leaf = 1", (phase,))
            if predicate(path)
        ]
        ranked = sorted(paths, key=lambda path: -value_of(path))[:4]
        return [[path, mib(value_of(path))] for path in ranked if value_of(path) >= MIB / 10]

    for title, phase, predicate, value_of in [
        (
            f"Largest allocator free space at {focus}",
            focus,
            lambda path: path.endswith(("/allocator-free", "/cell-slots-free")),
            lambda path: by_phase[focus].get(path, 0),
        ),
        (
            f"Largest lazy-free at {focus}",
            focus,
            lambda path: path.endswith("/lazy-free"),
            lambda path: by_phase[focus].get(path, 0),
        ),
        (
            "Largest still there after leaving (after-leave minus baseline, processes of a role added up)",
            "after-leave",
            lambda path: "." not in path.partition("/")[0],
            lambda path: by_role.get("after-leave", {}).get(path, 0) - by_role.get("baseline", {}).get(path, 0),
        ),
        (
            "Largest settled minus idle (what the engine's own timers and idle collections gave back)",
            "idle",
            lambda path: True,
            lambda path: by_phase.get("settled", {}).get(path, 0) - by_phase.get("idle", {}).get(path, 0),
        ),
        (
            f"Largest {focus} minus floor",
            focus,
            lambda path: True,
            lambda path: by_phase[focus].get(path, 0) - by_phase.get("floor", {}).get(path, 0),
        ),
    ]:
        if phase not in by_phase:
            continue
        lines.append(f"{title} (MiB):")
        lines += ["  " + line for line in format_table(["leaf", "MiB"], leaf_rows(phase, predicate, value_of))]
        lines.append("")
    lines += site_drop_lines(database, "settled", "idle")
    rows = []
    rollups: dict[str, float] = {}
    for process, value in database.execute(
        "select process, value from process_facts where phase = ? and key = 'rollup_pss'", (focus,)
    ):
        role = process.partition(".")[0]
        rollups[role] = rollups.get(role, 0) + value
    for role in sorted(rollups, key=role_rank):
        peak = peaks.get(role)
        if peak:
            rows.append([role, mib(peak), mib(rollups[role]), mib(peak - rollups[role])])
    lines.append(f"Peak Pss over Pss at {focus}, by role (MiB):")
    lines += ["  " + line for line in format_table(["role", "peak", focus, "difference"], rows)]
    lines += churn_lens_lines(database, focus)

    # NB: The summary stays within its line limit by leaving out the smallest lines of the tree section.
    # NB: The tree section keeps at least its first 16 lines; past that, the last lines go.
    excess = len(lines) - SUMMARY_LINE_LIMIT
    cut = min(excess + 1, tree_table_end - tree_table_start - 16)
    if excess > 0 and cut > 1:
        lines[tree_table_end - cut : tree_table_end] = [f"({cut} more tree lines; see the tree command)"]
    if len(lines) > SUMMARY_LINE_LIMIT:
        rest = len(lines) - SUMMARY_LINE_LIMIT + 1
        lines = lines[: SUMMARY_LINE_LIMIT - 1] + [f"({rest} more lines past the limit of the summary)"]
    return lines


def site_groups(rows: list[SampleRow], metric: str) -> dict[str, tuple[Group, dict[str, float]]]:
    """The figures of each site, with the bytes of each area among its stacks."""
    result: dict[str, tuple[Group, dict[str, float]]] = {}
    for row in rows:
        group, areas = result.setdefault(site_label(row), (Group(), {}))
        figures = row.figures[metric]
        group.add(figures)
        area = area_of(row)
        areas[area] = areas.get(area, 0) + figures[0]
    return result


def allocation_site_lines(database: sqlite3.Connection, phases: list[str], focus: str) -> list[str]:
    lines = [f"## 5. Sampled allocations of processes with at least 20 MiB of sampled live bytes at {focus}", ""]
    frames = load_frames(database)
    rows_by_phase = {phase: load_sample_rows(database, phase, None, frames) for phase in phases}
    focus_rows = rows_by_phase.get(focus, [])
    processes = sorted({row.process for row in focus_rows}, key=role_rank)
    available = sampled_phases(database)
    columns = [phase for phase in ("settled", "idle", "floor", "after-leave") if phase in rows_by_phase]
    shown = False
    for process in processes:
        own_by_phase = {phase: [row for row in rows if row.process == process] for phase, rows in rows_by_phase.items()}
        own = own_by_phase[focus]
        total = sum(row.figures["live"][0] for row in own)
        if total < 20 * MIB:
            continue
        shown = True
        last_phase = last_phase_of_process(database, rows_by_phase, process, focus)
        peak_rows = own_by_phase[last_phase]
        lines.append(f"{process}: {mib(total)} MiB sampled live at {focus}.")

        def site_key(row: SampleRow) -> list[str]:
            return [site_label(row)]

        def path_key(row: SampleRow) -> list[str]:
            return [path_label(row, 3)]

        for title, label, key_of, count in (("Paths (depth 3)", "path", path_key, 6), ("Sites", "site", site_key, 10)):
            groups = {phase: group_rows(own_by_phase[phase], "live", key_of) for phase in columns}
            focus_groups = group_rows(own, "live", key_of)
            peaks = group_rows(peak_rows, "peak", key_of)
            kinds = kinds_by_key(own, "live", key_of)
            lives = life_labels(available, own_by_phase, peak_rows, key_of)
            ranked = sorted(focus_groups, key=lambda key: -focus_groups[key].bytes)[:count]
            table = [
                [mib(groups[phase][key].bytes) if key in groups[phase] else "-" for phase in columns]
                + [
                    mib(standard_error(focus_groups[key].variance)) + ("*" if focus_groups[key].samples < 5 else ""),
                    mib(peaks[key].bytes) if key in peaks else "-",
                    main_kind(kinds.get(key, {})),
                    lives.get(key, ""),
                ]
                for key in ranked
            ]
            # NB: The label column goes last, unpadded, since a label can be long.
            numbers = format_table(columns + ["SE", "high-water", "kind", "life"], table, 0)
            width = max(len(line) for line in numbers)
            lines.append(f"{title}, MiB:")
            lines += [f"  {line.ljust(width)}  {key}" for line, key in zip(numbers, [label] + ranked)]
        by_kind = group_rows(own, "live", lambda row: [kind_of(row)])
        ranked_kinds = sorted(by_kind, key=lambda key: -by_kind[key].bytes)
        lines.append(
            "Kinds, MiB: "
            + ", ".join(
                f"{kind} {mib(by_kind[kind].bytes)}" for kind in ranked_kinds if by_kind[kind].bytes >= MIB / 10
            )
        )
        lines.append("")
    if not shown:
        lines += ["None.", ""]
    else:
        lines.append(
            f"SE is the standard error of the {focus} figure (* behind fewer than 5 samples). high-water is the copy "
            "taken at the highest sampled live total, as of the last snapshot of the same process; a renderer that "
            "replaced the measured one keeps its name in the later columns. kind: see explain kind; life: see explain "
            "life; stacks --by site|path|kind prints the rest."
        )
        lines.append("")
    return lines


def per_unit(value: float, count: float) -> str:
    return format_size(value / count) if count else "-"


def input_section_lines(directory: Path, database: sqlite3.Connection, focus: str) -> list[str]:
    """What the documents of each renderer are made of, and the memory figures of the renderer per unit of them."""
    lines = [f"## 6. Inputs at {focus} (reports prints the largest scripts and images)", ""]
    values = node_bytes(database, focus)
    shown = False
    for (process,) in database.execute(
        "select key from processes where phase = ? and role = 'render' order by key", (focus,)
    ):
        data = snapshot_of(directory, database, focus, process) or {}
        documents = [document for document in document_inputs(data) if document["inputs"].get("elements")]
        if not documents:
            continue
        shown = True
        totals: dict[str, int] = {}
        for document in documents:
            flat: list[tuple[str, float]] = []
            flatten_numbers("", {key: value for key, value in document["inputs"].items()}, flat)
            for key, value in flat:
                totals[key] = totals.get(key, 0) + int(value)
        cells: dict[str, int] = {}
        for allocator in data.get("gc", {}).get("allocators", []):
            for name, entry in allocator.get("classes", {}).items():
                cells[name] = cells.get(name, 0) + entry.get("live_cells", 0)
        names = ", ".join(document.get("url", "?")[:80] for document in documents[:2])
        more = f" and {len(documents) - 2} more" if len(documents) > 2 else ""
        plural = "s" if len(documents) != 1 else ""
        lines.append(f"- {process}, {len(documents)} document{plural} ({names}{more}):")
        summed = {
            "elements": totals.get("elements", 0),
            "text_nodes": totals.get("text_nodes", 0),
            "text_code_units": totals.get("text_code_units", 0),
            "attributes": totals.get("attributes", 0),
            "shadow_roots": totals.get("shadow_roots", 0),
            "style_sheets": {
                key.removeprefix("style_sheets."): value
                for key, value in totals.items()
                if key.startswith("style_sheets.")
            },
            "scripts": {
                key.removeprefix("scripts."): value for key, value in totals.items() if key.startswith("scripts.")
            },
            "images": {
                key.removeprefix("images."): value for key, value in totals.items() if key.startswith("images.")
            },
        }
        # NB: A renderer of a few small documents, such as an empty frame, gets one line.
        if summed["elements"] < 100:
            lines[-1] = (
                f"- {process}, {len(documents)} document{plural} ({names}{more}): {summed['elements']} elements, "
                f"{summed['style_sheets'].get('count', 0)} style sheets, {summed['scripts'].get('count', 0)} scripts, "
                f"{summed['images'].get('count', 0)} images"
            )
            continue
        lines += [f"  {line}" for line in input_lines({key: value for key, value in summed.items()})]
        if cells:
            lines.append(
                f"  GC heap (whole process): {cells.get('SharedFunctionInstanceData', 0)} functions, "
                f"{cells.get('Executable', 0)} compiled executables"
            )

        prefix = f"{process}/mimalloc/sampled/"
        area = {
            name: values.get(prefix + name, 0) for name in ("js-code", "style", "layout", "dom-and-html-parser")
        }.get

        elements = summed["elements"]
        lines.append(
            "  Per unit: "
            + "; ".join(
                [
                    f"js-code {per_unit(area('js-code', 0), summed['scripts'].get('text_bytes', 0))} per byte of script text",
                    f"style {per_unit(area('style', 0), summed['style_sheets'].get('rules', 0))} per rule and "
                    f"{per_unit(area('style', 0), elements)} per element",
                    f"layout {per_unit(area('layout', 0), elements)} per element and "
                    f"{per_unit(area('layout', 0), summed['text_code_units'])} per code unit of text",
                    f"DOM {per_unit(area('dom-and-html-parser', 0), elements)} per element",
                ]
            )
        )
    if not shown:
        lines.append("None (this build reports no inputs).")
    else:
        lines.append(
            "The memory figures are the sampled areas of the process (see explain render/mimalloc/sampled/<area>) over the "
            "inputs of all its documents; a page whose documents share a renderer with others shares the figures too."
        )
    lines.append("")
    return lines


def reporter_lines(database: sqlite3.Connection, focus: str) -> list[str]:
    """What the in-process reporters count, which the tree leaves out where the samples cover the same bytes."""
    lines = [f"## 7. Reporters of at least 1 MiB at {focus} (MiB; the reports command lists every owner)", ""]
    totals = database.execute(
        "select process, reporter, sum(bytes), max(count), max(unit) from reports where phase = ? group by process, "
        "reporter order by process, reporter",
        (focus,),
    ).fetchall()
    checks = {
        (process, detail.partition(":")[0]): detail.partition(": ")[2]
        for process, detail in database.execute(
            "select process, detail from checks where phase = ? and name = 'reporter against samples'", (focus,)
        )
    }
    for process, reporter, value, count, unit in totals:
        if value < MIB:
            continue
        owners = database.execute(
            "select owner, bytes from reports where phase = ? and process = ? and reporter = ? order by bytes desc "
            "limit 3",
            (focus, process, reporter),
        ).fetchall()
        largest = ", ".join(f"{owner} {mib(bytes_)}" for owner, bytes_ in owners if owner)
        line = f"- {process} {reporter}: {mib(value)}" + (f" ({count} {unit})" if count else "")
        line += f"; largest: {largest}" if largest else ""
        if (process, reporter) in checks:
            line += f"; against samples: {checks[(process, reporter)]}"
        lines.append(line)
    if not totals:
        lines.append("None.")
    lines.append("")
    return lines


def site_drop_lines(database: sqlite3.Connection, first: str, second: str) -> list[str]:
    """The allocation sites whose sampled live bytes dropped the most from one phase to another."""
    if first not in phases_of(database) or second not in phases_of(database):
        return []
    frames = load_frames(database)
    values: dict[tuple[str, str], list[float]] = {}
    for index, phase in enumerate((first, second)):
        for row in load_sample_rows(database, phase, None, frames):
            entry = values.setdefault((row.process, site_label(row)), [0.0, 0.0])
            entry[index] += row.figures["live"][0]
    ranked = sorted(values.items(), key=lambda item: item[1][1] - item[1][0])[:4]
    table = [
        [f"{process} {label}", mib(before), mib(after), mib(before - after)]
        for (process, label), (before, after) in ranked
        if before - after >= MIB / 10
    ]
    lines = [f"Largest {first} minus {second}, allocation sites (sampled live MiB):"]
    if not table:
        return lines + ["  none", ""]
    return lines + ["  " + line for line in format_table(["site", first, second, "difference"], table)] + [""]


def churn_lens_lines(database: sqlite3.Connection, focus: str) -> list[str]:
    rows = load_sample_rows(database, focus, None)
    if not rows:
        return []
    cumulative: dict[tuple[str, str], Group] = {}
    live: dict[tuple[str, str], float] = {}
    for row in rows:
        if row.kind() != "stack":
            continue
        key = (row.process, site_label(row))
        cumulative.setdefault(key, Group()).add(row.figures["cumulative"])
        live[key] = live.get(key, 0) + row.figures["live"][0]
    candidates = [(key, group) for key, group in cumulative.items() if group.bytes >= MIB]
    ranked = sorted(candidates, key=lambda item: -item[1].bytes / max(live[item[0]], 1024))[:4]
    table = [
        [
            f"{process} {label}",
            mib(group.bytes),
            mib(live[(process, label)]),
            f"{group.bytes / live[(process, label)]:.0f}x" if live[(process, label)] > 0 else "all freed",
        ]
        for (process, label), group in ranked
    ]
    lines = [
        "",
        f"Largest churn at {focus}: sites with at least 1 MiB allocated since sampling started, by allocated over live "
        "(MiB):",
    ]
    if not table:
        return lines + ["  none"]
    lines += ["  " + line for line in format_table(["site", "allocated", "live", "ratio"], table)]
    return lines


def values_by_role(values: dict[str, float]) -> dict[str, float]:
    """The values of the processes of each role added up, under the role's name."""
    result: dict[str, float] = {}
    for path, value in values.items():
        process, separator, rest = path.partition("/")
        key = process.partition(".")[0] + separator + rest
        result[key] = result.get(key, 0) + value
    return result


def tree_order_key(path: str, values: dict[str, float]) -> list[tuple[int, float, str]]:
    parts = path.split("/")
    key = []
    for depth in range(1, len(parts) + 1):
        prefix = "/".join(parts[:depth])
        rank = role_rank(prefix)[0] if depth == 1 else 0
        key.append((rank, -values.get(prefix, 0), prefix))
    return key


def write_summary(directory: Path) -> None:
    _, database = open_run(str(directory))
    lines = summary_lines(directory, database)
    (directory / "summary.md").write_text("\n".join(lines) + "\n")


# ---------------------------------------------------------------------------------------------------------------------
# Commands


def command_run(arguments: argparse.Namespace) -> None:
    run = Run(arguments)
    directory = run.execute()
    print((directory / "summary.md").read_text())
    print(f"Run directory: {directory}")


def command_rebuild(arguments: argparse.Namespace) -> None:
    directory = Path(arguments.run).expanduser()
    if not directory.exists():
        directory = DEFAULT_RUNS_DIR / arguments.run
    build_database(directory)
    write_summary(directory)
    print((directory / "summary.md").read_text())


def command_summary(arguments: argparse.Namespace) -> None:
    directory, _ = open_run(arguments.run)
    print((directory / "summary.md").read_text())


def command_tree(arguments: argparse.Namespace) -> None:
    runs = [open_run(run) for run in arguments.runs]
    # Each column is a header and the bytes of every node; the first database gives the counts and the structure.
    columns: list[tuple[str, dict[str, float]]] = []
    if len(runs) > 1:
        run_phases = [phases_of(database) for _, database in runs]
        phase = arguments.phase or ("idle" if all("idle" in phases for phases in run_phases) else "settled")
        for (path, database), phases in zip(runs, run_phases):
            if phase not in phases:
                raise SystemExit(f"{path} has no phase {phase}")
            columns.append((run_label(path), node_bytes(database, phase)))
        sort_values: dict[str, float] = {}
        for _, values in columns:
            for key, value in values.items():
                sort_values[key] = sort_values.get(key, 0) + value
        columns.append(("sum", sort_values))
        title = f"Phase {phase}, MiB, one column per run; rows sorted by their sum"
    else:
        database = runs[0][1]
        phases = phases_of(database)
        phase = arguments.phase or default_phase(phases)
        if phase not in phases:
            raise SystemExit(f"No phase {phase}; the run has {', '.join(phases)}")
        shown = arguments.phases.split(",") if arguments.phases else [phase]
        for name in shown:
            if name not in phases:
                raise SystemExit(f"No phase {name}; the run has {', '.join(phases)}")
            columns.append((name + ("^" if name == phase and len(shown) > 1 else ""), node_bytes(database, name)))
        if phase not in shown:
            columns.append((phase + "^", node_bytes(database, phase)))
        sort_values = node_bytes(database, phase)
        baseline = node_bytes(database, "baseline") if "baseline" in phases else {}
        columns.append(("site", {key: value - baseline.get(key, 0) for key, value in sort_values.items()}))
        title = f"Phase {phase}, MiB; site = {phase} minus baseline" + (
            f"; rows sorted by {phase} (^)" if len(columns) > 2 else ""
        )
    database = runs[0][1]
    nodes: dict[str, tuple[Optional[int], str]] = {}
    for _, run_database in runs:
        for path, count, unit in run_database.execute(
            "select path, count, unit from nodes where phase = ?", (phase,)
        ).fetchall():
            nodes.setdefault(path, (count, unit) if len(runs) == 1 else (None, ""))
    root = ""
    if arguments.process:
        root = arguments.process
    if arguments.path:
        # NB: A path can start with the process, as the tree prints it.
        if root and (arguments.path == root or arguments.path.startswith(root + "/")):
            root = arguments.path
        else:
            root = f"{root}/{arguments.path}" if root else arguments.path
    root = root.strip("/")
    root_depth = root.count("/") + 1 if root else 0
    selected = [
        path
        for path in nodes
        if (not root or path == root or path.startswith(root + "/"))
        and path.count("/") + 1 - root_depth <= arguments.depth
    ]
    by_parent: dict[str, list[str]] = {}
    for path in selected:
        by_parent.setdefault(path.rpartition("/")[0], []).append(path)
    rows = []

    def walk(parent: str, indent: int) -> None:
        children = sorted(by_parent.get(parent, []), key=lambda path: -sort_values.get(path, 0))
        small = []
        if not arguments.all:
            small = [path for path in children if abs(sort_values.get(path, 0)) < MIB / 20]
            children = [path for path in children if abs(sort_values.get(path, 0)) >= MIB / 20]
        for path in children[: arguments.top]:
            count, unit = nodes[path]
            value = sort_values.get(path, 0)
            per_unit = f"{value / count / 1024:.1f} KiB/{unit or 'unit'}" if count else ""
            name = "  " * indent + (path if indent == 0 and root else path.rpartition("/")[2])
            rows.append(
                [name]
                + [mib(values.get(path, 0)) for _, values in columns]
                + [
                    str(count) if count is not None else "",
                    per_unit,
                ]
            )
            walk(path, indent + 1)
        for label, group in (
            (f"({len(children) - arguments.top} more)", children[arguments.top :]),
            (f"({len(small)} under 0.05 MiB)", small),
        ):
            if group:
                rows.append(
                    ["  " * indent + label]
                    + [mib(sum(values.get(path, 0) for path in group)) for _, values in columns]
                    + ["", ""]
                )

    if root:
        if root not in sort_values:
            raise SystemExit(f"No node {root} at {phase}")
        rows.append([root] + [mib(values.get(root, 0)) for _, values in columns] + ["", ""])
        walk(root, 1)
    else:
        rows.append(["browser total"] + [mib(browser_total(values)) for _, values in columns] + ["", ""])
        walk("", 1)
    headers = ["node"] + [name for name, _ in columns] + ["count", "per unit"]
    if len(runs) > 1:
        headers = headers[:-2]
        rows = [row[:-2] for row in rows]
    print(title)
    print("\n".join(format_table(headers, rows)))


def snapshot_of(directory: Path, database: sqlite3.Connection, phase: str, process: str) -> Optional[dict[str, Any]]:
    """The data of the snapshot that a process of the tree wrote at a phase."""
    row = database.execute("select pid from processes where phase = ? and key = ?", (phase, process)).fetchone()
    path = directory / "raw" / phase / "snapshots.json"
    if row is None or not path.exists():
        return None
    snapshot = json.loads(path.read_text()).get(str(row[0]))
    return snapshot.get("data") if snapshot else None


def command_gc(arguments: argparse.Namespace) -> None:
    directory, database = open_run(arguments.run)
    phases = phases_of(database)
    focus = arguments.phase or default_phase(phases)
    shown = [phase for phase in ("loaded", "settled", "idle", "floor", "after-leave") if phase in phases]
    if focus not in shown:
        shown.append(focus)
    census = {}
    for phase in shown:
        data = snapshot_of(directory, database, phase, arguments.process)
        if data and data.get("gc"):
            census[phase] = data["gc"]
    if focus not in census:
        raise SystemExit(f"No GC census of {arguments.process} at {focus}")
    shown = [phase for phase in shown if phase in census]
    columns = [phase + ("^" if phase == focus else "") for phase in shown]

    def allocators(phase: str) -> list[dict[str, Any]]:
        return census[phase].get("allocators", [])

    print(f"GC census of {arguments.process}, MiB; rows sorted by {focus} (^), counts and ratios at {focus}")
    totals = []
    for name, value_of in [
        ("block bytes", lambda phase: census[phase].get("block_bytes", 0)),
        ("live cell bytes", lambda phase: census[phase].get("live_bytes", 0)),
        ("free cell slots", lambda phase: sum(allocator.get("free_bytes", 0) for allocator in allocators(phase))),
        ("external bytes", lambda phase: sum(allocator.get("external_bytes", 0) for allocator in allocators(phase))),
        ("compaction could free", lambda phase: census[phase].get("compaction_recoverable_bytes", 0)),
    ]:
        totals.append([name] + [mib(value_of(phase)) for phase in shown])
    print("\n".join(format_table(["total"] + columns, totals)))

    # NB: An allocator can hold cells of several classes, which share its cell size and its external bytes.
    classes: dict[str, dict[str, list[float]]] = {}
    for phase in shown:
        for allocator in allocators(phase):
            live_cells = allocator.get("live_cells", 0)
            for name, entry in allocator.get("classes", {}).items():
                cells = entry.get("live_cells", 0)
                totals_of_class = classes.setdefault(name, {}).setdefault(phase, [0, 0, 0, 0])
                totals_of_class[0] += cells * allocator.get("cell_size", 0)
                totals_of_class[1] += cells
                totals_of_class[2] += allocator.get("external_bytes", 0) * cells / live_cells if live_cells else 0
                totals_of_class[3] += 1 if len(allocator.get("classes", {})) > 1 else 0
    ranked = sorted(classes, key=lambda name: -classes[name].get(focus, [0])[0])
    rows = []
    for name in ranked[: arguments.top]:
        bytes_, cells, external, shared = classes[name].get(focus, [0, 0, 0, 0])
        rows.append(
            [name]
            + [mib(classes[name][phase][0]) if phase in classes[name] else "-" for phase in shown]
            + [f"{cells:.0f}", f"{bytes_ / cells:.0f}" if cells else "-", mib(external) + ("~" if shared else "")]
        )
    print()
    print("\n".join(format_table(["class"] + columns + ["cells", "B/cell", "external"], rows)))
    if len(ranked) > arguments.top:
        rest = sum(classes[name].get(focus, [0])[0] for name in ranked[arguments.top :])
        print(f"({len(ranked) - arguments.top} more, {mib(rest)} MiB at {focus})")
    print(
        "Bytes are live cells times the cell size of their allocator. external is what the cells report as their "
        "memory outside the GC heap; ~ marks a class that shares an allocator with others, whose external bytes are "
        "split by live cells."
    )

    slots: dict[str, dict[str, list[float]]] = {}
    for phase in shown:
        for allocator in allocators(phase):
            name = allocator.get("name", "generic")
            if len(allocator.get("classes", {})) == 1 and name == "generic":
                name = next(iter(allocator["classes"]))
            key = f"{name} ({allocator.get('cell_size', 0)} B cells)"
            entry = slots.setdefault(key, {}).setdefault(phase, [0, 0, 0, 0])
            entry[0] += allocator.get("free_bytes", 0)
            entry[1] += allocator.get("block_bytes", 0)
            entry[2] += allocator.get("blocks", 0)
            entry[3] += allocator.get("live_bytes", 0)
    ranked = sorted(slots, key=lambda key: -slots[key].get(focus, [0])[0])
    rows = []
    for key in ranked[: arguments.top]:
        free, block_bytes, blocks, live = slots[key].get(focus, [0, 0, 0, 0])
        rows.append(
            [key]
            + [mib(slots[key][phase][0]) if phase in slots[key] else "-" for phase in shown]
            + [f"{blocks:.0f}", mib(block_bytes), f"{100 * free / block_bytes:.0f}%" if block_bytes else "-"]
        )
    print()
    print("\n".join(format_table(["free cell slots of allocator"] + columns + ["blocks", "block MiB", "free"], rows)))
    if len(ranked) > arguments.top:
        rest = sum(slots[key].get(focus, [0])[0] for key in ranked[arguments.top :])
        print(f"({len(ranked) - arguments.top} more, {mib(rest)} MiB at {focus})")
    print(
        "Free cell slots are unused slots in the blocks that an allocator owns; not all of them need to be resident "
        "(see explain gc/heap/cell-slots-free). compaction could free is the block bytes that moving the live cells "
        "into fewer blocks would empty, as the census computes it."
    )


def file_group(path: str, kind: str, run_directory: Path) -> str:
    """The group of a mapped file: the family of a font, from the name of its file, or the directory of other files,
    shortened inside the checkout and the run."""
    if kind == "fonts":
        stem = os.path.basename(path).rsplit(".", 1)[0]
        family = re.split(r"[-_\[]", stem, maxsplit=1)[0]
        return f"fonts: {family}"
    parent = os.path.dirname(path) + "/"
    for prefix, name in ((str(run_directory.resolve()) + "/", "<run>/"), (str(LADYBIRD_SOURCE_DIR) + "/", "")):
        if parent.startswith(prefix):
            parent = name + parent[len(prefix) :]
            break
    return f"{kind}: {parent}"


def command_files(arguments: argparse.Namespace) -> None:
    directory, database = open_run(arguments.run)
    phases = phases_of(database)
    phase = arguments.phase or default_phase(phases)
    processes = [
        (key, pid, exe)
        for key, pid, exe in database.execute("select key, pid, exe from processes where phase = ?", (phase,))
        if not key.startswith("driver") and (arguments.process is None or key == arguments.process)
    ]
    if not processes:
        raise SystemExit(f"No process {arguments.process} at {phase}")
    # Per file: Pss, Pss_Dirty, the largest Rss in one process, and the processes that map it.
    files: dict[str, list[Any]] = {}
    for key, pid, exe in processes:
        smaps = directory / "raw" / phase / str(pid) / "smaps"
        if not smaps.exists():
            continue
        for vma in parse_smaps(smaps.read_text()):
            if not vma.name.startswith("/") or vma.name.startswith(("/memfd:", "/dev/", "/SYSV")):
                continue
            path = vma.name.removesuffix(" (deleted)")
            entry = files.setdefault(path, [0.0, 0.0, {}, file_bucket(vma, exe).partition("/")[2]])
            entry[0] += vma.fields.get("Pss", 0)
            entry[1] += vma.fields.get("Pss_Dirty", vma.fields.get("Private_Dirty", 0))
            entry[2][key] = entry[2].get(key, 0) + vma.fields.get("Rss", 0)
    groups: dict[str, list[str]] = {}
    for path, entry in files.items():
        groups.setdefault(file_group(path, entry[3], directory), []).append(path)

    def figures(paths: list[str]) -> list[str]:
        pss = sum(files[path][0] for path in paths)
        dirty = min(pss, sum(files[path][1] for path in paths))
        resident = sum(max(files[path][2].values(), default=0) for path in paths)
        holders = {key for path in paths for key in files[path][2]}
        return [str(len(paths)), str(len(holders)), mib(resident), mib(pss), mib(pss - dirty), mib(dirty)]

    def pss_of(paths: list[str]) -> float:
        return sum(files[path][0] for path in paths)

    rows = []
    ranked = sorted(groups, key=lambda group: -pss_of(groups[group]))
    for group in ranked[: arguments.top]:
        paths = sorted(groups[group], key=lambda path: -files[path][0])
        rows.append([group] + figures(paths))
        # NB: The files of a group are listed only when they are few or some of them are large.
        if len(paths) <= 3 and len(paths) > 1 or any(files[path][0] >= MIB for path in paths):
            listed = [path for path in paths if len(paths) <= 3 or files[path][0] >= MIB][:5]
            for path in listed:
                rows.append(["  " + os.path.basename(path)] + figures([path]))
            rest = [path for path in paths if path not in listed]
            if rest:
                rows.append([f"  ({len(rest)} smaller files)"] + figures(rest))
    who = arguments.process or "all processes"
    print(
        f"Files mapped by {who} at {phase}, MiB, by group: the family of a font, else the directory, which is relative "
        "to the checkout where it is inside it. resident is the "
        "largest Rss of each file in one process, summed; Pss splits shared pages among the processes, and splits into "
        "clean (pages that match the file) and dirty (pages written since they were mapped)."
    )
    print("\n".join(format_table(["group", "files", "processes", "resident", "Pss", "clean", "dirty"], rows)))
    if len(ranked) > arguments.top:
        rest = [path for group in ranked[arguments.top :] for path in groups[group]]
        print(f"({len(ranked) - arguments.top} more groups, {mib(pss_of(rest))} MiB Pss)")

    rows = []
    shared = database.execute(
        "select path, bytes, count, attributes from nodes where phase = ? and leaf = 1 and path like ? order by bytes desc",
        (phase, (arguments.process or "%") + "/shared/%"),
    ).fetchall()
    for path, value, count, attributes in shared[: arguments.top]:
        process, _, purpose = path.partition("/shared/")
        also = json.loads(attributes).get("also_mapped_by", []) if attributes else []
        rows.append([purpose, process, str(count or ""), mib(value), ", ".join(also)])
    print(
        "\nShared memory files at "
        f"{phase}, MiB: each file charged once, by its allocated blocks, to its creator or else to the process that "
        "maps most of it (see explain shared):"
    )
    print("\n".join(format_table(["purpose", "charged to", "files", "MiB", "also mapped by"], rows)))
    if len(shared) > arguments.top:
        print(f"({len(shared) - arguments.top} more, {mib(sum(row[1] for row in shared[arguments.top :]))} MiB)")


def command_reports(arguments: argparse.Namespace) -> None:
    directory, database = open_run(arguments.run)
    phases = phases_of(database)
    phase = arguments.phase or default_phase(phases)
    where = "phase = ?" + (" and process = ?" if arguments.process else "")
    parameters: tuple[str, ...] = (phase, arguments.process) if arguments.process else (phase,)
    rows = database.execute(
        f"select process, reporter, owner, bytes, count, unit from reports where {where} order by process, reporter, "
        "bytes desc",
        parameters,
    ).fetchall()
    print(
        f"In-process reporters at {phase}, MiB: what each reporter counts exactly, by owner. With allocation samples "
        "these are not in the tree, since the sampled areas count the same bytes; the check line compares them."
    )
    checks = {
        (process, detail.partition(":")[0]): detail
        for process, detail in database.execute(
            "select process, detail from checks where phase = ? and name = 'reporter against samples'", (phase,)
        )
    }
    current = None
    table: list[list[str]] = []

    def flush() -> None:
        if current is None:
            return
        process, reporter = current
        total = sum(float(row[1]) for row in table)
        counts = {(row[2], row[3]) for row in table if row[2]}
        count_text = f" ({next(iter(counts))[0]} {next(iter(counts))[1]})" if len(counts) == 1 else ""
        print(f"\n{process} {reporter}: {mib(total)} MiB{count_text}")
        if len(table) > 1 or table[0][0]:
            owners = [[owner, mib(float(value))] for owner, value, _, _ in table if float(value) >= MIB / 100]
            print("\n".join("  " + line for line in format_table(["owner", "MiB"], owners)))
            if len(owners) < len(table):
                print(f"  ({len(table) - len(owners)} owners under 0.01 MiB)")
        if (process, reporter) in checks:
            print(f"  check: {checks[(process, reporter)]}")

    for process, reporter, owner, value, count, unit in rows:
        if (process, reporter) != current:
            flush()
            current = (process, reporter)
            table = []
        table.append([owner, str(value), "" if count is None else str(count), unit or ""])
    flush()
    if not rows:
        print("  none")

    heaps = database.execute(
        f"select process, thread, family, exited, age_s, committed, free from thread_heaps where {where} "
        "order by process, free desc",
        parameters,
    ).fetchall()
    print(
        f"\nHeaps of the threads other than the main one at {phase}, MiB, as each thread last reported them (when it "
        "collected its heaps going idle, or when it exited); age is how old the report was at the snapshot:"
    )
    table = [
        [process, thread + (" (exited)" if exited else ""), mib(committed), mib(free), f"{age:.1f} s"]
        for process, thread, family, exited, age, committed, free in heaps
        if free >= MIB / 100 or arguments.all
    ]
    if table:
        print("\n".join("  " + line for line in format_table(["process", "thread", "committed", "free", "age"], table)))
    else:
        print("  none" + ("" if heaps else " (this build reports no thread heaps)"))
    if heaps or arguments.process:
        reported: dict[str, set[str]] = {}
        for process, _, family, *_ in heaps:
            reported.setdefault(process, set()).add(family)
        print("Threads without a report, by family:")
        for (process,) in database.execute(
            "select key from processes where phase = ? and key not like 'driver%'"
            + (" and key = ?" if arguments.process else ""),
            parameters,
        ):
            capture = json.loads((directory / "raw" / phase / "capture.json").read_text())
            pid = database.execute(
                "select pid from processes where phase = ? and key = ?", (phase, process)
            ).fetchone()[0]
            threads = next((entry["threads"] for entry in capture["processes"] if entry["pid"] == pid), [])
            names = [thread["name"] for thread in threads if thread["tid"] != pid]
            missing = sorted({thread_family(name) for name in names} - reported.get(process, set()))
            if missing:
                print(f"  {process}: {', '.join(missing)}")
    print_gpu_reports(directory, database, phase, arguments.process)
    print_document_inputs(directory, database, phase, arguments.process)


def print_gpu_reports(directory: Path, database: sqlite3.Connection, phase: str, process: Optional[str]) -> None:
    """What the compositor reports about its GPU memory: its surfaces by purpose and page, and Skia's dump by kind."""
    for (key,) in database.execute("select key from processes where phase = ? and role = 'compositor'", (phase,)):
        if process is not None and key != process:
            continue
        data = snapshot_of(directory, database, phase, key) or {}
        surfaces = data.get("gpu_surfaces")
        if surfaces is None:
            continue
        print(
            f"\nGPU surfaces that {key} holds at {phase}, MiB, by purpose and page (bytes at 4 or 8 bytes per pixel):"
        )
        table = [
            [entry["purpose"], str(entry.get("page_id", "-")), str(entry.get("count", "")), mib(entry.get("bytes", 0))]
            for entry in sorted(surfaces, key=lambda entry: -entry.get("bytes", 0))
        ]
        print("\n".join("  " + line for line in format_table(["purpose", "page", "surfaces", "MiB"], table)))
        groups = data.get("skia", {}).get("resources_by_kind", [])
        print(
            f"Skia's dump of every GPU resource it holds or wraps at {phase}, MiB, by kind ({mib(sum(group['bytes'] for group in groups))} "
            "MiB; wrapped resources are memory that the compositor or another process allocated):"
        )
        table = [
            [
                group.get("type", ""),
                group.get("category", "") or "-",
                "wrapped" if group.get("wrapped") else "owned",
                group.get("size_class", ""),
                str(group.get("count", 0)),
                mib(group.get("bytes", 0)),
                mib(group.get("purgeable_bytes", 0)),
            ]
            for group in sorted(groups, key=lambda group: -group.get("bytes", 0))
        ]
        print(
            "\n".join(
                "  " + line
                for line in format_table(["type", "category", "memory", "size", "count", "MiB", "purgeable"], table)
            )
        )


def document_inputs(data: dict[str, Any]) -> list[dict[str, Any]]:
    """The documents of a WebContent snapshot that report what they are made of."""
    return [document for document in data.get("documents", []) if document.get("inputs")]


def print_document_inputs(directory: Path, database: sqlite3.Connection, phase: str, process: Optional[str]) -> None:
    for (key,) in database.execute(
        "select key from processes where phase = ? and role = 'render' order by key", (phase,)
    ):
        if process is not None and key != process:
            continue
        documents = document_inputs(snapshot_of(directory, database, phase, key) or {})
        for document in documents:
            inputs = document["inputs"]
            if not inputs.get("elements"):
                continue
            print(f"\nInputs of {document.get('url')} in {key} at {phase}:")
            for line in input_lines(inputs):
                print(f"  {line}")
            for name, items in (("scripts", inputs.get("scripts", {})), ("images", inputs.get("images", {}))):
                rows = []
                for item in items.get("largest", []):
                    if name == "scripts":
                        rows.append(
                            [
                                str(item.get("code_units", 0)),
                                str(item.get("bytes_per_code_unit", "")),
                                mib(item.get("bytes", 0)),
                                "parked" if item.get("parked") else "",
                                ("inline in " if item.get("inline") else "") + item.get("url", ""),
                            ]
                        )
                    else:
                        size = f"{item.get('width', 0):.0f}x{item.get('height', 0):.0f}" if "width" in item else "-"
                        rows.append(
                            [
                                size,
                                "vector" if item.get("vector") else "",
                                mib(item.get("bytes", 0)),
                                "",
                                item.get("url", ""),
                            ]
                        )
                if not rows:
                    continue
                headers = (
                    ["code units", "B/unit", "MiB now", "parked"]
                    if name == "scripts"
                    else ["natural size", "kind", "MiB", ""]
                )
                numbers = format_table(headers, [row[:-1] for row in rows], 0)
                width = max(len(line) for line in numbers)
                print(f"  Largest {name}:")
                for line, url in zip(numbers, ["url"] + [row[-1] for row in rows]):
                    print(f"    {line.ljust(width)}  {url[:160]}")


def input_lines(inputs: dict[str, Any]) -> list[str]:
    sheets = inputs.get("style_sheets", {})
    scripts = inputs.get("scripts", {})
    images = inputs.get("images", {})
    return [
        f"DOM: {inputs.get('elements', 0)} elements, {inputs.get('text_nodes', 0)} text nodes of "
        f"{inputs.get('text_code_units', 0)} code units, {inputs.get('attributes', 0)} attributes, "
        f"{inputs.get('shadow_roots', 0)} shadow roots",
        f"Style sheets: {sheets.get('count', 0)} sheets of {sheets.get('parses', 0)} parses, {sheets.get('rules', 0)} "
        f"rules in the parses, {sheets.get('top_level_rules', 0)} top-level rules counted once per sheet, source "
        f"{mib(sheets.get('source_bytes', 0))} MiB now ({sheets.get('compressed', 0)} compressed)",
        f"Scripts: {scripts.get('count', 0)} ({scripts.get('codes', 0)} texts), {scripts.get('code_units', 0)} code units, "
        f"{mib(scripts.get('text_bytes', 0))} MiB of text, {mib(scripts.get('bytes', 0))} MiB now "
        f"({scripts.get('parked', 0)} parked)",
        f"Images: {images.get('count', 0)}, {mib(images.get('bytes', 0))} MiB",
    ]


def command_diff(arguments: argparse.Namespace) -> None:
    _, first = open_run(arguments.run_a)
    _, second = open_run(arguments.run_b)
    phase = arguments.phase
    a = {path: value for path, value in first.execute("select path, bytes from nodes where phase = ?", (phase,))}
    b = {path: value for path, value in second.execute("select path, bytes from nodes where phase = ?", (phase,))}
    paths = [path for path in set(a) | set(b) if path.count("/") < arguments.depth]
    ranked = sorted(paths, key=lambda path: -abs(b.get(path, 0) - a.get(path, 0)))[: arguments.top]
    rows = [[path, mib(a.get(path, 0)), mib(b.get(path, 0)), mib(b.get(path, 0) - a.get(path, 0))] for path in ranked]
    print(f"Phase {phase}, MiB")
    print("\n".join(format_table(["node", "A", "B", "B - A"], rows)))


def command_explain(arguments: argparse.Namespace) -> None:
    parts = arguments.path.strip("/").split("/")
    first = parts[0].partition(".")[0]
    if first in ROLES.values() or first == "render-zygote":
        parts = parts[1:]
    if parts == ["kind"]:
        print_kind_rules()
        return
    if parts == ["life"]:
        print_life_rules()
        return
    if parts == ["reading"]:
        print(READING_TEXT)
        return
    for length in range(len(parts), -1, -1):
        key = "/".join(parts[:length])
        if key in EXPLANATIONS:
            print(f"{key or '<process>'}: {EXPLANATIONS[key]}")
            break
    if len(parts) == 3 and parts[:2] == ["mimalloc", "sampled"]:
        print(f"{parts[2]}: {area_explanation(parts[2]) or 'not an area of this version of the tool'}")
    leaf = parts[-1] if parts else ""
    balancing = {
        "lazy-free": EXPLANATIONS["mimalloc/lazy-free"],
        "unattributed": (
            "What the system charges for the bucket minus every child above: memory that no in-process report "
            "accounts for. Negative means the reports count more than is there."
        ),
        "resident": "What the system charges for the bucket that is not lazy-free.",
    }
    if leaf in balancing and "/".join(parts) not in EXPLANATIONS:
        print(f"{leaf}: {balancing[leaf]}")


def command_sql(arguments: argparse.Namespace) -> None:
    _, database = open_run(arguments.run)
    cursor = database.execute(arguments.query)
    headers = [description[0] for description in cursor.description or []]
    rows = [
        [f"{cell:.0f}" if isinstance(cell, float) else str(cell) for cell in row]
        for row in cursor.fetchmany(arguments.top)
    ]
    print("\n".join(format_table(headers, rows, right_aligned_from=len(headers))))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    subparsers = parser.add_subparsers(dest="command", required=True)

    run = subparsers.add_parser("run", help="Measure a site")
    run.add_argument("url")
    run.add_argument("--build-dir", default=str(LADYBIRD_SOURCE_DIR / "Build" / "release"))
    run.add_argument("--run-dir", help=f"Default: {DEFAULT_RUNS_DIR}/<UTC time>")
    run.add_argument("--viewport", default="1280x900")
    run.add_argument("--settle", type=float, default=10, help="Seconds between loaded and settled")
    run.add_argument(
        "--idle",
        type=float,
        default=60,
        help="Seconds between loaded and idle, a capture after the engine's own timers had time to run; 0 skips it",
    )
    run.add_argument("--load-timeout", type=float, default=120, help="Seconds that navigating may take")
    run.add_argument(
        "--quiet-timeout", type=float, default=20, help="Seconds to wait for a phase to go quiet before capturing it"
    )
    run.add_argument("--snapshot-timeout", type=float, default=90)
    run.add_argument("--no-interaction", action="store_true", help="Skip the interacted phase")
    run.add_argument(
        "--sample-interval",
        type=int,
        default=32768,
        help="Mean bytes between two allocation samples of a thread; 0 turns sampling off",
    )
    run.add_argument("--sample-depth", type=int, default=64, help="Most frames of an allocation sample")
    run.set_defaults(handler=command_run)

    rebuild = subparsers.add_parser("rebuild", help="Build the database and the summary of a run again from its files")
    rebuild.add_argument("run")
    rebuild.set_defaults(handler=command_rebuild)

    summary = subparsers.add_parser("summary", help="Print the summary of a run")
    summary.add_argument("run")
    summary.set_defaults(handler=command_summary)

    tree = subparsers.add_parser("tree", help="Print the tree of a phase, of one run or of several side by side")
    tree.add_argument("runs", nargs="+", metavar="run")
    tree.add_argument("--phase", help="The phase that rows are sorted by; default: idle where the run has it")
    tree.add_argument("--phases", help="Phases shown as columns, such as settled,idle,floor; default: the one phase")
    tree.add_argument("--process")
    tree.add_argument("--path")
    tree.add_argument("--depth", type=int, default=3)
    tree.add_argument("--top", type=int, default=12)
    tree.add_argument("--all", action="store_true", help="Also show the rows under 0.05 MiB")
    tree.set_defaults(handler=command_tree)

    diff = subparsers.add_parser("diff", help="Compare the trees of two runs")
    diff.add_argument("run_a")
    diff.add_argument("run_b")
    diff.add_argument("--phase", default="settled")
    diff.add_argument("--depth", type=int, default=4)
    diff.add_argument("--top", type=int, default=30)
    diff.set_defaults(handler=command_diff)

    explain = subparsers.add_parser("explain", help="Say what a node counts")
    explain.add_argument("path")
    explain.set_defaults(handler=command_explain)

    stacks = subparsers.add_parser(
        "stacks",
        help="Print the sampled allocations by site, path, kind, area or stack: one column per phase, or per run when "
        "several runs are given",
    )
    stacks.add_argument("runs", nargs="+", metavar="run")
    stacks.add_argument("--phase", help="The phase that rows are sorted by; default: idle where the run has it")
    stacks.add_argument(
        "--phases", help="Phases shown as columns, such as loaded,settled,idle; default: all but baseline"
    )
    stacks.add_argument("--process", help="A process of the tree, such as render; default: all processes")
    stacks.add_argument("--metric", choices=FIGURE_SETS, default="live")
    stacks.add_argument(
        "--by", choices=["site", "path", "kind", "frame", "stack", "thread", "area", "module"], default="site"
    )
    stacks.add_argument(
        "--path-depth", type=int, default=3, help="Components of the namespace or module path with --by path"
    )
    stacks.add_argument("--filter", help="Only stacks with a frame whose function or file contains this text")
    stacks.add_argument("--area", help="Only stacks of this area (see --by area)")
    stacks.add_argument("--kind", help="Only stacks of this kind (see --by kind)")
    stacks.add_argument("--life", help="Only rows with this life label (see explain life)")
    stacks.add_argument("--top", type=int, default=30)
    stacks.add_argument("--depth", type=int, default=16, help="Frames shown per stack with --by stack")
    stacks.set_defaults(handler=command_stacks)

    gc = subparsers.add_parser("gc", help="Print the GC census of a process: classes, free cell slots, compaction")
    gc.add_argument("run")
    gc.add_argument("--process", default="render")
    gc.add_argument("--phase", help="The phase that rows are sorted by; default: idle where the run has it")
    gc.add_argument("--top", type=int, default=25)
    gc.set_defaults(handler=command_gc)

    files = subparsers.add_parser("files", help="Print the file-backed and shared memory by file, directory or font")
    files.add_argument("run")
    files.add_argument("--process", help="A process of the tree, such as render; default: all processes")
    files.add_argument("--phase", help="Default: idle where the run has it")
    files.add_argument("--top", type=int, default=25)
    files.set_defaults(handler=command_files)

    reports = subparsers.add_parser(
        "reports", help="Print what the in-process reporters count, and the heaps that other threads reported"
    )
    reports.add_argument("run")
    reports.add_argument("--process", help="A process of the tree, such as render; default: all processes")
    reports.add_argument("--phase", help="Default: idle where the run has it")
    reports.add_argument("--all", action="store_true", help="Also the threads with under 0.01 MiB free")
    reports.set_defaults(handler=command_reports)

    sql = subparsers.add_parser("sql", help="Query the database of a run")
    sql.add_argument("run")
    sql.add_argument("query")
    sql.add_argument("--top", type=int, default=200)
    sql.set_defaults(handler=command_sql)

    arguments = parser.parse_args()
    arguments.handler(arguments)


if __name__ == "__main__":
    main()
