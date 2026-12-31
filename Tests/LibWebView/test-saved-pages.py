#!/usr/bin/env python3
#
# Copyright (c) 2026-present, the Ladybird developers.
#
# SPDX-License-Identifier: BSD-2-Clause

"""Pages that are saved when their tab is unloaded, and that go on when the user comes back to it.

An extension unloads and selects the tabs, as WebDriver can't share a profile with a later run. The pages tell the server
of the test how they are.
"""

import contextlib
import ctypes
import http.server
import importlib
import json
import os
import queue
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse

from pathlib import Path

webdriver = importlib.import_module("test-webdriver-delete-session")
install_extension = importlib.import_module("test-webdriver-user-scripts").install_extension

TIMEOUT = 60

PR_SET_CHILD_SUBREAPER = 36

# A helper gets one of these when the browser is done with it, or from the kernel when the browser is gone.
SIGNALS_THAT_END_HELPERS = (signal.SIGTERM, signal.SIGKILL)

MESSAGES_OF_A_CRASH = ("VERIFICATION FAILED", "ASSERTION FAILED", "UNEXPECTED ERROR", "panicked at")

MANIFEST = {
    "manifest_version": 2,
    "name": "Saved pages",
    "version": "1",
    "browser_specific_settings": {"gecko": {"id": "saved-pages@extensions.tests.ladybird.org"}},
    "permissions": ["tabs", "http://127.0.0.1/*"],
    "background": {"scripts": ["background.js"]},
}

# The server answers /command once the test has one.
BACKGROUND = """
const server = "http://127.0.0.1:PORT";
// A tab of the last run is there only once the browser has opened it.
const tab_at = async path => {
    for (;;) {
        const tab = (await browser.tabs.query({})).find(tab => tab.url === server + path);
        if (tab)
            return tab;
        await new Promise(resolve => setTimeout(resolve, 20));
    }
};
const commands = {
    async unload({ path }) {
        const tab = await tab_at(path);
        if (tab.active)
            await browser.tabs.create({ active: true, url: "about:blank" });
        await browser.tabs.discard(tab.id);
        return (await browser.tabs.get(tab.id)).discarded;
    },
    async show({ path }) {
        const tab = await browser.tabs.update((await tab_at(path)).id, { active: true });
        return { title: tab.title, discarded: tab.discarded };
    },
    async open({ path }) {
        await browser.tabs.create({ active: true, url: server + path });
    },
    async close({ path }) {
        await browser.tabs.remove((await tab_at(path)).id);
    },
    async describe({ path }) {
        const { title, discarded } = await tab_at(path);
        return { title, discarded };
    },
    // The browser hears of a title a little later than the page has it.
    async wait_for_title({ path, title }) {
        while ((await tab_at(path)).title !== title)
            await new Promise(resolve => setTimeout(resolve, 20));
    },
};
(async () => {
    for (;;) {
        const command = await (await fetch(server + "/command")).json();
        const answer = await commands[command.name](command).catch(error => ({ error: String(error) }));
        await fetch(server + "/answer", { method: "POST", body: JSON.stringify(answer ?? null) });
    }
})();
"""

# What the page changes about itself is nowhere but in the page: a closure, a private field, a map keyed by an element, and
# a function that waits in the middle of its loop.
PAGE = """<!doctype html>
<title>as it was sent</title>
<body style="height: 5000px">
<input id="field">
<ul id="list"></ul>
<script>
    const heard = [];
    let counter = 0;
    class Box {
        #value = 0;
        add() { return ++this.#value; }
        get value() { return this.#value; }
    }
    const box = new Box();
    const notes = new Map([[field, "a note"]]);
    const reasons = [];
    let wake = () => {};
    const tell = why => {
        reasons.push(why);
        wake();
    };
    const describe = why => ({
        why,
        path: location.pathname,
        title: document.title,
        counter,
        box: box.value,
        note: notes.get(document.querySelector("input")),
        text: field.value,
        items: list.children.length,
        scroll: scrollY,
        history: history.length,
        state: history.state,
        session: sessionStorage.getItem("key"),
        frame: frames[0]?.count?.(),
        heard: heard.splice(0),
    });
    (async () => {
        for (let turn = 1; ; ++turn) {
            while (!reasons.length)
                await new Promise(resolve => wake = resolve);
            const report = { turn, ...describe(reasons.shift()) };
            new Image().src = `/report?${encodeURIComponent(JSON.stringify(report))}`;
        }
    })();
    // A hidden page gets no frames.
    const next_frame = steps => document.hidden ? setTimeout(steps) : requestAnimationFrame(steps);
    window.change = () => {
        ++counter;
        box.add();
        list.append(document.createElement("li"));
        document.title = `changed ${counter}`;
    };
    for (const name of ["freeze", "resume", "visibilitychange"])
        document.addEventListener(name, () => heard.push(name === "visibilitychange" ? document.visibilityState : name));
    document.addEventListener("visibilitychange", () => {
        if (document.visibilityState !== "visible")
            return;
        change();
        // The scroll offset has to be there still once the page is on screen.
        next_frame(() => next_frame(() => tell("shown")));
    });
    document.addEventListener("resume", () => {
        if (document.visibilityState === "visible")
            tell("resumed");
    });
    onload = () => {
        change();
        change();
        history.pushState({ number: 7 }, "", "#pushed");
        sessionStorage.setItem("key", "value");
        field.focus();
        TYPE_TEXT
        MORE
        // The caret scrolls into view in the first frame. The events of a scroll and of the selection wait for the next one,
        // which a hidden page has none of.
        next_frame(() => {
            scrollTo(0, 1234);
            next_frame(() => next_frame(() => tell("loaded")));
        });
    };
</script>
"""


def wait_until(condition, what):
    deadline = time.monotonic() + TIMEOUT
    while not condition():
        assert time.monotonic() < deadline, f"waited in vain until {what}"
        time.sleep(0.05)


class Server(webdriver.LocalHTTPServer):
    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.pages = {}
        self.requests = queue.Queue()
        self.reports = queue.Queue()
        self.commands = queue.Queue()
        self.answers = queue.Queue()
        self.browser_count = 0
        self.daemon_threads = True
        threading.Thread(target=self.serve_forever, daemon=True).start()

    def add_page(self, path, more="", headers=(), types_text=True, contents=None):
        if contents:
            self.pages[path] = (contents, headers)
            return
        type_text = 'document.execCommand("insertText", false, "typed by the user");' if types_text else ""
        self.pages[path] = (PAGE.replace("TYPE_TEXT", type_text).replace("MORE", more), headers)

    def run(self, name, path, **arguments):
        self.commands.put({"name": name, "path": path, **arguments})
        answer = self.answers.get(timeout=TIMEOUT)
        assert not (isinstance(answer, dict) and "error" in answer), answer
        return answer

    def report(self, path, why):
        report = self.reports.get(timeout=TIMEOUT)
        assert (report["path"], report["why"]) == (path, why), report
        return report

    def requests_for_pages(self):
        requests = []
        while not self.requests.empty():
            requests.append(self.requests.get_nowait())
        return requests


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format, *args):
        pass

    def answer(self, status, body=b"", headers=()):
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        with contextlib.suppress(BrokenPipeError, ConnectionResetError):
            self.wfile.write(body)

    def do_GET(self):
        server = self.server
        assert isinstance(server, Server)
        if self.path == "/command":
            browser = server.browser_count
            while not (command := server.commands.get()):
                # A browser that is gone still waits for a command here, until the next one starts.
                if browser != server.browser_count:
                    return None
            return self.answer(200, json.dumps(command).encode(), [("Content-Type", "application/json")])
        if self.path.startswith("/report?"):
            self.answer(204)
            return server.reports.put(json.loads(urllib.parse.unquote(self.path.partition("?")[2])))
        if self.path not in server.pages:
            return self.answer(204)
        server.requests.put(self.path)
        page, headers = server.pages[self.path]
        self.answer(200, page.encode(), [("Content-Type", "text/html"), *headers])

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.answer(204)
        assert isinstance(self.server, Server)
        self.server.answers.put(body)


class Browser:
    def __init__(self, binary, directory, server):
        self.binary = binary
        self.server = server
        self.profile = directory / "profile"
        self.profile.mkdir()
        with install_extension(self.profile, MANIFEST) as archive:
            archive.writestr("background.js", BACKGROUND.replace("PORT", str(server.server_port)))
        settings_path = self.profile / "config" / "Settings.json"
        settings = {**json.loads(settings_path.read_text()), "restorePreviousSession": True}
        settings_path.write_text(json.dumps(settings))
        self.saved_pages = self.profile / "cache" / "SavedPages"
        self.crash_reports = self.profile / "data" / "CrashReports"
        self.pid_file = self.profile / "runtime" / "Ladybird.pid"
        self.log = directory / "log"
        self.process = None

    def start(self, *paths, environment=None):
        arguments = [
            self.binary,
            f"--profile-path={self.profile}",
            "--enable-page-snapshots",
            "--expose-internals-object",
            "--force-cpu-painting",
            *(f"http://127.0.0.1:{self.server.server_port}{path}" for path in paths),
        ]
        environment = {**os.environ, "QT_QPA_PLATFORM": "offscreen", **(environment or {})}
        self.server.browser_count += 1
        self.server.commands.put(None)
        with self.log.open("ab") as log:
            self.process = subprocess.Popen(arguments, env=environment, stdout=log, stderr=log, start_new_session=True)

    def stop(self):
        assert self.process
        self.process.terminate()
        status = self.process.wait(timeout=TIMEOUT)
        self.check_that_no_process_crashed()
        assert status == 0, status
        assert not self.pid_file.exists(), "the browser did not end in order"
        self.process = None

    def send_kill_signal(self):
        assert self.process
        with contextlib.suppress(ProcessLookupError):
            os.killpg(self.process.pid, signal.SIGKILL)
        self.process.wait()

    def check_that_no_process_crashed(self):
        assert sys.platform == "linux"
        # NB: This process becomes the parent of those that outlive their own, so it hears how each of them ended.
        crashed = []

        def every_process_has_ended():
            try:
                while process := os.waitid(os.P_ALL, 0, os.WEXITED | os.WNOHANG | os.WNOWAIT):
                    name = Path(f"/proc/{process.si_pid}/comm").read_text().strip()
                    os.waitpid(process.si_pid, 0)
                    if process.si_code != os.CLD_EXITED and process.si_status not in SIGNALS_THAT_END_HELPERS:
                        crashed.append(f"{name} ended by {signal.Signals(process.si_status).name}")
            except ChildProcessError:
                return True
            return False

        wait_until(every_process_has_ended, "every process of the browser has ended")
        crashed += [
            line
            for line in self.log.read_text(errors="replace").splitlines()
            if any(message in line for message in MESSAGES_OF_A_CRASH)
        ]
        crashed += [report.name for report in self.crash_reports.glob("*.txt")]
        assert not crashed, crashed

    def files(self):
        return sorted(self.saved_pages.glob("*.page"))


@contextlib.contextmanager
def running_browser(binary, *paths, pages):
    with tempfile.TemporaryDirectory(prefix="ladybird-saved-pages-") as directory:
        server = Server()
        for path, arguments in pages.items():
            server.add_page(path, **arguments)
        browser = Browser(binary, Path(directory), server)
        try:
            browser.start(*paths)
            yield browser, server
            # What a test did to a page can still be in the way of a browser that ends.
            browser.stop()
        finally:
            if browser.process:
                browser.send_kill_signal()
            server.shutdown()
            print(browser.log.read_text(errors="replace"), end="", flush=True)


def check_that_page_went_on(before, after):
    # The page changes itself once more when it hears that it is shown.
    assert after["turn"] == before["turn"] + 1, after
    for name in ("counter", "box", "items"):
        assert after[name] == before[name] + 1, (name, before, after)
    assert after["title"] == f"changed {after['counter']}", after
    for name in ("note", "text", "scroll", "history", "state", "session"):
        assert after[name] == before[name], (name, before, after)
    assert after["heard"] == ["hidden", "freeze", "resume", "visible"], after


def test_page_goes_on(binary):
    with running_browser(binary, "/page", pages={"/page": {}}) as (browser, server):
        before = server.report("/page", "loaded")
        assert before["text"] == "typed by the user", before
        assert before["scroll"] == 1234, before
        for _ in range(3):
            assert server.run("unload", "/page#pushed") is True
            assert len(browser.files()) == 1
            assert server.run("describe", "/page#pushed") == {"title": before["title"], "discarded": True}
            server.run("show", "/page#pushed")
            after = server.report("/page", "shown")
            check_that_page_went_on(before, after)
            server.run("wait_for_title", "/page#pushed", title=after["title"])
            before = after
        assert server.requests_for_pages() == ["/page"]


def test_page_goes_on_with_its_frame(binary):
    has_frame = """
        const frame = document.createElement("iframe");
        frame.src = "/frame";
        frame.onload = () => tell("framed");
        document.body.append(frame);
        return;
    """
    pages = {
        "/page": {"more": has_frame},
        "/frame": {"contents": "<!doctype html><script>let calls = 0; window.count = () => ++calls;</script>"},
    }
    with running_browser(binary, "/page", pages=pages) as (browser, server):
        before = server.report("/page", "framed")
        assert before["frame"] == 1, before
        for _ in range(2):
            assert server.run("unload", "/page#pushed") is True
            assert len(browser.files()) == 1
            server.run("show", "/page#pushed")
            after = server.report("/page", "shown")
            check_that_page_went_on(before, after)
            assert after["frame"] == before["frame"] + 1, after
            before = after
        assert server.requests_for_pages() == ["/page", "/frame"]


WRITES_DATABASE = {
    "more": """
        indexedDB.open("database").onupgradeneeded = event => {
            event.target.result.createObjectStore("store").put(1, 1);
            event.target.transaction.oncomplete = () => tell("stored");
        };
        return;
    """,
    "types_text": False,
}
WRITES_STORAGE = {"more": 'localStorage.setItem("key", "another value");', "types_text": False}


def damage(path):
    contents = bytearray(path.read_bytes())
    contents[len(contents) // 2] ^= 1
    path.write_bytes(contents)


def test_page_that_cannot_come_back_is_loaded_again(binary):
    def damage_page(browser, server):
        damage(*browser.files())

    def remove_page(browser, server):
        browser.files()[0].unlink()

    def write_to_storage(browser, server):
        server.run("open", "/writes-storage")
        server.report("/writes-storage", "loaded")

    def write_to_database(browser, server):
        server.run("open", "/writes-database")
        server.report("/writes-database", "stored")

    def send_message(browser, server):
        server.run("open", "/sends-message")
        server.report("/sends-message", "loaded")

    pages = {
        "/page": {},
        "/writes-storage": WRITES_STORAGE,
        "/writes-database": WRITES_DATABASE,
        "/sends-message": {"more": 'new BroadcastChannel("news").postMessage("");', "types_text": False},
    }
    for change in (damage_page, remove_page, write_to_storage, write_to_database, send_message):
        with running_browser(binary, "/page", pages=pages) as (browser, server):
            before = server.report("/page", "loaded")
            assert server.run("unload", "/page#pushed") is True
            assert len(browser.files()) == 1
            (page,) = browser.files()
            change(browser, server)
            server.requests_for_pages()
            server.run("show", "/page#pushed")
            after = server.report("/page", "loaded")
            assert (after["turn"], after["counter"]) == (1, 2), (change.__name__, before, after)
            assert server.requests_for_pages() == ["/page"], change.__name__
            assert page not in browser.files(), change.__name__


def test_page_that_cannot_be_saved(binary):
    has_what_no_file_has = 'window.drop = new DragEvent("drop", { dataTransfer: new DataTransfer() });'
    pages = {
        "/drop": {"more": has_what_no_file_has, "types_text": False},
        "/worker": {"more": 'window.worker = new Worker("data:text/javascript,");', "types_text": False},
        "/typed": {
            "more": has_what_no_file_has + 'internals.sendText(field, "typed");',
            "types_text": False,
        },
    }
    for path in pages:
        with running_browser(binary, path, pages=pages) as (browser, server):
            server.report(path, "loaded")
            server.requests_for_pages()
            # What the user typed keeps the tab loaded, since nothing would bring it back.
            is_unloaded = server.run("unload", f"{path}#pushed")
            assert is_unloaded is (path != "/typed"), path
            assert browser.files() == []
            server.run("show", f"{path}#pushed")
            server.report(path, "loaded" if is_unloaded else "shown")
            assert server.requests_for_pages() == ([path] if is_unloaded else []), path


def test_closed_tab_leaves_no_page(binary):
    with running_browser(binary, "/page", pages={"/page": {}}) as (browser, server):
        server.report("/page", "loaded")
        assert server.run("unload", "/page#pushed") is True
        assert len(browser.files()) == 1
        server.run("close", "/page#pushed")
        wait_until(lambda: not browser.files(), "the file is gone")


def main():
    assert ctypes.CDLL(None).prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) == 0
    tests = [test for name, test in globals().items() if name.startswith("test_")]
    names = sys.argv[2:]
    for test in tests:
        if names and test.__name__ not in names:
            continue
        print(f"{test.__name__}...", flush=True)
        test(sys.argv[1])


if __name__ == "__main__":
    main()
